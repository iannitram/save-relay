//! K6 (#437): a pull that replaces local saves first keeps a safety copy of them under
//! `<data>/save-relay/safety/<game>/<UTC stamp>/`, names it in the report, keeps the newest three, replaces
//! nothing when the copy fails, and stops, with nothing replaced, when the game writes a save
//! between the scan and the replace. Against `MemoryRemote`; synthetic saves only.

use save_relay::api::Action;
use save_relay::layout::{entry_name, Layout};
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::scan::{scan, SaveSet};
use save_relay::stamp;
use save_relay::state::{LastSynced, ServerState};
use save_relay::sync::{pull, restore, Game, Session, SAFETY_KEEP};
use save_relay::transfer::upload_entry;
use save_relay::{Error, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const NOW: u64 = 1_793_476_260;
const GAME: &str = "fixture";
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The two saves each revision holds: `a.sav` and `slot/b.sav`.
const FILES: [&str; 2] = ["a.sav", "slot/b.sav"];

struct Fixture {
    root: PathBuf,
    game: Game,
    store: LocalStore,
    remote: MemoryRemote,
}

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

fn scan_all(dir: &Path) -> SaveSet {
    scan(dir, &["**/*.sav".into()], &[]).unwrap()
}

/// Write both saves into `dir` with `tag` in their bytes and an mtime in the past.
fn write_saves(dir: &Path, tag: &str) -> SaveSet {
    for name in FILES {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("{name} {tag}")).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(NOW - 1000))
            .unwrap();
    }
    scan_all(dir)
}

/// Make `path` read-only: the read-only attribute on Windows, no write bits (0o444) on Unix.
fn make_read_only(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

impl Fixture {
    fn new() -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "save-relay-safety-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"fixture","name":"Fixture",
                "saves_from":"launcher","saves":{},
                "include":["**/*.sav"],"exclude":[]}"#,
        )
        .unwrap();
        Fixture {
            game: Game {
                manifest,
                saves_dir: root.join("saves"),
            },
            store: LocalStore::new(AppDirs {
                config: root.join("config"),
                data: root.join("data"),
            }),
            root,
            remote: MemoryRemote::new(),
        }
    }

    /// Local saves tagged `local`, synced at `revision - 1`, and the server at `revision` with
    /// saves tagged `server`: a launch pulls and replaces both files.
    fn ready(&self, revision: u64, local: &str, server: &str) {
        let set = write_saves(&self.game.saves_dir, local);
        self.store
            .save_last(&LastSynced {
                format: 1,
                game: GAME.into(),
                revision: revision - 1,
                time: stamp::rfc3339(NOW - 900),
                saves_folder: None,
                entry: None,
                files: set.files,
            })
            .unwrap();
        let source = self.root.join(format!("source-{revision}"));
        let set = write_saves(&source, server);
        let entry = entry_name(&stamp::entry_stamp(NOW - 800 + revision), "other-device");
        upload_entry(&self.remote, &layout(), GAME, &entry, &source, &set).unwrap();
        let state = ServerState {
            format: 1,
            game: GAME.into(),
            revision,
            device: "other-device".into(),
            time: stamp::rfc3339(NOW - 800 + revision),
            entry,
            files: set.files,
        };
        self.remote
            .put(
                &layout().state_path(GAME),
                state.to_json().as_bytes(),
                &Precondition::Any,
            )
            .unwrap();
    }

    fn pull_with(&self, remote: &dyn Remote, now: u64) -> Result<save_relay::api::SyncReport> {
        let session = Session {
            remote,
            layout: layout(),
            device: "this-device".into(),
            now,
        };
        pull(&session, &self.game, &self.store, None, false)
    }

    fn restore_over(&self, entry: &str, now: u64) -> Result<save_relay::api::RestoreData> {
        self.restore_with(&self.remote, entry, now)
    }

    fn restore_with(
        &self,
        remote: &dyn Remote,
        entry: &str,
        now: u64,
    ) -> Result<save_relay::api::RestoreData> {
        let session = Session {
            remote,
            layout: layout(),
            device: "this-device".into(),
            now,
        };
        restore(&session, &self.game, &self.store, entry)
    }

    /// Upload an extra history entry tagged `tag` at `at`, so a test can restore it.
    fn add_entry_at(&self, at: u64, tag: &str) -> String {
        let source = self.root.join(format!("source-{tag}"));
        let set = write_saves(&source, tag);
        let entry = entry_name(&stamp::entry_stamp(at), "other-device");
        upload_entry(&self.remote, &layout(), GAME, &entry, &source, &set).unwrap();
        entry
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.game.saves_dir.join(name)).unwrap()
    }

    fn safety_root(&self) -> PathBuf {
        self.root.join("data").join("safety").join(GAME)
    }

    /// Every file under the saves folder, so a test can see no part or aside file is left.
    fn saves_folder_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut dirs = vec![self.game.saves_dir.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let relative = path.strip_prefix(&self.game.saves_dir).unwrap();
                    out.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.safety_root(), fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_pull_that_replaces_two_files_keeps_both_old_copies_and_names_the_folder() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let report = fixture.pull_with(&fixture.remote, NOW).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(fixture.read("a.sav"), "a.sav new");
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav new");

    let expected = fixture.safety_root().join(stamp::entry_stamp(NOW));
    assert_eq!(
        report.safety_copy.as_deref(),
        Some(expected.display().to_string().as_str())
    );
    assert_eq!(
        fs::read_to_string(expected.join("a.sav")).unwrap(),
        "a.sav old"
    );
    assert_eq!(
        fs::read_to_string(expected.join("slot").join("b.sav")).unwrap(),
        "slot/b.sav old"
    );
    assert!(
        !expected.starts_with(&fixture.game.saves_dir),
        "never inside the saves folder"
    );
    assert_eq!(fixture.store.safety_copies(GAME).unwrap(), [expected]);

    // The JSON envelope names it too.
    let json = serde_json::to_value(&report).unwrap();
    assert!(json["safety_copy"].is_string(), "{json}");
}

#[test]
fn a_pull_that_replaces_nothing_names_no_copy() {
    let fixture = Fixture::new();
    // No local saves: the pull only adds files.
    fixture.ready(2, "x", "new");
    for name in FILES {
        fs::remove_file(fixture.game.saves_dir.join(name)).unwrap();
    }
    fixture
        .store
        .save_last(&LastSynced {
            format: 1,
            game: GAME.into(),
            revision: 1,
            time: stamp::rfc3339(NOW - 900),
            saves_folder: None,
            entry: None,
            files: Vec::new(),
        })
        .unwrap();
    let report = fixture.pull_with(&fixture.remote, NOW).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(report.safety_copy, None);
    assert!(fixture.store.safety_copies(GAME).unwrap().is_empty());
    let json = serde_json::to_value(&report).unwrap();
    assert!(json["safety_copy"].is_null());
}

#[test]
fn a_fourth_pull_prunes_the_oldest_copy() {
    assert_eq!(SAFETY_KEEP, 3);
    let fixture = Fixture::new();
    let mut copies = Vec::new();
    for revision in 2..=5u64 {
        let tag = format!("r{}", revision - 1);
        fixture.ready(revision, &tag, &format!("r{revision}"));
        let now = NOW + revision * 60;
        let report = fixture.pull_with(&fixture.remote, now).unwrap();
        copies.push(PathBuf::from(report.safety_copy.unwrap()));
    }
    let kept = fixture.store.safety_copies(GAME).unwrap();
    assert_eq!(
        kept,
        [copies[3].clone(), copies[2].clone(), copies[1].clone()]
    );
    assert!(!copies[0].exists(), "the oldest copy is gone");
    assert_eq!(
        fs::read_to_string(copies[3].join("a.sav")).unwrap(),
        "a.sav r4"
    );
}

#[test]
fn two_pulls_in_one_second_keep_two_copies() {
    let fixture = Fixture::new();
    fixture.ready(2, "one", "two");
    let first = fixture.pull_with(&fixture.remote, NOW).unwrap();
    fixture.ready(3, "two", "three");
    let second = fixture.pull_with(&fixture.remote, NOW).unwrap();
    assert_ne!(first.safety_copy, second.safety_copy);
    assert_eq!(fixture.store.safety_copies(GAME).unwrap().len(), 2);
    assert_eq!(
        fixture.store.safety_copies(GAME).unwrap()[0],
        PathBuf::from(second.safety_copy.unwrap())
    );
}

#[cfg(unix)]
#[test]
fn a_failed_copy_replaces_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let root = fixture.safety_root();
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::File::create(root.join("probe")).is_ok() {
        eprintln!("SKIPPED: this user can write a read-only folder (root?)");
        return;
    }
    let result = fixture.pull_with(&fixture.remote, NOW);
    match result {
        Err(Error::Io(message)) => assert!(message.contains("safety copy"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.read("a.sav"), "a.sav old");
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav old");
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);
    assert_eq!(fixture.store.load_last(GAME).unwrap().unwrap().revision, 1);
}

/// A remote that, on the first download of a save, writes `a.sav` as a running game would.
struct GameWrites<'a> {
    inner: &'a MemoryRemote,
    saves: PathBuf,
    done: AtomicBool,
}

impl GameWrites<'_> {
    fn write_once(&self, path: &str) {
        if path.contains("/history/") && !self.done.swap(true, Ordering::SeqCst) {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(self.saves.join("a.sav"))
                .unwrap();
            file.write_all(b" + progress").unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(NOW))
                .unwrap();
        }
    }
}

impl Remote for GameWrites<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.write_once(path);
        self.inner.get(path)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.write_once(path);
        self.inner.get_to(path, out, max)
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

/// A remote that, on the first download of a save, creates `slot/b.sav` (a pull target the scan
/// did not hold) as a running game creating a save would.
struct GameCreatesAtTarget<'a> {
    inner: &'a MemoryRemote,
    saves: PathBuf,
    done: AtomicBool,
}

impl GameCreatesAtTarget<'_> {
    fn create_once(&self, path: &str) {
        if path.contains("/history/") && !self.done.swap(true, Ordering::SeqCst) {
            fs::create_dir_all(self.saves.join("slot")).unwrap();
            fs::write(self.saves.join("slot").join("b.sav"), b"new from game").unwrap();
        }
    }
}

impl Remote for GameCreatesAtTarget<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.create_once(path);
        self.inner.get(path)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.create_once(path);
        self.inner.get_to(path, out, max)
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

/// K6: a file the game creates at a download target that was absent in the scan stops the pull;
/// the new file stays with its bytes and nothing is replaced.
#[test]
fn a_file_the_game_creates_at_a_download_target_stops_the_pull() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    // `slot/b.sav` is a target of this pull but the scan does not hold it.
    fs::remove_file(fixture.game.saves_dir.join("slot/b.sav")).unwrap();
    let local = scan_all(&fixture.game.saves_dir);
    fixture
        .store
        .save_last(&LastSynced {
            format: 1,
            game: GAME.into(),
            revision: 1,
            time: stamp::rfc3339(NOW - 900),
            saves_folder: None,
            entry: None,
            files: local.files,
        })
        .unwrap();
    let remote = GameCreatesAtTarget {
        inner: &fixture.remote,
        saves: fixture.game.saves_dir.clone(),
        done: AtomicBool::new(false),
    };
    let result = fixture.pull_with(&remote, NOW);
    match result {
        Err(Error::Io(message)) => assert!(
            message.contains("slot/b.sav changed during the pull"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
    assert!(
        remote.done.load(Ordering::SeqCst),
        "the game created a save"
    );
    assert_eq!(
        fs::read_to_string(fixture.game.saves_dir.join("slot/b.sav")).unwrap(),
        "new from game",
        "the game's new file stays"
    );
    assert_eq!(fixture.read("a.sav"), "a.sav old", "nothing replaced");
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);
    assert!(
        fixture.store.safety_copies(GAME).unwrap().is_empty(),
        "no copy is kept of a pull that did not happen"
    );
    assert_eq!(fixture.store.load_last(GAME).unwrap().unwrap().revision, 1);
}

#[test]
fn a_save_written_during_the_pull_stops_it_with_nothing_replaced() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let remote = GameWrites {
        inner: &fixture.remote,
        saves: fixture.game.saves_dir.clone(),
        done: AtomicBool::new(false),
    };
    let result = fixture.pull_with(&remote, NOW);
    match result {
        Err(Error::Io(message)) => {
            assert!(
                message.contains("a.sav changed during the pull"),
                "{message}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert!(remote.done.load(Ordering::SeqCst), "the game wrote");
    assert_eq!(
        fixture.read("a.sav"),
        "a.sav old + progress",
        "the game's write stays"
    );
    assert_eq!(
        fixture.read("slot/b.sav"),
        "slot/b.sav old",
        "nothing half-replaced"
    );
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);
    assert!(
        fixture.store.safety_copies(GAME).unwrap().is_empty(),
        "no copy is kept of a pull that did not happen"
    );
    assert_eq!(fixture.store.load_last(GAME).unwrap().unwrap().revision, 1);
}

/// A read-only save is pulled over twice and restored over once: every commit moves the
/// read-only save aside, and the moved-aside file (read-only too on Windows) must be made
/// writable and deleted, or it blocks every later pull. No `.save-relay-prev-*` is left behind.
#[test]
fn a_read_only_save_is_pulled_twice_and_restored_with_no_aside_left() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");

    // Pull one replaces the read-only save; its moved-aside file is read-only too.
    make_read_only(&fixture.game.saves_dir.join("a.sav"));
    fixture.pull_with(&fixture.remote, NOW).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav new");

    // Pull two replaces the save again, made read-only once more.
    fixture.ready(3, "new", "newer");
    make_read_only(&fixture.game.saves_dir.join("a.sav"));
    fixture.pull_with(&fixture.remote, NOW + 60).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav newer");

    // Restore goes through the same commit; run it over a read-only save too.
    make_read_only(&fixture.game.saves_dir.join("a.sav"));
    let old_entry = entry_name(&stamp::entry_stamp(NOW - 800 + 2), "other-device");
    fixture.restore_over(&old_entry, NOW + 120).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav new");

    let left: Vec<String> = fixture
        .saves_folder_files()
        .into_iter()
        .filter(|name| name.contains(".save-relay-prev-"))
        .collect();
    assert!(left.is_empty(), "no moved-aside file is left: {left:?}");
    assert_eq!(
        fixture.saves_folder_files(),
        ["a.sav", "slot/b.sav"],
        "no part or aside file is left"
    );
}

/// Windows: a leftover another program holds open cannot be deleted. The pull still succeeds and
/// replaces the save, its message names the leftover, and the next pull (the holder gone) clears it.
#[cfg(windows)]
#[test]
fn a_leftover_held_open_is_named_by_the_pull_and_cleared_by_the_next_one() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let leftover = fixture.game.saves_dir.join(".save-relay-prev-a.sav");
    fs::write(&leftover, b"stale").unwrap();
    // FILE_SHARE_READ only: no delete sharing, so the delete is refused while this handle is open.
    let holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&leftover)
        .unwrap();
    let report = fixture.pull_with(&fixture.remote, NOW).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav new");
    assert!(
        report.sync.message.contains(".save-relay-prev-a.sav"),
        "the message names the leftover: {}",
        report.sync.message
    );
    drop(holder);

    fixture.ready(3, "new", "newer");
    fixture.pull_with(&fixture.remote, NOW + 60).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav newer");
    assert!(!leftover.exists(), "the next pull cleared the leftover");
}

/// A remote that swaps `saves/extra` with a symlink to `outside` on the first history download
/// (after `scan`), so `commit` sees a symlinked parent component for a file slated to be removed.
#[cfg(unix)]
struct SwapParentWithSymlink<'a> {
    inner: &'a MemoryRemote,
    saves: PathBuf,
    outside: PathBuf,
    done: AtomicBool,
}

#[cfg(unix)]
impl SwapParentWithSymlink<'_> {
    fn swap_once(&self, path: &str) {
        if path.contains("/history/") && !self.done.swap(true, Ordering::SeqCst) {
            let parent = self.saves.join("extra");
            fs::remove_dir_all(&parent).unwrap();
            std::os::unix::fs::symlink(&self.outside, &parent).unwrap();
        }
    }
}

#[cfg(unix)]
impl Remote for SwapParentWithSymlink<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.swap_once(path);
        self.inner.get(path)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.swap_once(path);
        self.inner.get_to(path, out, max)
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

#[cfg(unix)]
#[test]
fn a_symlinked_parent_appearing_after_scan_refuses_pull_without_copying_outside() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let mtime = UNIX_EPOCH + Duration::from_secs(NOW - 1000);
    // A local-only save slated for deletion by rev 2 (never touched by `stage_downloads`).
    let extra_file = fixture.game.saves_dir.join("extra").join("old.sav");
    fs::create_dir_all(extra_file.parent().unwrap()).unwrap();
    fs::write(&extra_file, "extra/old.sav old").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&extra_file)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let local = scan_all(&fixture.game.saves_dir);
    fixture
        .store
        .save_last(&LastSynced {
            format: 1,
            game: GAME.into(),
            revision: 1,
            time: stamp::rfc3339(NOW - 900),
            saves_folder: None,
            entry: None,
            files: local.files,
        })
        .unwrap();
    // Outside folder with the same file name, byte length and mtime so `check_unwritten` alone
    // would not catch the swap; only an upfront `check_no_link` stops `safety_copy` following it.
    let outside = fixture.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("old.sav");
    fs::write(&secret, "outside-secret!!!").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&secret)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    let remote = SwapParentWithSymlink {
        inner: &fixture.remote,
        saves: fixture.game.saves_dir.clone(),
        outside: outside.clone(),
        done: AtomicBool::new(false),
    };
    let result = fixture.pull_with(&remote, NOW);
    match result {
        Err(Error::Io(message)) => {
            assert!(message.contains("extra"), "{message}");
            assert!(message.contains("symbolic link"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(
        remote.done.load(Ordering::SeqCst),
        "the symlink was planted"
    );
    assert_eq!(fixture.read("a.sav"), "a.sav old");
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav old");
    assert_eq!(fs::read_to_string(&secret).unwrap(), "outside-secret!!!");
    let mut top: Vec<String> = fs::read_dir(&fixture.game.saves_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    top.sort();
    assert_eq!(top, ["a.sav", "extra", "slot"]);
    let slot_entries: Vec<String> = fs::read_dir(fixture.game.saves_dir.join("slot"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(slot_entries, ["b.sav"]);
    assert!(
        fixture.store.safety_copies(GAME).unwrap().is_empty(),
        "no safety copy is left behind"
    );
    assert!(
        !fixture.safety_root().exists(),
        "safety_copy never ran and copied nothing outside the saves folder"
    );
    assert_eq!(fixture.store.load_last(GAME).unwrap().unwrap().revision, 1);
}

/// A remote that, on the first save downloaded by a restore (after its scan), writes `a.sav` as a
/// running game would, so the guard can catch it before the server is touched.
struct GameWritesOnDownload<'a> {
    inner: &'a MemoryRemote,
    saves: PathBuf,
    done: AtomicBool,
}

impl GameWritesOnDownload<'_> {
    fn write_once(&self, path: &str) {
        if path.contains("/history/") && !self.done.swap(true, Ordering::SeqCst) {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(self.saves.join("a.sav"))
                .unwrap();
            file.write_all(b" + progress").unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(NOW))
                .unwrap();
        }
    }
}

impl Remote for GameWritesOnDownload<'_> {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> Result<String> {
        self.write_once(path);
        self.inner.get_to(path, out, max)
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

/// K6/#459: a restore with the game idle keeps both old saves in a safety copy, names the folder,
/// and leaves the restored files in place.
#[test]
fn a_restore_keeps_a_safety_copy_and_names_the_folder() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let entry = fixture.add_entry_at(NOW - 900, "older");
    let data = fixture.restore_with(&fixture.remote, &entry, NOW).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav older");
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav older");

    let expected = fixture.safety_root().join(stamp::entry_stamp(NOW));
    assert_eq!(
        data.safety_copy.as_deref(),
        Some(expected.display().to_string().as_str())
    );
    assert_eq!(
        fs::read_to_string(expected.join("a.sav")).unwrap(),
        "a.sav old"
    );
    assert_eq!(
        fs::read_to_string(expected.join("slot").join("b.sav")).unwrap(),
        "slot/b.sav old"
    );
    assert_eq!(fixture.store.safety_copies(GAME).unwrap(), [expected]);
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);

    // The JSON envelope names it too.
    let json = serde_json::to_value(&data).unwrap();
    assert!(json["safety_copy"].is_string(), "{json}");
}

/// K6/#459: a save written between the restore's scan and its commit stops it before the server
/// is touched; the server state and history stay as they were and the local files are not
/// replaced.
#[test]
fn a_save_written_during_the_restore_stops_it_with_the_server_unchanged() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let entry = fixture.add_entry_at(NOW - 900, "older");
    let layout = layout();
    let state_before = fixture.remote.get(&layout.state_path(GAME)).unwrap().0;
    let mut history_before: Vec<String> = fixture
        .remote
        .list(&layout.history_dir(GAME))
        .unwrap()
        .into_iter()
        .map(|child| child.name)
        .collect();
    history_before.sort();

    let remote = GameWritesOnDownload {
        inner: &fixture.remote,
        saves: fixture.game.saves_dir.clone(),
        done: AtomicBool::new(false),
    };
    let result = fixture.restore_with(&remote, &entry, NOW);
    assert!(remote.done.load(Ordering::SeqCst), "the game wrote");
    match result {
        Err(Error::Io(message)) => {
            assert!(
                message.contains("a.sav changed during the pull"),
                "{message}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        fixture.read("a.sav"),
        "a.sav old + progress",
        "the game's write stays"
    );
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav old");
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);

    let state_after = fixture.remote.get(&layout.state_path(GAME)).unwrap().0;
    assert_eq!(state_after, state_before, "the server state is unchanged");
    let mut history_after: Vec<String> = fixture
        .remote
        .list(&layout.history_dir(GAME))
        .unwrap()
        .into_iter()
        .map(|child| child.name)
        .collect();
    history_after.sort();
    assert_eq!(history_after, history_before, "the history is unchanged");
    assert!(
        fixture.store.safety_copies(GAME).unwrap().is_empty(),
        "no copy is kept of a restore that did not happen"
    );
    assert_eq!(fixture.store.load_last(GAME).unwrap().unwrap().revision, 1);
}

/// K6/#459: a restore over a read-only save replaces it, and the copy it keeps is a writable file
/// of our own; no part or moved-aside file is left in the saves folder.
#[test]
fn a_restore_over_a_read_only_save_keeps_a_writable_copy() {
    let fixture = Fixture::new();
    fixture.ready(2, "old", "new");
    let entry = fixture.add_entry_at(NOW - 900, "older");
    make_read_only(&fixture.game.saves_dir.join("a.sav"));

    let data = fixture.restore_with(&fixture.remote, &entry, NOW).unwrap();
    assert_eq!(fixture.read("a.sav"), "a.sav older");
    assert_eq!(fixture.read("slot/b.sav"), "slot/b.sav older");

    let copy = PathBuf::from(data.safety_copy.expect("a copy is named"));
    assert!(copy.starts_with(fixture.safety_root()));
    assert_eq!(fs::read_to_string(copy.join("a.sav")).unwrap(), "a.sav old");
    let kept = fs::metadata(copy.join("a.sav")).unwrap();
    assert!(!kept.permissions().readonly(), "the copy is our own file");
    assert_eq!(fixture.saves_folder_files(), ["a.sav", "slot/b.sav"]);
}
