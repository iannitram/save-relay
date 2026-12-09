//! M11 (#55): `pull` reads, honours and writes `playing.json`; `push` clears its own; `status`
//! reports another machine's mark. Two machines share one `MemoryRemote`, each with its own
//! saves folder and local store.

use save_relay::api::{exit_code_for, Action, Held, SyncReport};
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::plan::Decision;
use save_relay::platform::AppDirs;
use save_relay::presence::Mark;
use save_relay::remote::{MemoryRemote, Precondition, Remote};
use save_relay::stamp;
use save_relay::sync::{
    checkpoint, pull, push, remark, status, Game, RemarkOutcome, Resolve, Session,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const NOW: u64 = 1_793_476_260;
const GAME: &str = "fixture";
const AMD: &str = "amd-handheld";
const TABLET: &str = "strix-halo-tablet";
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The temp folder every machine of one test lives in, and the server they share.
struct World {
    root: PathBuf,
    remote: MemoryRemote,
}

impl World {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-mark-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            remote: MemoryRemote::new(),
        }
    }

    fn machine(&self, device: &str) -> Machine {
        let dir = self.root.join(device);
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"fixture","name":"Fixture",
                "saves_from":"launcher","saves":{},
                "include":["**/*.sav"],"exclude":["skip/**"]}"#,
        )
        .unwrap();
        Machine {
            device: device.into(),
            game: Game {
                manifest,
                saves_dir: dir.join("saves"),
            },
            store: LocalStore::new(AppDirs {
                config: dir.join("config"),
                data: dir.join("data"),
            }),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Machine {
    device: String,
    game: Game,
    store: LocalStore,
}

impl Machine {
    fn session<'a>(&self, remote: &'a MemoryRemote, now: u64) -> Session<'a> {
        Session {
            remote,
            layout: layout(),
            device: self.device.clone(),
            now,
        }
    }

    fn session_dyn<'a>(&self, remote: &'a dyn Remote, now: u64) -> Session<'a> {
        Session {
            remote,
            layout: layout(),
            device: self.device.clone(),
            now,
        }
    }

    /// Write the one save file `a.sav` with `content`; an empty string removes it.
    fn save(&self, content: &str) {
        let dir = &self.game.saves_dir;
        fs::create_dir_all(dir).unwrap();
        let path = dir.join("a.sav");
        if content.is_empty() {
            let _ = fs::remove_file(path);
        } else {
            fs::write(path, content).unwrap();
        }
    }

    fn saves(&self) -> Option<Vec<u8>> {
        fs::read(self.game.saves_dir.join("a.sav")).ok()
    }

    fn pull(
        &self,
        remote: &MemoryRemote,
        now: u64,
        resolve: Option<Resolve>,
        anyway: bool,
    ) -> SyncReport {
        pull(
            &self.session(remote, now),
            &self.game,
            &self.store,
            resolve,
            anyway,
        )
        .unwrap()
    }

    fn push(&self, remote: &MemoryRemote, now: u64) -> SyncReport {
        push(&self.session(remote, now), &self.game, &self.store, None).unwrap()
    }

    fn checkpoint(&self, remote: &MemoryRemote, now: u64) -> SyncReport {
        checkpoint(&self.session(remote, now), &self.game, &self.store, None).unwrap()
    }
}

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

/// The mark on the server, parsed; `None` when there is no `playing.json`.
fn mark(remote: &MemoryRemote) -> Option<Mark> {
    remote
        .read(&layout().playing_path(GAME))
        .map(|bytes| Mark::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap())
}

fn mark_for(device: &str, since: u64, revision_read: Option<u64>) -> Mark {
    Mark {
        format: 1,
        device: device.into(),
        since: stamp::rfc3339(since),
        revision_read,
    }
}

fn snapshot(remote: &MemoryRemote) -> Vec<(String, Vec<u8>)> {
    remote
        .file_paths()
        .into_iter()
        .map(|path| {
            let bytes = remote.read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

#[test]
fn a_launch_writes_the_mark_and_a_second_machine_is_held_until_anyway() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("amd saves");
    amd.push(&w.remote, NOW);

    let data = amd.pull(&w.remote, NOW + 60, None, false);
    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(data.held, None);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 60, Some(1))));

    let before = snapshot(&w.remote);
    let data = tablet.pull(&w.remote, NOW + 120, None, false);
    assert_eq!(data.sync.action, Action::Held);
    assert_eq!(data.sync.revision, None);
    assert_eq!(
        data.held,
        Some(Held {
            device: AMD.into(),
            since: stamp::rfc3339(NOW + 60),
        })
    );
    assert!(data.sync.message.contains(AMD));
    assert!(data.sync.message.contains(&stamp::rfc3339(NOW + 60)));
    assert_eq!(exit_code_for(data.sync.action), 6);
    assert_eq!(tablet.saves(), None);
    assert_eq!(tablet.store.load_last(GAME).unwrap(), None);
    assert_eq!(snapshot(&w.remote), before);

    let data = tablet.pull(&w.remote, NOW + 180, None, true);
    assert_eq!(data.sync.action, Action::Pulled);
    assert_eq!(data.held, None);
    assert_eq!(tablet.saves(), Some(b"amd saves".to_vec()));
    assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 180, Some(1))));
}

#[test]
fn a_launch_with_nothing_on_the_server_writes_a_mark_with_no_revision() {
    let w = World::new();
    let amd = w.machine(AMD);

    let data = amd.pull(&w.remote, NOW, None, false);

    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(data.sync.revision, None);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW, None)));
    assert_eq!(w.remote.read(&layout().state_path(GAME)), None);
}

#[test]
fn offline_and_unresolved_conflict_launches_write_no_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);

    w.remote.set_reachable(false);
    let data = amd.pull(&w.remote, NOW, None, false);
    assert_eq!(data.sync.action, Action::Offline);
    w.remote.set_reachable(true);
    assert!(w.remote.file_paths().is_empty());

    // The tablet's saves become revision 1; amd has different saves and no sync record yet.
    tablet.save("tablet saves");
    tablet.push(&w.remote, NOW);
    amd.save("amd saves");
    let data = amd.pull(&w.remote, NOW + 60, None, false);
    assert_eq!(data.sync.action, Action::Conflict);
    assert_eq!(mark(&w.remote), None);

    let data = amd.pull(&w.remote, NOW + 120, Some(Resolve::KeepServer), false);
    assert_eq!(data.sync.action, Action::Pulled);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 120, Some(1))));
}

#[test]
fn push_clears_its_own_mark_after_a_push_and_after_a_noop() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    assert_eq!(mark(&w.remote).map(|mark| mark.device), Some(AMD.into()));

    amd.save("two");
    let data = amd.push(&w.remote, NOW + 120);
    assert_eq!(data.sync.action, Action::Pushed);
    assert_eq!(mark(&w.remote), None);

    amd.pull(&w.remote, NOW + 180, None, false);
    assert!(mark(&w.remote).is_some());
    let data = amd.push(&w.remote, NOW + 240);
    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(mark(&w.remote), None);
}

#[test]
fn a_push_leaves_another_machines_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    tablet.pull(&w.remote, NOW + 120, None, true);
    assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 120, Some(1))));

    amd.save("two");
    let data = amd.push(&w.remote, NOW + 180);

    assert_eq!(data.sync.action, Action::Pushed);
    assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 120, Some(1))));
}

#[test]
fn a_deferred_push_leaves_its_own_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    amd.save("two");

    w.remote.set_reachable(false);
    let data = amd.push(&w.remote, NOW + 120);
    w.remote.set_reachable(true);

    assert_eq!(data.sync.action, Action::Deferred);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 60, Some(1))));
}

#[test]
fn a_crashed_machine_pulls_again_as_its_own_mark_not_held() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    // amd crashes here: no push, so its mark stays.

    let data = amd.pull(&w.remote, NOW + 300, None, false);

    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(data.held, None);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 300, Some(1))));
}

#[test]
fn status_reports_another_machines_mark_and_writes_nothing() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    let before = snapshot(&w.remote);

    let data = status(
        &tablet.session(&w.remote, NOW + 120),
        &tablet.game,
        &tablet.store,
    )
    .unwrap();
    assert_eq!(
        data.held,
        Some(Held {
            device: AMD.into(),
            since: stamp::rfc3339(NOW + 60),
        })
    );
    assert_eq!(data.would, Decision::Held);
    assert!(data.message.contains(AMD));
    assert_eq!(snapshot(&w.remote), before);

    // amd's own mark is not another machine's.
    let own = status(&amd.session(&w.remote, NOW + 120), &amd.game, &amd.store).unwrap();
    assert_eq!(own.held, None);
    assert_eq!(own.would, Decision::Noop);

    w.remote.set_reachable(false);
    let data = status(
        &tablet.session(&w.remote, NOW + 120),
        &tablet.game,
        &tablet.store,
    )
    .unwrap();
    assert_eq!(data.held, None);
    assert_eq!(data.would, Decision::Offline);
}

#[test]
fn a_broken_mark_is_no_mark_for_pull_and_push_leaves_it() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    w.remote
        .put(
            &layout().playing_path(GAME),
            b"not json",
            &Precondition::Any,
        )
        .unwrap();

    let data = tablet.pull(&w.remote, NOW + 60, None, false);
    assert_eq!(data.sync.action, Action::Pulled);
    assert_eq!(data.held, None);
    assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 60, Some(1))));

    w.remote
        .put(
            &layout().playing_path(GAME),
            b"not json",
            &Precondition::Any,
        )
        .unwrap();
    let data = amd.push(&w.remote, NOW + 120);
    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(
        w.remote.read(&layout().playing_path(GAME)),
        Some(b"not json".to_vec())
    );
}

/// A server that refuses every write to `playing.json` and passes the rest on.
struct NoMarkWrites<'a>(&'a MemoryRemote);

impl Remote for NoMarkWrites<'_> {
    fn list(&self, dir: &str) -> save_relay::error::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.0.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::error::Result<(Vec<u8>, String)> {
        self.0.get(path)
    }
    fn put(
        &self,
        path: &str,
        bytes: &[u8],
        pre: &Precondition,
    ) -> save_relay::error::Result<String> {
        if path.ends_with("/playing.json") {
            return Err(save_relay::error::Error::Server("mark refused".into()));
        }
        self.0.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::error::Result<()> {
        self.0.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.0.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.0.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::error::Result<()> {
        if path.ends_with("/playing.json") {
            return Err(save_relay::error::Error::Server("mark refused".into()));
        }
        self.0.delete(path)
    }
}

#[test]
fn a_failed_mark_write_or_clear_is_in_the_message_not_an_error() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);

    let bad = NoMarkWrites(&w.remote);
    let data = pull(
        &amd.session_dyn(&bad, NOW + 60),
        &amd.game,
        &amd.store,
        None,
        false,
    )
    .unwrap();
    assert_eq!(data.sync.action, Action::Noop);
    assert!(data.sync.message.contains("Could not write playing.json"));
    assert_eq!(mark(&w.remote), None);

    // A mark that exists, cleared through a server that refuses the delete.
    amd.pull(&w.remote, NOW + 120, None, false);
    amd.save("two");
    let data = push(
        &amd.session_dyn(&bad, NOW + 180),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert_eq!(data.sync.action, Action::Pushed);
    assert!(data.sync.message.contains("Could not clear playing.json"));
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 120, Some(1))));
}

/// Delegates to a `MemoryRemote`, but every read of `playing.json` is unreachable.
struct FlakyMark<'a>(&'a MemoryRemote);

impl Remote for FlakyMark<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.0.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        if path.ends_with("playing.json") {
            return Err(save_relay::Error::Unreachable("blip".into()));
        }
        self.0.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        self.0.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.0.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.0.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.0.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.0.delete(path)
    }
}

#[test]
fn an_unreachable_mark_read_on_a_reachable_server_is_an_error_not_no_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    tablet.save("tablet saves");
    tablet.push(&w.remote, NOW);
    tablet.pull(&w.remote, NOW + 60, None, false);
    assert!(mark(&w.remote).is_some());

    // A launch on the tablet would push these edits if a failed read counted as no mark.
    tablet.save("new local saves");
    let before_state = w.remote.read(&layout().state_path(GAME));
    let before_mark = mark(&w.remote);
    let before_history = w.remote.list(&layout().history_dir(GAME)).unwrap();
    let flaky = FlakyMark(&w.remote);
    for machine in [&amd, &tablet] {
        let before_last = machine.store.load_last(GAME).unwrap();
        let before_saves = machine.saves();
        for anyway in [false, true] {
            let result = pull(
                &machine.session_dyn(&flaky, NOW + 120),
                &machine.game,
                &machine.store,
                None,
                anyway,
            );
            assert!(
                matches!(result, Err(save_relay::Error::Unreachable(_))),
                "{result:?}"
            );
            assert_eq!(machine.saves(), before_saves);
            assert_eq!(machine.store.load_last(GAME).unwrap(), before_last);
            assert_eq!(w.remote.read(&layout().state_path(GAME)), before_state);
            assert_eq!(mark(&w.remote), before_mark);
            assert_eq!(
                w.remote.list(&layout().history_dir(GAME)).unwrap(),
                before_history
            );
        }
        let status = status(
            &machine.session_dyn(&flaky, NOW + 120),
            &machine.game,
            &machine.store,
        );
        assert!(
            matches!(status, Err(save_relay::Error::Unreachable(_))),
            "{status:?}"
        );
    }
}

// Owner ruling 2026-12-05 (#364): "Keep the lock until quit". A checkpoint (the app went to the
// background, the game goes on) uploads but keeps the mark and the play session; only a push
// (the quit) clears them.

#[test]
fn a_checkpoint_uploads_but_keeps_the_mark_and_the_session_until_the_quit() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    let launched = mark(&w.remote);
    assert_eq!(launched, Some(mark_for(AMD, NOW + 60, Some(1))));
    let session = amd.store.load_session(GAME).unwrap();
    assert!(session.is_some());

    amd.save("two");
    let data = amd.checkpoint(&w.remote, NOW + 120);
    assert_eq!(data.sync.action, Action::Pushed);
    assert_eq!(data.sync.revision, Some(2));
    assert_eq!(
        mark(&w.remote),
        launched,
        "the mark stays as the launch wrote it"
    );
    assert_eq!(amd.store.load_session(GAME).unwrap(), session);

    // Another machine still sees the game open on the handheld.
    let data = tablet.pull(&w.remote, NOW + 180, None, false);
    assert_eq!(data.sync.action, Action::Held);
    assert_eq!(tablet.saves(), None);

    // A checkpoint with nothing new is a no-op that keeps them too.
    let data = amd.checkpoint(&w.remote, NOW + 240);
    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(mark(&w.remote), launched);

    // The quit clears both.
    let data = amd.push(&w.remote, NOW + 300);
    assert_eq!(data.sync.action, Action::Noop);
    assert_eq!(mark(&w.remote), None);
    assert_eq!(amd.store.load_session(GAME).unwrap(), None);
    let data = tablet.pull(&w.remote, NOW + 360, None, false);
    assert_eq!(data.sync.action, Action::Pulled);
    assert_eq!(tablet.saves(), Some(b"two".to_vec()));
}

#[test]
fn a_checkpoint_writes_its_mark_back_when_none_is_there() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let data = amd.checkpoint(&w.remote, NOW + 120);
    assert_eq!(data.sync.action, Action::Pushed);
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 120, Some(2))));
}

#[test]
fn a_checkpoint_leaves_another_machines_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    // The tablet plays past the handheld's mark.
    tablet.pull(&w.remote, NOW + 120, None, true);
    let theirs = mark(&w.remote);
    assert_eq!(theirs.as_ref().map(|m| m.device.as_str()), Some(TABLET));

    amd.save("two");
    let data = amd.checkpoint(&w.remote, NOW + 180);
    assert_eq!(data.sync.action, Action::Pushed);
    assert_eq!(mark(&w.remote), theirs);
}

#[test]
fn a_deferred_checkpoint_changes_nothing() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    let launched = mark(&w.remote);
    let session = amd.store.load_session(GAME).unwrap();
    let before = snapshot(&w.remote);

    amd.save("two");
    w.remote.set_reachable(false);
    let data = amd.checkpoint(&w.remote, NOW + 120);
    w.remote.set_reachable(true);
    assert_eq!(data.sync.action, Action::Deferred);
    assert_eq!(snapshot(&w.remote), before);
    assert_eq!(mark(&w.remote), launched);
    assert_eq!(amd.store.load_session(GAME).unwrap(), session);
}

// #365: every push and checkpoint raises the push-waiting flag before it sends anything; only a
// sync that leaves the saves in step lowers it. `status` reports it.

fn waiting(m: &Machine, remote: &MemoryRemote, now: u64) -> bool {
    status(&m.session(remote, now), &m.game, &m.store)
        .unwrap()
        .push_waiting
}

#[test]
fn a_push_that_goes_leaves_no_push_waiting_flag() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    assert_eq!(amd.push(&w.remote, NOW).sync.action, Action::Pushed);
    assert!(!amd.store.push_waiting(GAME));
    assert!(!waiting(&amd, &w.remote, NOW + 1));
    amd.save("two");
    assert_eq!(
        amd.checkpoint(&w.remote, NOW + 60).sync.action,
        Action::Pushed
    );
    assert!(!amd.store.push_waiting(GAME));
}

#[test]
fn a_deferred_push_raises_the_flag_and_the_next_start_sends_the_saves_and_lowers_it() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);

    amd.save("two");
    w.remote.set_reachable(false);
    assert_eq!(amd.push(&w.remote, NOW + 120).sync.action, Action::Deferred);
    w.remote.set_reachable(true);
    assert!(amd.store.push_waiting(GAME));
    assert!(waiting(&amd, &w.remote, NOW + 150));

    let data = amd.pull(&w.remote, NOW + 180, None, false);
    assert_eq!(data.sync.action, Action::Pushed);
    assert!(!amd.store.push_waiting(GAME));
}

#[test]
fn a_conflicting_push_keeps_the_flag_until_it_is_settled() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    tablet.save("tablet");
    tablet.push(&w.remote, NOW);
    amd.save("amd");
    assert_eq!(amd.push(&w.remote, NOW + 60).sync.action, Action::Conflict);
    assert!(amd.store.push_waiting(GAME));

    let data = push(
        &amd.session(&w.remote, NOW + 120),
        &amd.game,
        &amd.store,
        Some(Resolve::KeepLocal),
    )
    .unwrap();
    assert_eq!(data.sync.action, Action::Pushed);
    assert!(!amd.store.push_waiting(GAME));
}

#[test]
fn the_flag_keeps_its_first_since_and_clearing_twice_is_fine() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.store.mark_push_waiting(GAME, NOW).unwrap();
    assert!(amd.store.push_waiting(GAME));
    // Raising it again keeps the first `since`.
    amd.store.mark_push_waiting(GAME, NOW + 60).unwrap();
    let text = fs::read_to_string(
        w.root
            .join(AMD)
            .join("data")
            .join("push-waiting")
            .join(format!("{GAME}.json")),
    )
    .unwrap();
    assert!(text.contains(&NOW.to_string()), "{text}");
    amd.store.clear_push_waiting(GAME).unwrap();
    amd.store.clear_push_waiting(GAME).unwrap();
    assert!(!amd.store.push_waiting(GAME));
}

#[test]
fn a_conflicting_checkpoint_changes_nothing() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    let launched = mark(&w.remote);
    let session = amd.store.load_session(GAME).unwrap();

    // Another machine plays past the mark and pushes rev 2 (clearing its own mark).
    tablet.pull(&w.remote, NOW + 120, None, true);
    tablet.save("tablet");
    tablet.push(&w.remote, NOW + 180);
    assert_eq!(mark(&w.remote), None);

    // Local saves also changed: an unresolved checkpoint changes nothing and writes no mark back.
    amd.save("amd");
    let before = snapshot(&w.remote);
    let data = amd.checkpoint(&w.remote, NOW + 240);
    assert_eq!(data.sync.action, Action::Conflict);
    assert_eq!(snapshot(&w.remote), before);
    assert_eq!(mark(&w.remote), None);
    assert_eq!(amd.store.load_session(GAME).unwrap(), session);
    assert_eq!(amd.saves(), Some(b"amd".to_vec()));

    // With this device's mark present, an unresolved checkpoint leaves it untouched too.
    w.remote
        .put(
            &layout().playing_path(GAME),
            launched.as_ref().unwrap().to_json().as_bytes(),
            &Precondition::Any,
        )
        .unwrap();
    let before = snapshot(&w.remote);
    let data = amd.checkpoint(&w.remote, NOW + 300);
    assert_eq!(data.sync.action, Action::Conflict);
    assert_eq!(snapshot(&w.remote), before);
    assert_eq!(mark(&w.remote), launched);
    assert_eq!(amd.store.load_session(GAME).unwrap(), session);
    assert_eq!(amd.saves(), Some(b"amd".to_vec()));
}

// #490: ACNH's conditional write-back and retry, ported onto the checkpoint's mark. `keep_mark`
// writes with `Precondition::Absent`, skips a write after another machine pushed (`moved_on`),
// and leaves a mark-waiting flag when the write fails or the server is unreachable; `remark`
// retries the write and clears the flag.

/// Delegates to a `MemoryRemote`, but on this device's first write to `playing.json` another
/// device's mark appears first, as if it landed between the read and the write.
struct InjectMarkOnPut<'a> {
    inner: &'a MemoryRemote,
    injected: AtomicUsize,
}

impl<'a> InjectMarkOnPut<'a> {
    fn new(inner: &'a MemoryRemote) -> Self {
        Self {
            inner,
            injected: AtomicUsize::new(0),
        }
    }
}

impl Remote for InjectMarkOnPut<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        if path.ends_with("/playing.json") && self.injected.fetch_add(1, Ordering::SeqCst) == 0 {
            let theirs = mark_for(TABLET, NOW + 120, Some(2));
            self.inner
                .put(path, theirs.to_json().as_bytes(), &Precondition::Any)?;
        }
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn a_mark_another_device_writes_between_the_checkpoints_read_and_write_survives() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let injecting = InjectMarkOnPut::new(&w.remote);
    let data = checkpoint(
        &amd.session_dyn(&injecting, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();

    assert_eq!(data.sync.action, Action::Pushed);
    // The other device's mark won the conditional write and was left untouched.
    assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 120, Some(2))));
    assert_eq!(
        w.remote
            .file_paths()
            .into_iter()
            .filter(|path| path.ends_with("/playing.json"))
            .count(),
        1
    );
    assert!(!amd.store.mark_waiting(GAME));
}

/// Delegates to a `MemoryRemote`, but every read of `playing.json` is unreachable while `down`
/// is set, as if the mark's file is briefly out of reach on an otherwise reachable server.
struct MarkReadDown<'a> {
    inner: &'a MemoryRemote,
    down: AtomicBool,
}

impl<'a> MarkReadDown<'a> {
    fn new(inner: &'a MemoryRemote) -> Self {
        Self {
            inner,
            down: AtomicBool::new(false),
        }
    }
    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }
}

impl Remote for MarkReadDown<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        if self.down.load(Ordering::SeqCst) && path.ends_with("/playing.json") {
            return Err(save_relay::Error::Unreachable("mark blip".into()));
        }
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn a_checkpoint_whose_write_back_fails_still_pushes_and_remark_writes_the_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let bad = NoMarkWrites(&w.remote);
    let data = checkpoint(
        &amd.session_dyn(&bad, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert_eq!(data.sync.action, Action::Pushed);
    assert!(data.sync.message.contains("Could not write playing.json"));
    assert!(amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), None);

    let outcome = remark(&amd.session(&w.remote, NOW + 180), GAME, &amd.store).unwrap();
    assert_eq!(outcome, RemarkOutcome::Kept);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 180, Some(2))));
}

#[test]
fn an_unreachable_mark_read_at_a_checkpoint_still_pushes_and_remark_recovers() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let down = MarkReadDown::new(&w.remote);
    down.set_down(true);
    let data = checkpoint(
        &amd.session_dyn(&down, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert_eq!(data.sync.action, Action::Pushed);
    assert!(amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), None);

    down.set_down(false);
    let outcome = remark(&amd.session(&w.remote, NOW + 180), GAME, &amd.store).unwrap();
    assert_eq!(outcome, RemarkOutcome::Kept);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 180, Some(2))));
}

#[test]
fn a_remark_after_another_device_pushed_moves_on_and_clears_the_flag() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    // A failed write-back leaves the mark waiting at revision 2.
    amd.save("two");
    let bad = NoMarkWrites(&w.remote);
    checkpoint(
        &amd.session_dyn(&bad, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert!(amd.store.mark_waiting(GAME));

    // The tablet plays past it and pushes revision 3, clearing its own mark.
    tablet.pull(&w.remote, NOW + 180, None, true);
    tablet.save("tablet");
    tablet.push(&w.remote, NOW + 240);
    assert_eq!(mark(&w.remote), None);

    let outcome = remark(&amd.session(&w.remote, NOW + 300), GAME, &amd.store).unwrap();
    assert_eq!(outcome, RemarkOutcome::MovedOn);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), None);
}

#[test]
fn a_remark_with_another_devices_mark_leaves_it_and_clears_the_flag() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let bad = NoMarkWrites(&w.remote);
    checkpoint(
        &amd.session_dyn(&bad, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert!(amd.store.mark_waiting(GAME));

    // The tablet pulls the same revision and leaves its own mark there.
    tablet.pull(&w.remote, NOW + 180, None, true);
    let theirs = mark_for(TABLET, NOW + 180, Some(2));
    assert_eq!(mark(&w.remote), Some(theirs.clone()));

    let outcome = remark(&amd.session(&w.remote, NOW + 300), GAME, &amd.store).unwrap();
    assert_eq!(outcome, RemarkOutcome::Elsewhere);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), Some(theirs));
}

#[test]
fn remark_without_the_flag_writes_nothing() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);

    let outcome = remark(&amd.session(&w.remote, NOW + 60), GAME, &amd.store).unwrap();
    assert_eq!(outcome, RemarkOutcome::NotWaiting);
    assert_eq!(mark(&w.remote), None);
}

#[test]
fn a_quit_push_and_forget_state_clear_the_mark_waiting_flag() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);

    amd.store.mark_mark_waiting(GAME, NOW + 30).unwrap();
    let data = amd.push(&w.remote, NOW + 60);
    assert_eq!(data.sync.action, Action::Noop);
    assert!(!amd.store.mark_waiting(GAME));

    amd.store.mark_mark_waiting(GAME, NOW + 90).unwrap();
    assert!(amd.store.mark_waiting(GAME));
    amd.store.forget_state(false).unwrap();
    assert!(!amd.store.mark_waiting(GAME));
}

#[test]
fn status_reports_mark_waiting_beside_push_waiting() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    let data = status(&amd.session(&w.remote, NOW + 60), &amd.game, &amd.store).unwrap();
    assert!(!data.mark_waiting);
    let json = serde_json::to_value(&data).unwrap();
    assert_eq!(json["mark_waiting"], false);

    amd.store.mark_mark_waiting(GAME, NOW + 90).unwrap();
    let data = status(&amd.session(&w.remote, NOW + 120), &amd.game, &amd.store).unwrap();
    assert!(data.mark_waiting);
    let json = serde_json::to_value(&data).unwrap();
    assert_eq!(json["mark_waiting"], true);
}

/// Synchronises two threads right before their first `put` to `playing.json`, so two write-backs
/// race on `Precondition::Absent` against the same `MemoryRemote`.
struct BarrierOnMarkPut<'a> {
    inner: &'a MemoryRemote,
    barrier: &'a std::sync::Barrier,
    waited: AtomicBool,
}

impl<'a> BarrierOnMarkPut<'a> {
    fn new(inner: &'a MemoryRemote, barrier: &'a std::sync::Barrier) -> Self {
        Self {
            inner,
            barrier,
            waited: AtomicBool::new(false),
        }
    }
}

impl Remote for BarrierOnMarkPut<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        if path.ends_with("/playing.json") && !self.waited.swap(true, Ordering::SeqCst) {
            self.barrier.wait();
        }
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn two_racing_write_backs_leave_exactly_one_mark() {
    let w = World::new();
    let amd = w.machine(AMD);
    let tablet = w.machine(TABLET);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    tablet.pull(&w.remote, NOW + 120, None, true);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.store.mark_mark_waiting(GAME, NOW + 150).unwrap();
    tablet.store.mark_mark_waiting(GAME, NOW + 150).unwrap();

    let barrier = std::sync::Barrier::new(2);
    let (amd_outcome, tablet_outcome) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            let raced = BarrierOnMarkPut::new(&w.remote, &barrier);
            remark(&amd.session_dyn(&raced, NOW + 180), GAME, &amd.store).unwrap()
        });
        let t = scope.spawn(|| {
            let raced = BarrierOnMarkPut::new(&w.remote, &barrier);
            remark(&tablet.session_dyn(&raced, NOW + 180), GAME, &tablet.store).unwrap()
        });
        (a.join().unwrap(), t.join().unwrap())
    });

    assert_eq!(
        w.remote
            .file_paths()
            .into_iter()
            .filter(|path| path.ends_with("/playing.json"))
            .count(),
        1
    );
    match (amd_outcome, tablet_outcome) {
        (RemarkOutcome::Kept, RemarkOutcome::Elsewhere) => {
            assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 180, Some(1))));
        }
        (RemarkOutcome::Elsewhere, RemarkOutcome::Kept) => {
            assert_eq!(mark(&w.remote), Some(mark_for(TABLET, NOW + 180, Some(1))));
        }
        other => panic!("expected one Kept and one Elsewhere, got {other:?}"),
    }
    assert!(!amd.store.mark_waiting(GAME));
    assert!(!tablet.store.mark_waiting(GAME));
}

#[test]
fn a_later_noop_checkpoint_writes_the_mark_and_clears_mark_waiting() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let bad = NoMarkWrites(&w.remote);
    let first = checkpoint(
        &amd.session_dyn(&bad, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert_eq!(first.sync.action, Action::Pushed);
    assert!(amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), None);

    // No further save changes: the checkpoint is a Noop, writes the mark back, and clears the flag.
    let second = amd.checkpoint(&w.remote, NOW + 180);
    assert_eq!(second.sync.action, Action::Noop);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 180, Some(2))));
}

#[test]
fn a_failed_or_unreachable_remark_keeps_the_mark_waiting_flag() {
    let w = World::new();
    let amd = w.machine(AMD);
    amd.save("one");
    amd.push(&w.remote, NOW);
    amd.pull(&w.remote, NOW + 60, None, false);
    w.remote.delete(&layout().playing_path(GAME)).unwrap();

    amd.save("two");
    let bad = NoMarkWrites(&w.remote);
    checkpoint(
        &amd.session_dyn(&bad, NOW + 120),
        &amd.game,
        &amd.store,
        None,
    )
    .unwrap();
    assert!(amd.store.mark_waiting(GAME));

    w.remote.set_reachable(false);
    let offline = remark(&amd.session(&w.remote, NOW + 150), GAME, &amd.store);
    w.remote.set_reachable(true);
    assert!(
        matches!(offline, Err(save_relay::Error::Unreachable(_))),
        "{offline:?}"
    );
    assert!(amd.store.mark_waiting(GAME));

    let failed = remark(&amd.session_dyn(&bad, NOW + 180), GAME, &amd.store);
    assert!(failed.is_err(), "{failed:?}");
    assert!(amd.store.mark_waiting(GAME));

    let ok = remark(&amd.session(&w.remote, NOW + 210), GAME, &amd.store).unwrap();
    assert_eq!(ok, RemarkOutcome::Kept);
    assert!(!amd.store.mark_waiting(GAME));
    assert_eq!(mark(&w.remote), Some(mark_for(AMD, NOW + 210, Some(2))));
}
