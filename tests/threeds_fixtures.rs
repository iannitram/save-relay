//! The 3DS cases of the test plan (`docs/3ds-testing.md`) that run on the host, on the synthetic
//! fixture generator (`tests/support/threeds_fixtures.rs`): layout round trips between a
//! Checkpoint-style console backup, the save set and an emulator's user folder; archive metadata
//! kept out of the set; the pull rules; and whole trips through the engine (first sync, newest
//! wins with ties and skew, interruption, corruption). Invented title ids and random bytes only:
//! no game data of any kind.
//!
//! The round trip, the conflict and the interrupted pull run over `MemoryRemote` and over each
//! service's fake: `<scenario>::<backend>`.
mod common;
#[path = "common/fake_dav.rs"]
mod fake_dav;
#[path = "support/threeds_fixtures.rs"]
mod threeds_fixtures;

use fake_dav::{FakeDav, FILES};
use save_relay::api::Action;
use save_relay::creds::Secret;
use save_relay::error::Error;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::sync::{history, pull, push, restore, Game, Resolve, Session};
use save_relay::threeds::layout::{self, Archive, ArchiveFile, SAVE_METADATA};
use save_relay::threeds::tie::resolve_conflict;
use save_relay::transfer::read_record;
use save_relay::webdav::WebDav;
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use threeds_fixtures::*;

/// The emulator user folders the doc lists; inside each the tree is the same.
const EMULATOR_ROOTS: [&str; 4] = [
    "azahar-emu",
    "citra-emu",
    "lime3ds-emu",
    "RetroArch/saves/Azahar",
];

#[test]
fn the_generator_is_deterministic_invented_and_inside_the_contract() {
    for seed in 0..64 {
        let save = TitleSave::generate(seed);
        assert_eq!(save, TitleSave::generate(seed), "seed {seed}");
        let unique = save.title.low() >> 8;
        assert!((INVENTED_UNIQUE_FIRST..=INVENTED_UNIQUE_LAST).contains(&unique));
        assert_eq!(save.title.high(), layout::APPLICATION_HIGH);
        assert!(save
            .files
            .contains_key(&ArchiveFile::new(Archive::SaveData, "main").unwrap()));
        assert_eq!(save.extdata_ids().is_empty(), !seed.is_multiple_of(2));
        for path in save.set_paths() {
            assert_eq!(layout::from_set_path(&path).unwrap().set_path(), path);
        }
    }
    assert_ne!(TitleSave::generate(1), TitleSave::generate(3));
    assert_ne!(Rng::new(1).bytes(64), Rng::new(2).bytes(64));
    // A file never starts like a game format, even when the random bytes would.
    let mut rng = Rng::new(7);
    for _ in 0..2000 {
        let bytes = rng.bytes(0x104);
        for magic in [&b"SMDH"[..], b"NCSD", b"NCCH", b"DISA", b"FIRM"] {
            assert_ne!(&bytes[..4], magic);
            assert_ne!(&bytes[0x100..0x104], magic);
        }
    }
}

#[test]
fn console_backup_to_set_to_emulator_to_set_to_console_is_the_same_save() {
    let dir = scratch("round-trip");
    for seed in 0..48 {
        let save = TitleSave::generate(seed);
        let (title, name) = (save.title, save.name.as_str());
        let run = dir.join(seed.to_string());
        let console = run.join("console");
        save.write_checkpoint(&console, "backup 1").unwrap();
        let from_console = TitleSave::read_checkpoint(&console, title, name, "backup 1").unwrap();
        assert_eq!(from_console, save);

        let staged = run.join("staged");
        from_console.write_set(&staged);
        assert_eq!(walk(&staged), save.set_paths());
        let from_set = TitleSave::read_set(&staged, title, name).unwrap();

        for root in EMULATOR_ROOTS {
            let user = run.join(root);
            from_set.write_emulator(&user);
            let (from_emulator, left_out) =
                TitleSave::read_emulator(&user, title, name, &save.extdata_ids());
            assert_eq!(from_emulator, save, "seed {seed}, {root}");
            // Only the device's own bookkeeping stays behind.
            let expected = 1 + 3 * save.extdata_ids().len();
            assert_eq!(left_out.len(), expected, "{left_out:?}");

            let staged_back = run.join(format!("{root}-staged"));
            from_emulator.write_set(&staged_back);
            let back = TitleSave::read_set(&staged_back, title, name).unwrap();
            let console_back = run.join(format!("{root}-console"));
            back.write_checkpoint(&console_back, "backup 1").unwrap();
            assert_eq!(walk(&console_back), walk(&console));
            for rel in walk(&console) {
                assert_eq!(
                    fs::read(console.join(&rel)).unwrap(),
                    fs::read(console_back.join(&rel)).unwrap(),
                    "{rel}"
                );
            }
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn several_extdata_ids_map_through_the_emulator_but_not_a_checkpoint_backup() {
    let dir = scratch("extdata-ids");
    let save = TitleSave::generate_with(5, Extdata::Ids(vec![0x00e0_1234, 0x00e0_5678]));
    assert_eq!(save.extdata_ids().len(), 2);
    save.write_emulator(&dir.join("user"));
    let (back, _) = TitleSave::read_emulator(
        &dir.join("user"),
        save.title,
        &save.name,
        &save.extdata_ids(),
    );
    assert_eq!(back, save);
    let refused = save
        .write_checkpoint(&dir.join("console"), "b")
        .unwrap_err();
    assert!(refused.0.contains("default extdata"), "{refused}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn archive_metadata_never_enters_the_set_and_stays_on_the_device() {
    let dir = scratch("metadata");
    let save = TitleSave::generate_with(11, Extdata::Default);
    let user = dir.join("azahar-emu");
    save.write_emulator(&user);
    let data = title_data_dir(&user, save.title);
    let ext = extdata_dir(&user, save.extdata_ids()[0]);
    let (read, left_out) =
        TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    let mut left: Vec<&str> = left_out.iter().map(|(p, _)| p.as_str()).collect();
    left.sort();
    let rel = |p: &Path| {
        p.strip_prefix(&user)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut expected = vec![
        rel(&data.join(SAVE_METADATA)),
        rel(&ext.join("boss/feed 0")),
        rel(&ext.join("icon")),
        rel(&ext.join("metadata")),
    ];
    expected.sort();
    assert_eq!(left, expected);
    for path in read.set_paths() {
        assert!(!path.contains("metadata") && !path.contains("icon") && !path.contains("boss"));
    }

    // A pull replaces the files and keeps this device's metadata byte for byte.
    let metadata = fs::read(data.join(SAVE_METADATA)).unwrap();
    assert_eq!(metadata.len(), 16);
    let ext_metadata = fs::read(ext.join("metadata")).unwrap();
    let played = save.played(99);
    played.write_set(&dir.join("staged"));
    let pending = azahar_pull(&dir.join("staged"), &user, save.title, &save.extdata_ids()).unwrap();
    assert!(pending.is_empty());
    assert_eq!(fs::read(data.join(SAVE_METADATA)).unwrap(), metadata);
    assert_eq!(fs::read(ext.join("metadata")).unwrap(), ext_metadata);
    let (now, _) = TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(now, played);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_pull_without_the_save_metadata_writes_nothing() {
    let dir = scratch("no-metadata");
    let save = TitleSave::generate_with(12, Extdata::Default);
    let user = dir.join("azahar-emu");
    save.write_emulator(&user);
    fs::remove_file(title_data_dir(&user, save.title).join(SAVE_METADATA)).unwrap();
    let before = snapshot(&user);
    save.played(1).write_set(&dir.join("staged"));
    let refused =
        azahar_pull(&dir.join("staged"), &user, save.title, &save.extdata_ids()).unwrap_err();
    assert!(refused.0.contains("start the game once"), "{refused}");
    assert_eq!(snapshot(&user), before);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn extdata_waits_without_its_folder_and_lands_once_the_game_makes_it() {
    let dir = scratch("pending");
    let save = TitleSave::generate_with(14, Extdata::Default);
    let id = save.extdata_ids()[0];
    // A device where the game has run (save metadata) but never made its extdata.
    let user = dir.join("azahar-emu");
    let save_only = TitleSave {
        files: save
            .files
            .clone()
            .into_iter()
            .filter(|(f, _)| f.archive == Archive::SaveData)
            .collect(),
        ..save.clone()
    };
    save_only.write_emulator(&user);
    save.write_set(&dir.join("staged"));
    let pending = azahar_pull(&dir.join("staged"), &user, save.title, &[id]).unwrap();
    assert_eq!(pending, [id]);
    let (now, left_out) =
        TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(now, save_only, "the save is written, the extdata waits");
    assert!(left_out.iter().any(|(p, _)| p.contains(PENDING_EXTDATA)));
    // Not yet: still waiting.
    assert_eq!(azahar_retry_pending(&user, save.title), [id]);
    // The game makes its extdata folder; the next sync moves the waiting copy in.
    write(&extdata_dir(&user, id).join("metadata"), &[0x11; 16]);
    assert!(azahar_retry_pending(&user, save.title).is_empty());
    let (now, left_out) =
        TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(now, save);
    assert!(!left_out.iter().any(|(p, _)| p.contains(PENDING_EXTDATA)));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_later_pull_clears_the_stale_waiting_extdata_copy() {
    let dir = scratch("stale-pending");
    let save = TitleSave::generate_with(15, Extdata::Default);
    let id = save.extdata_ids()[0];
    // A device where the game has run (save metadata) but never made its extdata folder.
    let user = dir.join("azahar-emu");
    let save_only = TitleSave {
        files: save
            .files
            .clone()
            .into_iter()
            .filter(|(f, _)| f.archive == Archive::SaveData)
            .collect(),
        ..save.clone()
    };
    save_only.write_emulator(&user);
    // The first sync: the save is written, the extdata waits in the title's data folder.
    let staged1 = dir.join("staged-1");
    save.write_set(&staged1);
    assert_eq!(
        azahar_pull(&staged1, &user, save.title, &[id]).unwrap(),
        [id]
    );
    let waiting = title_data_dir(&user, save.title)
        .join(PENDING_EXTDATA)
        .join(id.to_string());
    assert!(waiting.is_dir(), "the extdata waits in {waiting:?}");

    // The game makes its extdata folder, so the next sync no longer waits.
    write(&extdata_dir(&user, id).join("metadata"), &[0x11; 16]);

    // A later, changed copy of the same title. Its extdata differs from the first set's, so a
    // stale waiting copy could not stand in for it.
    let mut later = save.played(15);
    for (file, bytes) in &mut later.files {
        if file.archive == Archive::ExtData(id) {
            bytes.extend_from_slice(b" (played again)");
        }
    }
    assert_ne!(
        save.archive(Archive::ExtData(id)),
        later.archive(Archive::ExtData(id)),
        "the later set's extdata differs from the first set's"
    );
    let staged2 = dir.join("staged-2");
    later.write_set(&staged2);
    let pending = azahar_pull(&staged2, &user, save.title, &[id]).unwrap();

    assert!(pending.is_empty(), "nothing is left waiting: {pending:?}");
    assert!(!waiting.exists(), "the stale waiting copy is gone");
    let (now, _) = TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(now, later, "the emulator holds the later set");
    assert_ne!(now, save, "the emulator does not hold the first set");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_extdata_folder_without_metadata_another_titles_extdata_and_stray_paths_are_refused() {
    let dir = scratch("refusals");
    let save = TitleSave::generate_with(16, Extdata::Default);
    let id = save.extdata_ids()[0];
    let user = dir.join("azahar-emu");
    let staged = dir.join("staged");
    save.write_emulator(&user);
    save.played(2).write_set(&staged);

    // An extdata folder without its metadata: nothing written.
    fs::remove_file(extdata_dir(&user, id).join("metadata")).unwrap();
    let before = snapshot(&user);
    let refused = azahar_pull(&staged, &user, save.title, &[id]).unwrap_err();
    assert!(refused.0.contains("without its metadata"), "{refused}");
    assert_eq!(snapshot(&user), before);
    write(&extdata_dir(&user, id).join("metadata"), &[0x22; 16]);

    // Another title's set: its extdata id is not this device's; both ids are named.
    let other = TitleSave::generate_with(18, Extdata::Default);
    let other_staged = dir.join("other-staged");
    other.write_set(&other_staged);
    let before = snapshot(&user);
    let refused = azahar_pull(&other_staged, &user, save.title, &[id]).unwrap_err();
    let other_id = other.extdata_ids()[0];
    assert!(
        refused.0.contains(&other_id.to_string()) && refused.0.contains(&id.to_string()),
        "{refused}"
    );
    assert_eq!(snapshot(&user), before);

    // Another title's files on the same SD card never join this title's save.
    other.write_emulator(&user);
    let (read, left_out) =
        TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
    assert_eq!(read, save);
    let other_low = format!("{:08x}", other.title.low());
    assert!(left_out.iter().any(|(p, _)| p.contains(&other_low)));
    let before = snapshot(&user);

    // Stray files in a staged set, and extdata without its save, are refused before writing.
    // The upper-case folder must not be this save's own id, or a case-insensitive file system
    // folds it into the save's lower-case folder.
    assert_ne!(id.value(), 0x00E0_1234);
    for (path, why) in [
        ("notes.txt", "not part of a 3DS save set"),
        ("extdata/f000000b/x", "shared"),
        ("extdata/00E01234/x", "8 lowercase hex"),
    ] {
        let bad = dir.join(format!("bad-{}", path.replace('/', "-")));
        save.write_set(&bad);
        write(&bad.join(path), b"synthetic");
        let refused = azahar_pull(&bad, &user, save.title, &[id]).unwrap_err();
        assert!(refused.0.contains(why), "{path}: {refused}");
    }
    let ext_only = dir.join("ext-only");
    write(&ext_only.join(format!("extdata/{id}/x")), b"synthetic");
    let refused = azahar_pull(&ext_only, &user, save.title, &[id]).unwrap_err();
    assert!(refused.0.contains("no savedata/"), "{refused}");
    assert_eq!(snapshot(&user), before, "nothing was written");
    fs::remove_dir_all(dir).unwrap();
}

/// Every file under `dir` and its bytes.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    walk(dir)
        .into_iter()
        .map(|rel| {
            let bytes = fs::read(dir.join(&rel)).unwrap();
            (rel, bytes)
        })
        .collect()
}

// ---- through the engine ----

/// One device: its staging folder (the saves folder the client hands the engine) and its
/// local store.
struct Device {
    name: &'static str,
    staging: PathBuf,
    store: LocalStore,
}

fn device(root: &Path, name: &'static str) -> Device {
    Device {
        name,
        staging: root.join(name).join("staging"),
        store: LocalStore::new(AppDirs {
            config: root.join(name).join("config"),
            data: root.join(name).join("data"),
        }),
    }
}

fn relay_layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

fn session<'a>(remote: &'a dyn Remote, device: &Device, now: u64) -> Session<'a> {
    Session {
        remote,
        layout: relay_layout(),
        device: device.name.into(),
        now,
    }
}

fn game(save: &TitleSave, device: &Device) -> Game {
    Game {
        manifest: layout::manifest(save.title, &save.name),
        saves_dir: device.staging.clone(),
    }
}

/// Replaces a device's staged set with `save`, every file dated `mtime`.
fn stage(device: &Device, save: &TitleSave, mtime: u64) {
    let _ = fs::remove_dir_all(&device.staging);
    save.write_set(&device.staging);
    for rel in walk(&device.staging) {
        fs::File::options()
            .write(true)
            .open(device.staging.join(rel))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(mtime))
            .unwrap();
    }
}

/// A file of a history entry on the service.
fn entry_file(remote: &dyn Remote, game: &str, entry: &str, path: &str) -> Vec<u8> {
    let path = format!("{}/{path}", relay_layout().entry_dir(game, entry));
    remote
        .get(&path)
        .unwrap_or_else(|e| panic!("{path} is on the service: {e}"))
        .0
}

/// Every file path on the service under `dir`, folders left out.
fn remote_files(remote: &dyn Remote, dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    for entry in remote.list(dir).unwrap() {
        let path = if dir.is_empty() {
            entry.name
        } else {
            format!("{dir}/{}", entry.name)
        };
        if entry.is_dir {
            out.extend(remote_files(remote, &path));
        } else {
            out.push(path);
        }
    }
    out
}

// ---- the backends ----

/// The in-memory server.
fn memory(check: impl Fn(&dyn Remote)) {
    common::memory(|remote, _| check(remote));
}

/// Dropbox over `FakeDropbox`.
fn dropbox(check: impl Fn(&dyn Remote)) {
    common::dropbox(|remote, _| check(remote));
}

/// Google Drive over `FakeDrive`.
fn drive(check: impl Fn(&dyn Remote)) {
    common::drive(|remote, _| check(remote));
}

/// Nextcloud: the real WebDAV client over `FakeDav`.
fn nextcloud(check: impl Fn(&dyn Remote)) {
    check(&WebDav::new(
        FILES,
        "alex",
        Secret::new("pw"),
        FakeDav::new(),
    ));
}

const T0: u64 = 1_793_476_260;

/// Console backup, push, pull on the tablet, emulator tree, played, and back to a new console
/// backup, for each seed (an even seed has extdata).
fn a_console_save_round_trips(remote: &dyn Remote, root: &Path, seeds: &[u64]) {
    for &seed in seeds {
        let save = TitleSave::generate(seed);
        let run = root.join(seed.to_string());
        let (console, tablet) = (device(&run, "console"), device(&run, "tablet"));
        let backups = run.join("checkpoint");
        let user = run.join("azahar-emu");

        // The console: its Checkpoint-style snapshot, staged and pushed.
        save.write_checkpoint(&backups, "before push").unwrap();
        let snap =
            TitleSave::read_checkpoint(&backups, save.title, &save.name, "before push").unwrap();
        stage(&console, &snap, T0 - 10);
        let sent = push(
            &session(remote, &console, T0),
            &game(&save, &console),
            &console.store,
            None,
        )
        .unwrap();
        assert_eq!(sent.sync.action, Action::Pushed);

        // The tablet: the game has run once (metadata, an extdata folder when it has extdata).
        let mut fresh = save.clone();
        fresh.files.values_mut().for_each(|b| b.clear());
        fresh.write_emulator(&user);
        let pulled = pull(
            &session(remote, &tablet, T0 + 10),
            &game(&save, &tablet),
            &tablet.store,
            None,
            false,
        )
        .unwrap();
        assert_eq!(pulled.sync.action, Action::Pulled);
        let pending = azahar_pull(&tablet.staging, &user, save.title, &save.extdata_ids()).unwrap();
        assert!(pending.is_empty());
        let (on_tablet, _) =
            TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
        assert_eq!(on_tablet, save);

        // Played on the tablet, pushed, pulled on the console into a new backup folder.
        let played = on_tablet.played(seed);
        played.write_emulator(&user);
        let (read, _) =
            TitleSave::read_emulator(&user, save.title, &save.name, &save.extdata_ids());
        stage(&tablet, &read, T0 + 20);
        let sent = push(
            &session(remote, &tablet, T0 + 30),
            &game(&save, &tablet),
            &tablet.store,
            None,
        )
        .unwrap();
        assert_eq!(sent.sync.action, Action::Pushed);
        let back = pull(
            &session(remote, &console, T0 + 40),
            &game(&save, &console),
            &console.store,
            None,
            false,
        )
        .unwrap();
        assert_eq!(back.sync.action, Action::Pulled);
        let staged = TitleSave::read_set(&console.staging, save.title, &save.name).unwrap();
        staged.write_checkpoint(&backups, "after pull").unwrap();
        let after =
            TitleSave::read_checkpoint(&backups, save.title, &save.name, "after pull").unwrap();
        assert_eq!(after, played);
        // Nothing local-only ever reached the service.
        let sent = remote_files(remote, "");
        assert!(
            sent.iter().any(|path| path.ends_with("/savedata/main")),
            "{sent:?}"
        );
        for path in sent {
            assert!(
                !path.ends_with(SAVE_METADATA) && !path.contains("/boss/"),
                "{path}"
            );
            assert!(!path.ends_with("/icon"), "{path}");
        }
    }
}

mod a_console_save_reaches_the_emulator_through_the_engine_and_comes_back {
    use super::*;

    #[test]
    fn memory() {
        let root = scratch("engine-trip-memory");
        super::memory(|remote| a_console_save_round_trips(remote, &root, &[20, 21, 22, 23]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dropbox() {
        let root = scratch("engine-trip-dropbox");
        super::dropbox(|remote| a_console_save_round_trips(remote, &root, &[20, 21]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn drive() {
        let root = scratch("engine-trip-drive");
        super::drive(|remote| a_console_save_round_trips(remote, &root, &[20, 21]));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nextcloud() {
        let root = scratch("engine-trip-nextcloud");
        super::nextcloud(|remote| a_console_save_round_trips(remote, &root, &[20, 21]));
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_first_sync_prefers_the_service_copy_and_keeps_the_local_one() {
    let root = scratch("first-sync");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(30, Extdata::Default);
    let (console, tablet) = (device(&root, "console"), device(&root, "tablet"));
    stage(&console, &save, T0 - 100);
    push(
        &session(&remote, &console, T0),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();

    // The tablet already has its own, newer save of the title, and no record.
    let local = save.played(31);
    stage(&tablet, &local, T0 + 500);
    let first = pull(
        &session(&remote, &tablet, T0 + 600),
        &game(&save, &tablet),
        &tablet.store,
        None,
        false,
    )
    .unwrap();
    assert_eq!(first.sync.action, Action::Conflict);
    assert_eq!(
        TitleSave::read_set(&tablet.staging, save.title, &save.name).unwrap(),
        local
    );
    // The first-sync rule (`threeds::tie`): the service's copy, even though the local one is
    // newer.
    let resolve = resolve_conflict(&first.sync);
    assert_eq!(resolve, Some(Resolve::KeepServer));
    let settled = pull(
        &session(&remote, &tablet, T0 + 600),
        &game(&save, &tablet),
        &tablet.store,
        resolve,
        false,
    )
    .unwrap();
    assert_eq!(settled.sync.action, Action::Pulled);
    assert_eq!(
        TitleSave::read_set(&tablet.staging, save.title, &save.name).unwrap(),
        save
    );
    let backup = settled.sync.backup.expect("the local save is kept");
    let id = save.title.game_id();
    assert_eq!(
        entry_file(&remote, &id, &backup, "savedata/main"),
        local.files[&main()]
    );
    fs::remove_dir_all(root).unwrap();
}

fn main() -> ArchiveFile {
    ArchiveFile::new(Archive::SaveData, "main").unwrap()
}

/// The console's and the tablet's save times of two copies changed since the last sync, and
/// which wins. The tablet's clock may run fast or slow: the times are each device's own.
const TWO_CHANGED: [(u64, u64, &str); 5] = [
    (T0 + 100, T0 + 200, "tablet"),
    (T0 + 200, T0 + 100, "console"),
    (T0 + 150, T0 + 150, "console"), // a tie: the service's copy (pushed first)
    (T0 + 100, T0 + 86_400, "tablet"), // the tablet's clock a day fast
    (T0 + 100, T0 - 86_400, "console"), // the tablet's clock a day slow
];

/// One case of `TWO_CHANGED`: the winner is current, the loser is a history entry and can be
/// restored.
fn two_changed_copies_settle(
    remote: &dyn Remote,
    root: &Path,
    n: usize,
    seed: u64,
    extdata: Extdata,
) {
    let (console_time, tablet_time, winner) = TWO_CHANGED[n];
    let save = TitleSave::generate_with(seed, extdata);
    let (console, tablet) = (device(root, "console"), device(root, "tablet"));
    stage(&console, &save, T0 - 1000);
    push(
        &session(remote, &console, T0 - 900),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();
    pull(
        &session(remote, &tablet, T0 - 800),
        &game(&save, &tablet),
        &tablet.store,
        None,
        false,
    )
    .unwrap();

    // Both play. The console pushes first, with its own clock's time.
    let on_console = save.played(1);
    let on_tablet = save.played(2);
    stage(&console, &on_console, console_time);
    push(
        &session(remote, &console, console_time),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();
    stage(&tablet, &on_tablet, tablet_time);
    let now = tablet_time.max(console_time) + 1;
    let report = push(
        &session(remote, &tablet, now),
        &game(&save, &tablet),
        &tablet.store,
        None,
    )
    .unwrap();
    assert_eq!(report.sync.action, Action::Conflict, "case {n}");
    let resolve = resolve_conflict(&report.sync).expect("both sides have a time");
    let settled = push(
        &session(remote, &tablet, now),
        &game(&save, &tablet),
        &tablet.store,
        Some(resolve),
    )
    .unwrap();
    let id = save.title.game_id();
    let current = history(&session(remote, &tablet, now), &id)
        .unwrap()
        .current
        .unwrap();
    let backup = settled.sync.backup.expect("the loser is kept");
    let (won, lost) = if winner == "tablet" {
        (&on_tablet, &on_console)
    } else {
        (&on_console, &on_tablet)
    };
    assert_eq!(
        entry_file(remote, &id, &current, "savedata/main"),
        won.files[&main()],
        "case {n}"
    );
    assert_eq!(
        entry_file(remote, &id, &backup, "savedata/main"),
        lost.files[&main()],
        "case {n}"
    );
    assert_eq!(
        TitleSave::read_set(&tablet.staging, save.title, &save.name).unwrap(),
        *won
    );
    let kept = read_record(remote, &relay_layout(), &id, &backup).unwrap();
    assert_eq!(
        kept.files.len(),
        lost.files.len(),
        "the whole losing set is kept"
    );
    restore(
        &session(remote, &tablet, now + 1),
        &game(&save, &tablet),
        &tablet.store,
        &backup,
    )
    .unwrap();
    assert_eq!(
        TitleSave::read_set(&tablet.staging, save.title, &save.name).unwrap(),
        *lost,
        "case {n}: the loser is restored"
    );
}

mod two_changed_copies_newest_wins_and_the_loser_is_kept_whatever_the_clocks_say {
    use super::*;

    #[test]
    fn memory() {
        for n in 0..TWO_CHANGED.len() {
            let root = scratch(&format!("newest-memory-{n}"));
            super::memory(|remote| {
                two_changed_copies_settle(remote, &root, n, 40 + n as u64, Extdata::Default)
            });
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn dropbox() {
        // The tablet wins with extdata, the console wins without.
        for (n, extdata) in [(0, Extdata::Default), (1, Extdata::None)] {
            let root = scratch(&format!("newest-dropbox-{n}"));
            super::dropbox(|remote| {
                two_changed_copies_settle(remote, &root, n, 40 + n as u64, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn drive() {
        // The tablet wins with extdata, the console wins without.
        for (n, extdata) in [(0, Extdata::Default), (1, Extdata::None)] {
            let root = scratch(&format!("newest-drive-{n}"));
            super::drive(|remote| {
                two_changed_copies_settle(remote, &root, n, 40 + n as u64, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn nextcloud() {
        // The tablet wins with extdata, the console wins without.
        for (n, extdata) in [(0, Extdata::Default), (1, Extdata::None)] {
            let root = scratch(&format!("newest-nextcloud-{n}"));
            super::nextcloud(|remote| {
                two_changed_copies_settle(remote, &root, n, 40 + n as u64, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }
}

/// A service whose reads fail after `ok` of them, as a connection lost mid-pull.
struct CutShort<'a> {
    inner: &'a dyn Remote,
    ok: Cell<usize>,
}

impl Remote for CutShort<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        if self.ok.get() == 0 {
            return Err(Error::Unreachable("connection lost (test)".into()));
        }
        self.ok.set(self.ok.get() - 1);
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
    fn needs_rev_marker(&self) -> bool {
        self.inner.needs_rev_marker()
    }
}

/// The tablet's pull of a newer revision is cut after every possible number of reads.
fn an_interrupted_pull_leaves_no_partial_save(
    remote: &dyn Remote,
    root: &Path,
    seed: u64,
    extdata: Extdata,
) {
    let save = TitleSave::generate_with(seed, extdata);
    let (console, tablet) = (device(root, "console"), device(root, "tablet"));
    stage(&console, &save, T0 - 100);
    push(
        &session(remote, &console, T0),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();
    pull(
        &session(remote, &tablet, T0 + 1),
        &game(&save, &tablet),
        &tablet.store,
        None,
        false,
    )
    .unwrap();
    let newer = save.played(51);
    stage(&console, &newer, T0 + 50);
    push(
        &session(remote, &console, T0 + 60),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();

    let before = snapshot(&tablet.staging);
    let mut cut_at = 0;
    loop {
        let cut = CutShort {
            inner: remote,
            ok: Cell::new(cut_at),
        };
        let result = pull(
            &session(&cut, &tablet, T0 + 70),
            &game(&save, &tablet),
            &tablet.store,
            None,
            false,
        );
        match result {
            Ok(report) if report.sync.action == Action::Pulled => break,
            // Cut short (an error, or the start read failing as offline): nothing changed here.
            Ok(report) => {
                assert_eq!(
                    report.sync.action,
                    Action::Offline,
                    "cut after {cut_at} reads"
                );
                assert_eq!(
                    snapshot(&tablet.staging),
                    before,
                    "cut after {cut_at} reads"
                );
            }
            Err(_) => assert_eq!(
                snapshot(&tablet.staging),
                before,
                "cut after {cut_at} reads"
            ),
        }
        cut_at += 1;
        assert!(cut_at < 100, "the pull never completed");
    }
    assert!(cut_at > 1, "the pull was cut at least once mid-download");
    assert_eq!(
        TitleSave::read_set(&tablet.staging, save.title, &save.name).unwrap(),
        newer
    );
}

mod an_interrupted_pull_leaves_no_partial_save_and_the_next_one_completes {
    use super::*;

    #[test]
    fn memory() {
        let root = scratch("interrupted-memory");
        super::memory(|remote| {
            an_interrupted_pull_leaves_no_partial_save(remote, &root, 50, Extdata::Default)
        });
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dropbox() {
        for (seed, extdata) in [(50, Extdata::Default), (51, Extdata::None)] {
            let root = scratch(&format!("interrupted-dropbox-{seed}"));
            super::dropbox(|remote| {
                an_interrupted_pull_leaves_no_partial_save(remote, &root, seed, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn drive() {
        for (seed, extdata) in [(50, Extdata::Default), (51, Extdata::None)] {
            let root = scratch(&format!("interrupted-drive-{seed}"));
            super::drive(|remote| {
                an_interrupted_pull_leaves_no_partial_save(remote, &root, seed, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn nextcloud() {
        for (seed, extdata) in [(50, Extdata::Default), (51, Extdata::None)] {
            let root = scratch(&format!("interrupted-nextcloud-{seed}"));
            super::nextcloud(|remote| {
                an_interrupted_pull_leaves_no_partial_save(remote, &root, seed, extdata.clone())
            });
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn corrupted_data_on_the_service_is_refused_and_nothing_is_replaced() {
    let root = scratch("corrupted");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(60, Extdata::Default);
    let (console, tablet) = (device(&root, "console"), device(&root, "tablet"));
    stage(&console, &save, T0 - 100);
    push(
        &session(&remote, &console, T0),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();
    let id = save.title.game_id();
    let entry = history(&session(&remote, &console, T0), &id)
        .unwrap()
        .current
        .unwrap();
    let path = format!("{}/savedata/main", relay_layout().entry_dir(&id, &entry));
    let mut bytes = remote.read(&path).unwrap();
    bytes.push(0x5a);
    remote.put(&path, &bytes, &Precondition::Any).unwrap();

    let local = save.played(61);
    stage(&tablet, &local, T0 - 50);
    let before = snapshot(&tablet.staging);
    let result = pull(
        &session(&remote, &tablet, T0 + 10),
        &game(&save, &tablet),
        &tablet.store,
        Some(Resolve::KeepServer),
        false,
    );
    assert!(
        matches!(result, Err(Error::Server(ref m)) if m.contains("hash mismatch")),
        "{result:?}"
    );
    assert_eq!(snapshot(&tablet.staging), before);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_engine_uploads_nothing_from_a_mis_mapped_or_stray_staged_set() {
    let root = scratch("engine-refusals");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(70, Extdata::Default);
    let console = device(&root, "console");
    // An emulator tree staged as is (a client that forgot to map it): nothing is in the 3DS
    // scope (`savedata/**`, `extdata/**`), so nothing is uploaded.
    let _ = fs::remove_dir_all(&console.staging);
    save.write_emulator(&console.staging);
    let report = push(
        &session(&remote, &console, T0),
        &game(&save, &console),
        &console.store,
        None,
    )
    .unwrap();
    assert_eq!(report.sync.action, Action::Noop);
    assert!(remote.file_paths().is_empty(), "nothing was uploaded");

    // A set with an extdata folder in Azahar's upper case (mapped without `set_path`): refused.
    // The folder is a second invented id with hex letters, not the save's own: on a
    // case-insensitive file system (Windows, macOS) the save's id in upper case would fold into
    // its lower-case folder and the set would be valid.
    let upper = 0x00EF_ABCD;
    assert!((INVENTED_UNIQUE_FIRST..=INVENTED_UNIQUE_LAST).contains(&upper));
    assert!(save.extdata_ids().iter().all(|id| id.value() != upper));
    let folder = format!("{upper:08X}");
    assert_ne!(
        folder,
        folder.to_ascii_lowercase(),
        "the folder name has upper case"
    );
    stage(&console, &save, T0);
    write(
        &console.staging.join(format!("extdata/{folder}/x")),
        b"synthetic",
    );
    match push(
        &session(&remote, &console, T0),
        &game(&save, &console),
        &console.store,
        None,
    ) {
        Err(Error::StateInvalid(message)) => assert!(message.contains("lowercase"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(remote.file_paths().is_empty(), "nothing was uploaded");
    fs::remove_dir_all(root).unwrap();
}
