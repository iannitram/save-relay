//! S12: two machines share one game, and their manifests differ (here one include is narrower).
//! The narrow machine pulls a file its manifest does not scan; its next push must still carry that
//! file, or refuse to push. Runs on the in-memory remote only.

use save_relay::api::{Action, SyncReport};
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::state::ServerState;
use save_relay::sync::{self, Game, Resolve, Session};
use save_relay::{Error, Result};
use std::fs;
use std::path::PathBuf;
use std::process;
use std::time::{Duration, UNIX_EPOCH};

const GAME: &str = "fixture";

/// One machine: its own saves folder, its own local records and its manifest's include list.
struct Machine {
    root: std::path::PathBuf,
    game: Game,
    store: LocalStore,
    device: &'static str,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Machine {
    fn new(test: &str, name: &'static str, include: &str) -> Machine {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "save-relay-drift-{}-{}-{test}-{name}",
            process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let manifest = Manifest::from_json(&format!(
            r#"{{"format":1,"id":"{GAME}","name":"Fixture","saves_from":"launcher",
                "saves":{{}},"include":[{include}],"exclude":[]}}"#
        ))
        .unwrap();
        Machine {
            game: Game {
                manifest,
                saves_dir: root.join("saves"),
            },
            store: LocalStore::new(AppDirs {
                config: root.join("config"),
                data: root.join("data"),
            }),
            root,
            device: name,
        }
    }

    fn session<'a>(&self, remote: &'a dyn Remote, now: u64) -> Session<'a> {
        Session {
            remote,
            layout: Layout::new("save-relay").unwrap(),
            device: self.device.into(),
            now,
        }
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let full = self.game.saves_dir.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, bytes).unwrap();
    }

    fn file(&self, path: &str) -> PathBuf {
        self.game.saves_dir.join(path)
    }
}

fn server_paths(remote: &dyn Remote) -> Vec<String> {
    let (bytes, _) = remote
        .get(&Layout::new("save-relay").unwrap().state_path(GAME))
        .unwrap();
    let state = ServerState::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
    state.save_set().files.into_iter().map(|f| f.path).collect()
}

/// The wide machine pushes `a/one.sav` and `b/extra.sav`; the narrow one (only `a/*.sav`) pulls
/// both, edits `a/one.sav` and pushes.
fn wide_then_narrow_edit(test: &str, remote: &MemoryRemote) -> (Machine, Machine) {
    let wide = Machine::new(test, "wide", r#""**/*.sav""#);
    let narrow = Machine::new(test, "narrow", r#""a/*.sav""#);
    wide.write("a/one.sav", b"1");
    wide.write("b/extra.sav", b"x");
    sync::push(&wide.session(remote, 1_000), &wide.game, &wide.store, None).unwrap();
    sync::pull(
        &narrow.session(remote, 2_000),
        &narrow.game,
        &narrow.store,
        None,
        false,
    )
    .unwrap();
    assert_eq!(fs::read(narrow.file("b/extra.sav")).unwrap(), b"x");
    narrow.write("a/one.sav", b"2");
    (wide, narrow)
}

#[test]
fn narrow_push_keeps_the_file_its_manifest_does_not_scan() {
    let remote = MemoryRemote::new();
    let (_wide, narrow) = wide_then_narrow_edit("keeps", &remote);
    sync::push(
        &narrow.session(&remote, 3_000),
        &narrow.game,
        &narrow.store,
        None,
    )
    .unwrap();
    assert_eq!(server_paths(&remote), ["a/one.sav", "b/extra.sav"]);
}

#[test]
fn narrow_push_refuses_when_the_left_out_file_is_gone() {
    let remote = MemoryRemote::new();
    let (_wide, narrow) = wide_then_narrow_edit("refuses", &remote);
    fs::remove_file(narrow.file("b/extra.sav")).unwrap();
    let before = server_paths(&remote);
    let result = sync::push(
        &narrow.session(&remote, 3_000),
        &narrow.game,
        &narrow.store,
        None,
    );
    assert!(
        result.is_err(),
        "a push that would drop b/extra.sav must not go ahead"
    );
    assert_eq!(server_paths(&remote), before);
}

// #855: an unchanged machine with a narrower manifest still pulls, answers and restores, and an
// edit it made to a file its manifest leaves out is never lost.

const LEFT: &str = "b/extra.sav";

fn push(m: &Machine, remote: &dyn Remote, now: u64) {
    sync::push(&m.session(remote, now), &m.game, &m.store, None).unwrap();
}

fn pull(m: &Machine, remote: &dyn Remote, now: u64, resolve: Option<Resolve>) -> SyncReport {
    sync::pull(&m.session(remote, now), &m.game, &m.store, resolve, false).unwrap()
}

fn state(remote: &dyn Remote) -> ServerState {
    let layout = Layout::new("save-relay").unwrap();
    let (bytes, _) = remote.get(&layout.state_path(GAME)).unwrap();
    ServerState::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap()
}

/// The bytes of `path` in history entry `entry`.
fn entry_bytes(remote: &dyn Remote, entry: &str, path: &str) -> Vec<u8> {
    let layout = Layout::new("save-relay").unwrap();
    let dir = layout.entry_dir(GAME, entry);
    remote.get(&format!("{dir}/{path}")).unwrap().0
}

fn set_mtime(path: &std::path::Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// The wide machine pushed `a/one.sav` and `b/extra.sav`; the narrow one pulled both once.
fn shared(test: &str, remote: &MemoryRemote) -> (Machine, Machine) {
    let wide = Machine::new(test, "wide", r#""**/*.sav""#);
    let narrow = Machine::new(test, "narrow", r#""a/*.sav""#);
    wide.write("a/one.sav", b"1");
    wide.write(LEFT, b"x");
    set_mtime(&wide.file(LEFT), 500);
    push(&wide, remote, 1_000);
    pull(&narrow, remote, 2_000, None);
    (wide, narrow)
}

#[test]
fn an_unchanged_machine_pulls_a_change_to_a_file_it_leaves_out() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("changed", &remote);
    wide.write(LEFT, b"changed");
    push(&wide, &remote, 3_000);
    let status =
        sync::status(&narrow.session(&remote, 3_500), &narrow.game, &narrow.store).unwrap();
    assert!(!status.local_changed);
    let report = pull(&narrow, &remote, 4_000, None);
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"changed");
    let copy = PathBuf::from(report.safety_copy.unwrap());
    assert_eq!(fs::read(copy.join(LEFT)).unwrap(), b"x");
}

#[test]
fn the_same_bytes_with_a_newer_time_do_not_block_a_pull() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("mtime", &remote);
    wide.write("a/one.sav", b"new");
    set_mtime(&wide.file(LEFT), 900);
    push(&wide, &remote, 3_000);
    let report = pull(&narrow, &remote, 4_000, None);
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(fs::read(narrow.file("a/one.sav")).unwrap(), b"new");
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"x");
}

#[test]
fn a_left_out_file_the_other_machine_deleted_is_deleted_with_a_safety_copy() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("deleted", &remote);
    fs::remove_file(wide.file(LEFT)).unwrap();
    push(&wide, &remote, 3_000);
    let report = pull(&narrow, &remote, 4_000, None);
    assert_eq!(report.sync.action, Action::Pulled);
    assert!(!narrow.file(LEFT).exists());
    let copy = PathBuf::from(report.safety_copy.unwrap());
    assert_eq!(fs::read(copy.join(LEFT)).unwrap(), b"x");
}

#[test]
fn an_edit_to_a_left_out_file_conflicts_and_keep_server_backs_it_up() {
    for (test, deleted) in [("ks-changed", false), ("ks-deleted", true)] {
        let remote = MemoryRemote::new();
        let (wide, narrow) = shared(test, &remote);
        narrow.write(LEFT, b"mine");
        if deleted {
            fs::remove_file(wide.file(LEFT)).unwrap();
        } else {
            wide.write(LEFT, b"theirs");
        }
        push(&wide, &remote, 3_000);
        let report = pull(&narrow, &remote, 4_000, None);
        assert_eq!(report.sync.action, Action::Conflict);
        assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"mine");

        let report = pull(&narrow, &remote, 5_000, Some(Resolve::KeepServer));
        assert_eq!(report.sync.action, Action::Pulled);
        if deleted {
            assert!(!narrow.file(LEFT).exists());
        } else {
            assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"theirs");
        }
        let backup = report.sync.backup.unwrap();
        assert_eq!(entry_bytes(&remote, &backup, LEFT), b"mine");
    }
}

#[test]
fn keep_local_publishes_an_edit_to_a_left_out_file() {
    for (test, deleted) in [("kl-changed", false), ("kl-deleted", true)] {
        let remote = MemoryRemote::new();
        let (wide, narrow) = shared(test, &remote);
        narrow.write(LEFT, b"mine");
        if deleted {
            fs::remove_file(wide.file(LEFT)).unwrap();
        } else {
            wide.write(LEFT, b"theirs");
        }
        push(&wide, &remote, 3_000);
        let report = pull(&narrow, &remote, 4_000, Some(Resolve::KeepLocal));
        assert_eq!(report.sync.action, Action::Pushed);
        let current = state(&remote).entry;
        assert_eq!(entry_bytes(&remote, &current, LEFT), b"mine");
    }
}

#[test]
fn an_edit_to_a_left_out_file_alone_is_pushed() {
    let remote = MemoryRemote::new();
    let (_wide, narrow) = shared("edit-only", &remote);
    narrow.write(LEFT, b"mine");
    let report = pull(&narrow, &remote, 3_000, None);
    assert_eq!(report.sync.action, Action::Pushed);
    assert_eq!(entry_bytes(&remote, &state(&remote).entry, LEFT), b"mine");
}

/// Keep-local answers a conflict even when a left-out file is not on this machine: it is brought
/// down from the current revision first, so no file drops out of the new one.
#[test]
fn keep_local_brings_down_a_left_out_file_this_machine_does_not_have() {
    for (test, added) in [("kl-added", true), ("kl-removed", false)] {
        let remote = MemoryRemote::new();
        let (wide, narrow) = shared(test, &remote);
        let missing = if added { "b/new.sav" } else { LEFT };
        if added {
            wide.write(missing, b"n");
        } else {
            fs::remove_file(narrow.file(LEFT)).unwrap();
            wide.write("a/one.sav", b"theirs");
        }
        push(&wide, &remote, 3_000);
        narrow.write("a/one.sav", b"mine");
        let report = pull(&narrow, &remote, 4_000, Some(Resolve::KeepLocal));
        assert_eq!(report.sync.action, Action::Pushed);
        let current = state(&remote).entry;
        assert_eq!(entry_bytes(&remote, &current, "a/one.sav"), b"mine");
        let expected: &[u8] = if added { b"n" } else { b"x" };
        assert_eq!(entry_bytes(&remote, &current, missing), expected);
        assert_eq!(fs::read(narrow.file(missing)).unwrap(), expected);
        assert_eq!(
            pull(&narrow, &remote, 5_000, None).sync.action,
            Action::Noop
        );
    }
}

#[test]
fn restore_works_with_a_left_out_file_on_disk() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("restore", &remote);
    let first = state(&remote).entry;
    wide.write("a/one.sav", b"2");
    wide.write(LEFT, b"y");
    push(&wide, &remote, 3_000);
    pull(&narrow, &remote, 4_000, None);
    let done = sync::restore(
        &narrow.session(&remote, 5_000),
        &narrow.game,
        &narrow.store,
        &first,
    )
    .unwrap();
    assert_eq!(done.backup, None);
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"x");
    assert_eq!(server_paths(&remote), ["a/one.sav", LEFT]);
}

#[test]
fn restore_backs_up_an_edit_to_a_left_out_file() {
    let remote = MemoryRemote::new();
    let (_wide, narrow) = shared("restore-edit", &remote);
    let first = state(&remote).entry;
    narrow.write(LEFT, b"mine");
    let done = sync::restore(
        &narrow.session(&remote, 3_000),
        &narrow.game,
        &narrow.store,
        &first,
    )
    .unwrap();
    assert_eq!(
        entry_bytes(&remote, &done.backup.unwrap(), LEFT),
        b"mine".to_vec()
    );
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"x");
}

#[test]
fn a_strict_manifest_never_reads_a_file_outside_its_patterns() {
    let remote = MemoryRemote::new();
    let (wide, mut narrow) = shared("strict", &remote);
    narrow.game.manifest = Manifest::from_json(&format!(
        r#"{{"format":2,"id":"{GAME}","name":"Fixture","saves_from":"launcher","saves":{{}},
            "include":["a/*.sav"],"exclude":[],"strict_scope":true}}"#
    ))
    .unwrap();
    narrow.write(LEFT, b"neighbor");
    // A current revision with an out-of-scope file is refused.
    let refused = sync::pull(
        &narrow.session(&remote, 3_000),
        &narrow.game,
        &narrow.store,
        None,
        false,
    );
    assert!(matches!(refused, Err(Error::StateInvalid(_))));
    // Once it is in scope again, the neighbor's file is neither uploaded nor touched.
    fs::remove_file(wide.file(LEFT)).unwrap();
    push(&wide, &remote, 4_000);
    pull(&narrow, &remote, 5_000, Some(Resolve::KeepServer));
    assert_eq!(server_paths(&remote), ["a/one.sav"]);
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"neighbor");
}

/// Another machine renames a left-out file only in case: keep-local publishes one name, never both,
/// because the two would collide on Dropbox, Windows and macOS.
#[test]
fn keep_local_after_a_case_only_rename_publishes_one_name() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("kl-case", &remote);
    fs::rename(wide.file(LEFT), wide.file("b/Extra.sav")).unwrap();
    push(&wide, &remote, 3_000);
    assert_eq!(server_paths(&remote), ["a/one.sav", "b/Extra.sav"]);
    narrow.write("a/one.sav", b"mine");
    let report = pull(&narrow, &remote, 4_000, Some(Resolve::KeepLocal));
    assert_eq!(report.sync.action, Action::Pushed);
    assert_eq!(server_paths(&remote), ["a/one.sav", LEFT]);
    assert_eq!(entry_bytes(&remote, &state(&remote).entry, LEFT), b"x");
    // The other machine still scans one name, so it can pull and push.
    pull(&wide, &remote, 5_000, None);
    wide.write("a/one.sav", b"later");
    push(&wide, &remote, 6_000);
    assert_eq!(server_paths(&remote).len(), 2);
}

/// Both names of a left-out file on disk are refused like two scanned ones, with nothing changed.
#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn two_left_out_names_that_differ_only_in_case_are_refused() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("case-twins", &remote);
    fs::rename(wide.file(LEFT), wide.file("b/Extra.sav")).unwrap();
    push(&wide, &remote, 3_000);
    narrow.write("b/Extra.sav", b"mine");
    let before = state(&remote).entry;
    for resolve in [None, Some(Resolve::KeepLocal), Some(Resolve::KeepServer)] {
        let result = sync::pull(
            &narrow.session(&remote, 4_000),
            &narrow.game,
            &narrow.store,
            resolve,
            false,
        );
        assert!(
            matches!(&result, Err(Error::Io(message)) if message.contains("differ only in case")),
            "{result:?}"
        );
    }
    assert_eq!(state(&remote).entry, before);
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"x");
    assert_eq!(fs::read(narrow.file("b/Extra.sav")).unwrap(), b"mine");
}

/// A left-out file renamed here only in case, into this machine's patterns, is not missing.
#[test]
fn a_case_only_rename_into_the_patterns_is_pushed_as_one_name() {
    let remote = MemoryRemote::new();
    let wide = Machine::new("case-into", "wide", r#""**/*.sav""#);
    let narrow = Machine::new("case-into", "narrow", r#""a/*.sav""#);
    wide.write("A/one.sav", b"1");
    push(&wide, &remote, 1_000);
    pull(&narrow, &remote, 2_000, None);
    fs::rename(narrow.file("A"), narrow.file("a")).unwrap();
    push(&narrow, &remote, 3_000);
    assert_eq!(server_paths(&remote), ["a/one.sav"]);
}

/// A link in the place of a left-out file is never followed: the file counts as missing.
#[cfg(unix)]
#[test]
fn a_link_in_the_place_of_a_left_out_file_is_not_read() {
    let remote = MemoryRemote::new();
    let (_wide, narrow) = shared("link", &remote);
    let outside = narrow.root.join("outside.sav");
    fs::write(&outside, b"private").unwrap();
    fs::remove_file(narrow.file(LEFT)).unwrap();
    std::os::unix::fs::symlink(&outside, narrow.file(LEFT)).unwrap();
    narrow.write("a/one.sav", b"2");
    let before = state(&remote).entry;
    let result = sync::push(
        &narrow.session(&remote, 3_000),
        &narrow.game,
        &narrow.store,
        None,
    );
    assert!(
        matches!(&result, Err(Error::Io(message)) if message.contains(LEFT)),
        "{result:?}"
    );
    assert_eq!(state(&remote).entry, before);
    assert_eq!(fs::read(&outside).unwrap(), b"private");
}

/// Writes `path` the first time a save is downloaded: the game saving during the pull.
struct Writes<'a> {
    inner: &'a MemoryRemote,
    path: PathBuf,
}

impl Remote for Writes<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        if path.ends_with(".sav") {
            fs::create_dir_all(self.path.parent().unwrap()).unwrap();
            fs::write(&self.path, b"appeared").unwrap();
        }
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn a_left_out_file_that_appears_during_the_pull_stops_it() {
    let remote = MemoryRemote::new();
    let (wide, narrow) = shared("appears", &remote);
    wide.write(LEFT, b"theirs");
    push(&wide, &remote, 3_000);
    fs::remove_file(narrow.file(LEFT)).unwrap();
    // Nothing else changed here, so restore the current entry: it downloads the missing file.
    let writes = Writes {
        inner: &remote,
        path: narrow.file(LEFT),
    };
    let current = state(&remote).entry;
    let result = sync::restore(
        &narrow.session(&writes, 4_000),
        &narrow.game,
        &narrow.store,
        &current,
    );
    assert!(
        matches!(&result, Err(Error::Io(message)) if message.contains("changed during the pull")),
        "{result:?}"
    );
    assert_eq!(fs::read(narrow.file(LEFT)).unwrap(), b"appeared");
}
