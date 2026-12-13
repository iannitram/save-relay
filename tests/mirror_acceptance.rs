//! The acceptance checks of the two-cloud work (X28), all host-run against two in-memory clouds:
//! saves mirrored and surviving either cloud going down, a library published to both and
//! installed from either, and the one-time copy that never deletes. Invented data only.
#[path = "support/mirror_machine.rs"]
mod mirror_machine;
mod support_gamefiles;

use mirror_machine::{layout, state_of, Machine};
use save_relay::api::Action;
use save_relay::gamefiles::engine::{self, Options};
use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::mirror::MirrorSource;
use save_relay::gamefiles::publish::publish_mirrored;
use save_relay::gamefiles::{GameSource, HostOs, Layout, RangeAnswer};
use save_relay::mirror::run::{pull_mirrored, push_mirrored, retry_pending, Ctx, Pair};
use save_relay::mirror::tree::{copy_tree, verify_tree, CopyOptions};
use save_relay::remote::{MemoryRemote, Remote};
use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use support_gamefiles::{body, folder};

/// A `GameSource` over a `Remote` (the way a cloud serves ranges), so a `MemoryRemote` can be one of the two clouds.
struct RemoteSource<'a>(&'a MemoryRemote);
impl GameSource for RemoteSource<'_> {
    fn service(&self) -> &'static str {
        "memory-remote"
    }
    fn read_bounded(&self, path: &str, max: usize) -> save_relay::Result<Vec<u8>> {
        let (bytes, _) = self.0.get(path)?;
        if bytes.len() > max {
            return Err(save_relay::Error::Server("too long".into()));
        }
        Ok(bytes)
    }
    fn fetch(&self, path: &str, start: u64, len: u64) -> save_relay::Result<RangeAnswer> {
        let (bytes, etag) = self.0.get(path)?;
        let end = (start + len).min(bytes.len() as u64);
        Ok(RangeAnswer {
            status: 206,
            content_range: Some(format!("bytes {start}-{}/{}", end - 1, bytes.len())),
            content_encoding: None,
            content_type: None,
            identity: Some(etag),
            body: bytes[start as usize..end as usize].to_vec(),
        })
    }
}

fn scratch() -> std::path::PathBuf {
    folder("acceptance-scratch")
}

fn ctx<'a>(m: &'a Machine, lay: &'a save_relay::layout::Layout, s: &'a std::path::Path) -> Ctx<'a> {
    Ctx {
        layout: lay,
        device: m.device,
        now: m.tick(),
        game: &m.game,
        store: &m.store,
        scratch: s,
    }
}

#[test]
fn a1_saves_survive_either_cloud_going_down_and_end_byte_identical() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    let pair = Pair {
        primary: &a,
        secondary: &b,
    };
    one.write("first");
    assert_eq!(
        push_mirrored(&pair, &ctx(&one, &lay, &s), None)
            .unwrap()
            .report
            .sync
            .action,
        Action::Pushed
    );
    a.set_reachable(false); // Dropbox gone: the other machine still pulls
    assert_eq!(
        pull_mirrored(&pair, &ctx(&two, &lay, &s), None, false)
            .unwrap()
            .report
            .sync
            .action,
        Action::Pulled
    );
    assert_eq!(two.saves(), "first");
    a.set_reachable(true);
    two.write("second");
    b.set_reachable(false); // Drive gone: the push still lands on Dropbox
    assert_eq!(
        push_mirrored(&pair, &ctx(&two, &lay, &s), None)
            .unwrap()
            .report
            .sync
            .action,
        Action::Pushed
    );
    b.set_reachable(true);
    retry_pending(&pair, &ctx(&two, &lay, &s)).unwrap();
    let v = verify_tree(&a, &b, "save-relay").unwrap();
    assert!(v.ok(), "{v:?}");
    assert_eq!(state_of(&a).unwrap().revision, 2);
    assert_eq!(state_of(&a), state_of(&b));
}

#[test]
fn a2_a_library_published_to_both_installs_from_either_alone() {
    let root = folder("acceptance-library");
    let prepared = root.join("prepared");
    fs::create_dir_all(&prepared).unwrap();
    let big = body(1, 4500);
    fs::write(prepared.join("title.cia.000"), &big).unwrap();
    let manifest = Manifest::scan(&prepared, "the-game", None, None).unwrap();
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    publish_mirrored(
        &a,
        &b,
        &prepared,
        &manifest,
        &Layout::Standard,
        HostOs::Threeds,
        &mut |_| {},
    )
    .unwrap();
    assert!(verify_tree(&a, &b, "game-files").unwrap().ok());
    let options = Options {
        chunk: 1000,
        retries: 0,
        sleep: Arc::new(|_| {}),
        os: Some(HostOs::Threeds),
        ..Options::default()
    };
    for (name, down) in [("dropbox-down", &a), ("drive-down", &b)] {
        down.set_reachable(false);
        let (sa, sb) = (RemoteSource(&a), RemoteSource(&b));
        let mirror = MirrorSource::new(&sa, &sb);
        let game = root.join(name).join("game");
        engine::run(
            &mirror,
            "the-game",
            &game,
            &root.join(name).join("state"),
            &options,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fs::read(game.join("title.cia.000")).unwrap(), big, "{name}");
        down.set_reachable(true);
    }
}

#[test]
fn a3_the_one_time_copy_is_dry_by_default_verified_and_never_deletes() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, s) = (Machine::new("device-one"), scratch());
    one.write("a save already on the old cloud");
    one.push_to(&a);
    b.mkcol("save-relay").unwrap();
    b.mkcol("save-relay/keep").unwrap();
    b.put(
        "save-relay/keep/note.txt",
        b"keep me",
        &save_relay::remote::Precondition::Any,
    )
    .unwrap();
    let dry = copy_tree(
        &a,
        &b,
        "save-relay",
        &CopyOptions { dry_run: true },
        &s,
        &mut |_| {},
    )
    .unwrap();
    assert!(!dry.planned.is_empty() && dry.copied.is_empty());
    assert!(
        b.file_paths()
            .iter()
            .all(|p| p.starts_with("save-relay/keep")),
        "a dry run writes nothing"
    );
    let real = copy_tree(
        &a,
        &b,
        "save-relay",
        &CopyOptions { dry_run: false },
        &s,
        &mut |_| {},
    )
    .unwrap();
    assert!(real.verified && real.kept_different.is_empty());
    assert_eq!(b.read("save-relay/keep/note.txt").unwrap(), b"keep me");
    assert_eq!(
        copy_tree(
            &a,
            &b,
            "save-relay",
            &CopyOptions { dry_run: false },
            &s,
            &mut |_| {}
        )
        .unwrap()
        .copied
        .len(),
        0
    );
}
