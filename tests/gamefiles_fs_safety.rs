//! The engine's filesystem and identity safety: crash at every boundary and resume, no
//! replacing publish, protected save folders, ownership of the state folder, and the
//! provider-identity rules.

mod support_gamefiles;

use save_relay::error::Class;
use save_relay::gamefiles::engine::{self, Boundary, Options};
use save_relay::gamefiles::{Progress, State};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use support_gamefiles::*;

const APP: &str = "game-safe";

struct Setup {
    source: Arc<MemorySource>,
    dest: PathBuf,
    state: PathBuf,
    big: Vec<u8>,
    small: Vec<u8>,
    options: Options,
}

fn setup(name: &str) -> Setup {
    let big = body(5, 3500);
    let small = body(6, 200);
    let source = MemorySource::new(APP, &[("big.bin", &big), ("dir/small.bin", &small)]);
    let root = folder(name);
    Setup {
        source,
        dest: root.join("game"),
        state: root.join("state"),
        big,
        small,
        options: Options {
            chunk: 1000,
            retries: 2,
            sleep: Arc::new(|_| {}),
            ..Options::default()
        },
    }
}

impl Setup {
    fn run(&self) -> save_relay::Result<Progress> {
        self.run_options(&self.options)
    }
    fn run_options(&self, options: &Options) -> save_relay::Result<Progress> {
        engine::run(
            &*self.source,
            APP,
            &self.dest,
            &self.state,
            options,
            &AtomicBool::new(false),
            &mut |_| {},
        )
    }
    fn crashing_at(&self, at: Boundary, nth: usize) -> Options {
        let seen = Arc::new(Mutex::new(0usize));
        let mut options = self.options.clone();
        options.crash_at = Some(Arc::new(move |b| {
            if b != at {
                return false;
            }
            let mut n = seen.lock().unwrap();
            *n += 1;
            *n == nth
        }));
        options
    }
    fn assert_installed(&self) {
        assert_eq!(fs::read(self.dest.join("big.bin")).unwrap(), self.big);
        assert_eq!(
            fs::read(self.dest.join("dir/small.bin")).unwrap(),
            self.small
        );
    }
}

fn no_stray_files(dest: &Path) {
    for entry in walk(dest) {
        let name = entry.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name.ends_with(".part"), "stray {entry:?}");
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(read) = fs::read_dir(dir) {
        for e in read.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn a_crash_at_every_boundary_resumes_to_a_complete_correct_install() {
    for at in [
        Boundary::ChunkSynced,
        Boundary::Checkpointed,
        Boundary::Verified,
        Boundary::CheckpointRemoved,
        Boundary::Published,
        Boundary::BeforeReady,
    ] {
        let s = setup(&format!("crash-{at:?}"));
        let crashed =
            s.run_options(&s.crashing_at(at, if at == Boundary::BeforeReady { 1 } else { 2 }));
        assert!(crashed.is_err(), "{at:?} did not crash");
        let done = s
            .run()
            .unwrap_or_else(|e| panic!("{at:?}: resume failed: {e}"));
        assert_eq!(done.state, State::Complete, "{at:?}");
        s.assert_installed();
        no_stray_files(&s.dest);
    }
}

#[test]
fn a_crash_after_publish_does_not_fetch_the_published_file_again() {
    let s = setup("crash-published");
    assert!(s
        .run_options(&s.crashing_at(Boundary::Published, 1))
        .is_err());
    s.source.clear_log();
    s.run().unwrap();
    s.assert_installed();
    let again = s
        .source
        .fetches()
        .iter()
        .filter(|(p, _, _)| p.ends_with("/files/big.bin") || p.ends_with("/files/dir/small.bin"))
        .map(|(_, _, len)| len)
        .sum::<u64>();
    assert!(
        again <= (s.big.len() + s.small.len()) as u64,
        "fetched {again} bytes"
    );
}

#[test]
fn an_existing_destination_file_is_never_replaced_by_a_publish() {
    let s = setup("no-replace");
    fs::create_dir_all(&s.dest).unwrap();
    fs::write(s.dest.join("big.bin"), b"the player's own file").unwrap();
    let error = s.run().expect_err("must refuse");
    assert_eq!(error.code(), "destination_conflict", "{error}");
    assert_eq!(
        fs::read(s.dest.join("big.bin")).unwrap(),
        b"the player's own file"
    );
}

#[test]
fn a_file_that_appears_at_the_target_during_the_run_is_not_replaced() {
    let s = setup("race");
    let target = s.dest.join("dir").join("small.bin");
    let planted = target.clone();
    let mut options = s.options.clone();
    options.crash_at = Some(Arc::new(move |b| {
        if b == Boundary::Verified {
            if let Some(parent) = planted.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&planted, b"raced in");
        }
        false
    }));
    let _ = s.run_options(&options);
    if target.exists() {
        assert_eq!(fs::read(&target).unwrap(), b"raced in");
    }
}

#[test]
fn a_protected_save_folder_cannot_be_the_destination_or_hold_it() {
    let s = setup("protected");
    let saves = s.dest.parent().unwrap().join("saves");
    fs::create_dir_all(&saves).unwrap();
    let mut options = s.options.clone();
    options.protected = vec![saves.clone()];
    for dest in [
        saves.clone(),
        saves.join("inside"),
        s.dest.parent().unwrap().to_path_buf(),
    ] {
        let error = engine::run(
            &*s.source,
            APP,
            &dest,
            &s.state,
            &options,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .expect_err("must refuse");
        assert_eq!(error.code(), "destination_conflict", "{dest:?}: {error}");
    }
    assert!(!saves.join("inside").exists());
}

#[test]
fn a_state_folder_that_is_not_ours_is_refused_and_left_alone() {
    let s = setup("foreign-state");
    fs::create_dir_all(&s.state).unwrap();
    fs::write(s.state.join("precious.txt"), b"keep").unwrap();
    let error = s.run().expect_err("must refuse");
    assert_eq!(error.code(), "destination_conflict", "{error}");
    assert_eq!(fs::read(s.state.join("precious.txt")).unwrap(), b"keep");
    let _ = engine::cleanup(&s.state);
    assert_eq!(fs::read(s.state.join("precious.txt")).unwrap(), b"keep");
}

#[test]
fn cleanup_removes_only_what_a_run_made() {
    let s = setup("cleanup");
    s.run().unwrap();
    fs::write(s.state.join("keep-me.txt"), b"mine").unwrap();
    engine::cleanup(&s.state).unwrap();
    assert_eq!(fs::read(s.state.join("keep-me.txt")).unwrap(), b"mine");
    assert!(!s.state.join("session.json").exists());
    s.assert_installed();
}

#[test]
fn an_answer_without_an_identity_cannot_extend_bytes_that_have_one() {
    let s = setup("identity-lost");
    assert!(s
        .run_options(&s.crashing_at(Boundary::Checkpointed, 1))
        .is_err());
    let dropped = Arc::new(AtomicBool::new(true));
    let flag = dropped.clone();
    s.source.set_hook(move |_, _, _, mut answer| {
        if flag.load(Ordering::SeqCst) {
            answer.identity = None;
        }
        Ok(answer)
    });
    let error = s.run().expect_err("must not append");
    assert_eq!(error.class(), Class::Retryable, "{error}");
    dropped.store(false, Ordering::SeqCst);
    s.source.clear_hook();
    let done = s.run().unwrap();
    assert_eq!(done.state, State::Complete);
    s.assert_installed();
}

#[test]
fn a_changed_identity_between_runs_restarts_the_file_and_installs_the_new_bytes() {
    let s = setup("identity-changed");
    assert!(s
        .run_options(&s.crashing_at(Boundary::Checkpointed, 1))
        .is_err());
    s.source
        .revs
        .lock()
        .unwrap()
        .insert(format!("game-files/{APP}/files/big.bin"), "rev-2".into());
    let first = s.run();
    if let Err(error) = &first {
        assert_eq!(error.code(), "remote_changed");
        assert_eq!(error.class(), Class::Retryable);
    }
    let done = s.run().unwrap();
    assert_eq!(done.state, State::Complete);
    s.assert_installed();
}

#[test]
fn a_short_206_body_is_not_trusted() {
    let s = setup("short");
    s.source.set_hook(|_, _, _, mut answer| {
        let keep = answer.body.len() / 2;
        answer.body.truncate(keep);
        Ok(answer)
    });
    let error = s.run().expect_err("a short body must not be accepted");
    let _ = error;
    assert!(!s.dest.join("big.bin").exists());
}
