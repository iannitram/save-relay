//! `save-relay 3ds list|pull|push|wrap` (#397): synthetic Azahar trees of each desktop platform
//! round-trip through the CLI on the Dropbox, Google Drive and Nextcloud fakes, with the 3DS
//! conflict rule, the refusals, and `wrap` around a stand-in emulator. Invented title ids and
//! random bytes only.
//!
//! The `live_nextcloud` test runs the built binary against a real server (CI's `integration`
//! job); see `tests/cli_webdav.rs` for its variables.
#[allow(dead_code)]
mod common;
#[path = "common/fake_dav.rs"]
mod fake_dav;
#[path = "support/threeds_fixtures.rs"]
mod threeds_fixtures;

use fake_dav::{FakeDav, FILES};
use save_relay::cli::{run_with_3ds, Net, ThreeDsHost};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{MemoryStore, Secret};
use save_relay::fake::{FakeDrive, FakeDropbox, SIGN_IN_CODE};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, LocalStore};
use save_relay::platform::{AppDirs, PathVars, Platform};
use save_relay::remote::{MemoryRemote, Remote};
use save_relay::threeds::desktop;
use save_relay::threeds::layout::{self, ExtdataId};
use save_relay::webdav::WebDav;
use save_relay::Error;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use threeds_fixtures::*;

const T0: u64 = 1_793_476_260;

struct NoNetwork;

impl Transport for NoNetwork {
    fn send(&self, _request: &Request) -> save_relay::Result<Response> {
        Err(Error::Unreachable("no network in this test".into()))
    }
}

/// One desktop: its own local records and its own home folder, set up for Nextcloud so that the
/// remote passed to the command is the one it syncs with.
struct Desktop {
    platform: Platform,
    store: LocalStore,
    vars: PathVars,
    env: Vec<(&'static str, String)>,
    user: PathBuf,
    running: Cell<bool>,
    /// Once this file holds what the stand-in emulator writes, the process list shows an
    /// AppImage's helper for this many more checks: the emulator has quit, its mount has not.
    lingers: RefCell<Option<(PathBuf, u32)>>,
    creds: MemoryStore,
    transport: Arc<dyn Transport>,
}

fn desktop_machine(root: &Path, name: &str, platform: Platform) -> Desktop {
    let base = root.join(name);
    let home = base.join("home");
    let roaming = base.join("roaming");
    let user = match platform {
        Platform::Windows => roaming.join("Azahar"),
        Platform::Mac => home.join("Library/Application Support/Azahar"),
        _ => home.join(".local/share/azahar-emu"),
    };
    let store = LocalStore::new(AppDirs {
        config: base.join("config"),
        data: base.join("data"),
    });
    store
        .save_config(&Config {
            format: save_relay::local::FORMAT,
            server: "https://cloud.example.org".into(),
            user: "alex".into(),
            root: "save-relay".into(),
            device: name.into(),
        })
        .unwrap();
    Desktop {
        platform,
        store,
        vars: PathVars {
            home: home.clone(),
            data: base.join("data"),
            config: base.join("config"),
            documents: None,
        },
        env: vec![
            ("HOME", home.to_string_lossy().into_owned()),
            ("APPDATA", roaming.to_string_lossy().into_owned()),
        ],
        user,
        running: Cell::new(false),
        lingers: RefCell::new(None),
        creds: MemoryStore::new(),
        transport: Arc::new(NoNetwork),
    }
}

impl Desktop {
    /// One command line; returns the exit code and what it printed.
    fn run(&self, remote: &dyn Remote, now: u64, args: &[&str]) -> (i32, String) {
        self.run_with_input(remote, now, args, "")
    }

    fn run_with_input(
        &self,
        remote: &dyn Remote,
        now: u64,
        args: &[&str],
        input: &str,
    ) -> (i32, String) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let var = |name: &str| {
            self.env
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        };
        let processes = || {
            if let Some((file, left)) = self.lingers.borrow_mut().as_mut() {
                let quit = fs::read(file).is_ok_and(|bytes| bytes.ends_with(PLAYED));
                if quit && *left > 0 {
                    *left -= 1;
                    return Ok(vec!["/home/deck/Applications/azahar.AppImage".to_string()]);
                }
            }
            Ok(vec![if self.running.get() {
                "azahar".to_string()
            } else {
                "init".to_string()
            }])
        };
        let host = ThreeDsHost {
            platform: self.platform,
            var: &var,
            current_dir: None,
            processes: &processes,
        };
        // Registrations of the test's own, for the sign-ins of the second-cloud test.
        let client = Client {
            id: "test-id",
            secret: Some("test-secret"),
        };
        let net = Net {
            transport: self.transport.clone(),
            open_browser: &|_| Ok(()),
            clients: ClientSet {
                google_desktop: client,
                google_device: client,
                dropbox: Client {
                    id: "test-key",
                    secret: None,
                },
            },
            game_mode: false,
            clock: || T0 + 5000,
        };
        let mut out = Vec::new();
        let code = run_with_3ds(
            &args,
            &mut input.as_bytes(),
            &mut out,
            remote,
            &self.creds,
            &self.store,
            &self.vars,
            now,
            &net,
            &host,
        );
        (code, String::from_utf8(out).unwrap())
    }

    /// A `--json` command that must succeed; returns its `data`.
    fn ok(&self, remote: &dyn Remote, now: u64, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        let (code, out) = self.run(remote, now, &args);
        assert_eq!(code, 0, "{args:?}: {out}");
        serde_json::from_str::<Value>(&out).unwrap()["data"].clone()
    }

    /// The device's own archive metadata for `save`, its files empty: the game has run once.
    fn started(&self, save: &TitleSave) {
        let mut fresh = save.clone();
        fresh.files.values_mut().for_each(Vec::clear);
        fresh.write_emulator(&self.user);
    }

    /// Writes `save` as played here at `mtime`.
    fn plays(&self, save: &TitleSave, mtime: u64) {
        save.write_emulator(&self.user);
        for file in save.files.keys() {
            fs::File::options()
                .write(true)
                .open(self.user.join(file.emulator_path(save.title)))
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(mtime))
                .unwrap();
        }
    }

    fn save(&self, like: &TitleSave) -> TitleSave {
        TitleSave::read_emulator(&self.user, like.title, &like.name, &like.extdata_ids()).0
    }
}

fn dropbox(check: impl Fn(&dyn Remote)) {
    common::dropbox(|remote, _| check(remote));
}

fn drive(check: impl Fn(&dyn Remote)) {
    common::drive(|remote, _| check(remote));
}

fn nextcloud(check: impl Fn(&dyn Remote)) {
    check(&WebDav::new(
        FILES,
        "alex",
        Secret::new("pw"),
        FakeDav::new(),
    ));
}

/// Played on Windows, continued on a Mac, then on Linux, and back on Windows: every file the
/// same at each step, with each platform's own folder found without `--user-dir`.
fn round_trip(remote: &dyn Remote) {
    let root = scratch("cli-round-trip");
    let save = TitleSave::generate_with(30, Extdata::Default);
    let title = save.title.to_string();
    let windows = desktop_machine(&root, "windows", Platform::Windows);
    let mac = desktop_machine(&root, "mac", Platform::Mac);
    let linux = desktop_machine(&root, "linux", Platform::Linux);

    windows.plays(&save, T0 - 100);
    let listed = windows.ok(remote, T0, &["3ds", "list"]);
    assert_eq!(listed["titles"][0]["title_id"], title);
    let sent = windows.ok(remote, T0, &["3ds", "push", &title]);
    assert_eq!(sent["action"], "pushed");
    assert_eq!(sent["game"], save.title.game_id());

    let mut current = save.clone();
    for (step, machine) in [&mac, &linux, &windows].into_iter().enumerate() {
        let now = T0 + 100 * (step as u64 + 1);
        if step < 2 {
            machine.started(&save);
            // The empty files the game made are older than what the service holds.
            for file in save.files.keys() {
                fs::File::options()
                    .write(true)
                    .open(machine.user.join(file.emulator_path(save.title)))
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(T0 - 1000))
                    .unwrap();
            }
        }
        let pulled = machine.ok(remote, now, &["3ds", "pull", &title]);
        assert_eq!(pulled["action"], "pulled", "step {step}");
        assert_eq!(pulled["pending_extdata"], serde_json::json!([]));
        assert_eq!(machine.save(&save), current, "step {step}");
        current = current.played(step as u64);
        machine.plays(&current, now + 10);
        let sent = machine.ok(remote, now + 20, &["3ds", "push", &title]);
        assert_eq!(sent["action"], "pushed", "step {step}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn round_trip_dropbox() {
    dropbox(round_trip);
}

#[test]
fn round_trip_drive() {
    drive(round_trip);
}

#[test]
fn round_trip_nextcloud() {
    nextcloud(round_trip);
}

#[test]
fn a_first_sync_takes_the_service_copy_and_the_local_one_restores() {
    let root = scratch("cli-first");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(31, Extdata::Default);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);

    // Newer on this machine, but never synced: the service still wins.
    let local = save.played(7);
    two.plays(&local, T0 + 500);
    let data = two.ok(&remote, T0 + 600, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled");
    assert_eq!(
        two.save(&save).files[&main_file()],
        save.files[&main_file()]
    );
    let entry = data["backup"].as_str().unwrap().to_string();

    let manifest = root.join("manifest.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&layout::manifest(save.title, "")).unwrap(),
    )
    .unwrap();
    let restored = root.join("restored");
    fs::create_dir_all(&restored).unwrap();
    two.ok(
        &remote,
        T0 + 700,
        &[
            "restore",
            &game,
            &entry,
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            restored.to_str().unwrap(),
        ],
    );
    let back = TitleSave::read_set(&restored, save.title, &save.name).unwrap();
    assert_eq!(back.files, local.files);
    fs::remove_dir_all(root).unwrap();
}

fn main_file() -> layout::ArchiveFile {
    layout::ArchiveFile::new(layout::Archive::SaveData, "main").unwrap()
}

/// Both changed since their last sync: the newer copy wins, and a tie goes to the service's.
#[test]
fn two_changed_copies_newest_wins_and_a_tie_goes_to_the_service() {
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(32, Extdata::None);
    let title = save.title.to_string();
    for (name, local_time, local_wins) in [
        ("older", T0 + 100, false),
        ("tie", T0 + 1000, false),
        ("newer", T0 + 1001, true),
    ] {
        let remote = if name == "older" {
            &remote
        } else {
            &MemoryRemote::new()
        };
        let root = scratch(&format!("cli-{name}"));
        let one = desktop_machine(&root, "one", Platform::Linux);
        let two = desktop_machine(&root, "two", Platform::Linux);
        one.plays(&save, T0 - 100);
        one.ok(remote, T0, &["3ds", "push", &title]);
        two.started(&save);
        two.ok(remote, T0 + 10, &["3ds", "pull", &title]);
        two.ok(remote, T0 + 20, &["3ds", "push", &title]);

        let theirs = save.played(1);
        one.plays(&theirs, T0 + 900);
        one.ok(remote, T0 + 1000, &["3ds", "push", &title]);
        let mine = save.played(2);
        two.plays(&mine, local_time);
        let data = two.ok(remote, T0 + 2000, &["3ds", "push", &title]);
        let expected = if local_wins { &mine } else { &theirs };
        assert_eq!(
            data["action"],
            if local_wins { "pushed" } else { "pulled" },
            "{name}: {data}"
        );
        assert_eq!(
            two.save(&save).files[&main_file()],
            expected.files[&main_file()],
            "{name}"
        );
        assert!(data["backup"].is_string(), "{name}: the loser is kept");
        fs::remove_dir_all(root).unwrap();
    }
}

/// #894: the `3ds` commands never ask, so neither a settled conflict nor a held game leaves a
/// pending choice that a late `answer` could apply.
#[test]
fn a_conflict_and_a_held_game_leave_no_question_for_answer() {
    let root = scratch("cli-no-question");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(41, Extdata::None);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    let asks_nothing = |after: &str| {
        assert_eq!(two.store.load_pending(&game).unwrap(), None, "{after}");
        for answer in ["keep-local", "keep-server", "play-anyway"] {
            let (code, out) = two.run(&remote, T0 + 9000, &["answer", &game, answer, "--json"]);
            assert_eq!(code, 2, "{after}: {out}");
            assert!(out.contains("no_pending_choice"), "{after}: {out}");
        }
    };
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);
    two.started(&save);
    two.ok(&remote, T0 + 10, &["3ds", "pull", &title]);
    two.ok(&remote, T0 + 20, &["3ds", "push", &title]);

    one.plays(&save.played(1), T0 + 900);
    one.ok(&remote, T0 + 1000, &["3ds", "push", &title]);
    two.plays(&save.played(2), T0 + 1100);
    let data = two.ok(&remote, T0 + 2000, &["3ds", "pull", &title]);
    assert!(data["backup"].is_string(), "both changed: {data}");
    asks_nothing("a conflict");
    two.ok(&remote, T0 + 2100, &["3ds", "push", &title]);

    one.ok(&remote, T0 + 3000, &["3ds", "pull", &title]);
    let (code, out) = two.run(&remote, T0 + 4000, &["3ds", "pull", &title]);
    assert_eq!(code, 6, "{out}");
    asks_nothing("a held game");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_running_azahar_and_a_game_never_started_are_refused_with_nothing_written() {
    let root = scratch("cli-refused");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(33, Extdata::Default);
    let title = save.title.to_string();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.running.set(true);
    let (code, out) = one.run(&remote, T0, &["3ds", "push", &title]);
    assert_ne!(code, 0);
    assert!(out.contains("Azahar is running"), "{out}");
    assert!(remote.file_paths().is_empty());
    one.running.set(false);
    one.ok(&remote, T0, &["3ds", "push", &title]);

    // The game never ran here: nothing is pulled, and no record says it was.
    fs::create_dir_all(&two.user).unwrap();
    let (code, out) = two.run(&remote, T0 + 10, &["3ds", "pull", &title]);
    assert_ne!(code, 0);
    assert!(out.contains("start the game once"), "{out}");
    assert!(walk(&two.user).is_empty());
    assert!(two
        .store
        .load_last(&save.title.game_id())
        .unwrap()
        .is_none());

    // Once started, the same pull works.
    two.started(&save);
    two.ok(&remote, T0 + 20, &["3ds", "pull", &title]);
    assert_eq!(two.save(&save), save);
    fs::remove_dir_all(root).unwrap();
}

/// A pull whose set cannot be applied is forgotten: the next one fetches it again instead of
/// pushing the old save over it.
#[test]
fn an_extdata_id_must_be_given_and_a_refused_pull_is_not_recorded() {
    let root = scratch("cli-extdata");
    let remote = MemoryRemote::new();
    let extra = 0x00e0_5678;
    let save = TitleSave::generate_with(34, Extdata::Ids(vec![extra]));
    let title = save.title.to_string();
    let game = save.title.game_id();
    let id = ExtdataId::new(u64::from(extra)).unwrap().to_string();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title, "--extdata-id", &id]);
    // Without the flag the extdata would be dropped from the service.
    let (code, out) = one.run(&remote, T0 + 10, &["3ds", "push", &title]);
    assert_ne!(code, 0);
    assert!(out.contains("--extdata-id"), "{out}");

    let old = save.played(3);
    let mut old_save = old.clone();
    old_save
        .files
        .retain(|f, _| f.archive == layout::Archive::SaveData);
    two.plays(&old_save, T0 - 500);
    let (code, out) = two.run(&remote, T0 + 20, &["3ds", "pull", &title]);
    assert_ne!(code, 0);
    assert!(out.contains("not this device's"), "{out}");
    assert_eq!(two.save(&old_save).files, old_save.files);
    assert!(two.store.load_last(&game).unwrap().is_none());

    // No extdata folder here yet: the save lands and the extdata waits.
    let data = two.ok(
        &remote,
        T0 + 30,
        &["3ds", "pull", &title, "--extdata-id", &id],
    );
    assert_eq!(data["action"], "pulled");
    assert_eq!(data["pending_extdata"], serde_json::json!([id]));
    // A push in the meantime keeps the waiting copy on the service.
    let data = two.ok(
        &remote,
        T0 + 40,
        &["3ds", "push", &title, "--extdata-id", &id],
    );
    assert_eq!(data["action"], "noop", "{data}");
    assert_eq!(data["pending_extdata"], serde_json::json!([id]));

    // The game makes the extdata folder: the next sync moves the waiting copy into it.
    let folder = extdata_dir(&two.user, ExtdataId::new(u64::from(extra)).unwrap());
    write(&folder.join("metadata"), b"made by the game");
    let data = two.ok(
        &remote,
        T0 + 50,
        &["3ds", "push", &title, "--extdata-id", &id],
    );
    assert_eq!(data["action"], "noop", "{data}");
    assert_eq!(data["pending_extdata"], serde_json::json!([]));
    assert_eq!(two.save(&save).files, save.files);
    assert!(!title_data_dir(&two.user, save.title)
        .join(desktop::PENDING_EXTDATA)
        .exists());
    fs::remove_dir_all(root).unwrap();
}

/// The one folder this tool keeps for a title's SD card: its staged set and its journal.
fn card_state(machine: &Desktop, game: &str) -> PathBuf {
    let state = machine.store.dirs().data.join("3ds").join(game);
    let mut cards: Vec<PathBuf> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(cards.len(), 1, "{cards:?}");
    cards.pop().unwrap()
}

fn none_running() -> save_relay::Result<Vec<String>> {
    Ok(vec!["init".into()])
}

/// A pull's apply ended after the old save folder was moved away (a power cut). The next sync
/// first puts the card back, and the pull is fetched again.
#[test]
fn a_sync_starts_by_undoing_an_apply_that_was_cut_short() {
    let root = scratch("cli-cut");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(37, Extdata::Default);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);
    two.started(&save);
    two.ok(&remote, T0 + 10, &["3ds", "pull", &title]);
    let next = save.played(4);
    one.plays(&next, T0 + 20);
    one.ok(&remote, T0 + 30, &["3ds", "push", &title]);

    // What `3ds pull` would do next, ended between its two renames of the save folder.
    let card = card_state(&two, &game);
    let sdmc = fs::canonicalize(two.user.join("sdmc")).unwrap();
    next.write_set(&root.join("pulled"));
    let cut = desktop::apply_cut_short(
        &root.join("pulled"),
        &sdmc,
        save.title,
        &save.extdata_ids(),
        &card.join("journal.json"),
        &none_running,
        &|step| {
            if step == 1 {
                Err(Error::Io("power cut".into()))
            } else {
                Ok(())
            }
        },
    );
    assert!(cut.is_err());
    let main = two.user.join(main_file().emulator_path(save.title));
    assert!(!main.exists(), "the save folder is away");

    // While Azahar runs nothing is moved back; after it, the card is whole again and in sync.
    two.running.set(true);
    let (code, out) = two.run(&remote, T0 + 40, &["3ds", "pull", &title]);
    assert_ne!(code, 0);
    assert!(out.contains("Azahar is running"), "{out}");
    assert!(!main.exists());
    two.running.set(false);
    let data = two.ok(&remote, T0 + 50, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled", "{data}");
    assert_eq!(data["kept_folders"], serde_json::json!([]));
    assert_eq!(two.save(&save), next);
    assert!(!card.join("journal.json").exists());
    assert!(walk(&two.user)
        .iter()
        .all(|path| !path.contains("save-relay")));
    fs::remove_dir_all(root).unwrap();
}

/// The same cut, but the game was played on the card before the next sync: what was played is
/// never deleted. It stays, the folder from before is set aside and named, and the play is
/// settled against the service by the 3DS rule.
#[test]
fn play_after_a_cut_short_apply_is_kept_and_reported() {
    let root = scratch("cli-cut-played");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(38, Extdata::None);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);
    two.started(&save);
    two.ok(&remote, T0 + 10, &["3ds", "pull", &title]);
    let next = save.played(5);
    one.plays(&next, T0 + 20);
    one.ok(&remote, T0 + 30, &["3ds", "push", &title]);

    let card = card_state(&two, &game);
    let sdmc = fs::canonicalize(two.user.join("sdmc")).unwrap();
    next.write_set(&root.join("pulled"));
    desktop::apply_cut_short(
        &root.join("pulled"),
        &sdmc,
        save.title,
        &[],
        &card.join("journal.json"),
        &none_running,
        &|step| {
            if step == 2 {
                Err(Error::Io("power cut".into()))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    // Azahar is started directly and the game is played for hours on the new save.
    let played = next.played(6);
    two.plays(&played, T0 + 500);

    let data = two.ok(&remote, T0 + 600, &["3ds", "push", &title]);
    assert_eq!(data["action"], "pushed", "{data}");
    assert_eq!(two.save(&save), played);
    let kept = data["kept_folders"].as_array().unwrap();
    assert_eq!(kept.len(), 1, "{data}");
    let kept = PathBuf::from(kept[0].as_str().unwrap());
    assert!(kept.ends_with("00000001.save-relay-kept"), "{kept:?}");
    assert_eq!(
        fs::read(kept.join("main")).unwrap(),
        save.files[&main_file()],
        "the save from before the cut"
    );
    // The other device gets the play.
    let data = one.ok(&remote, T0 + 700, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled");
    assert_eq!(one.save(&save), played);
    fs::remove_dir_all(root).unwrap();
}

/// Two Azahar installs on one machine take turns: each keeps its own history with the service,
/// so play on one that was not synced yet is pushed, not replaced by a first sync.
#[test]
fn two_sd_cards_on_one_machine_each_keep_their_own_last_sync() {
    let root = scratch("cli-two-cards");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(39, Extdata::Default);
    let title = save.title.to_string();
    let a = desktop_machine(&root, "one", Platform::Linux);
    // The second install: the same machine and records, another user folder.
    let second = root.join("second install");
    let b = Desktop {
        user: second.clone(),
        ..desktop_machine(&root, "one", Platform::Linux)
    };
    let b_dir = second.to_str().unwrap();
    let on_b = |command: &'static str| vec!["3ds", command, &title, "--user-dir", b_dir];

    a.plays(&save, T0 - 100);
    assert_eq!(
        a.ok(&remote, T0, &["3ds", "push", &title])["action"],
        "pushed"
    );
    b.started(&save);
    let data = b.ok(&remote, T0 + 10, &on_b("push"));
    assert_eq!(
        data["action"], "pulled",
        "a first sync of this card: {data}"
    );
    assert_eq!(b.save(&save), save);

    // Played on the first install, never synced; the second was synced in between.
    let on_a = save.played(1);
    a.plays(&on_a, T0 + 150);
    let data = a.ok(&remote, T0 + 200, &["3ds", "push", &title]);
    assert_eq!(data["action"], "pushed", "{data}");
    assert_eq!(a.save(&save), on_a);
    // The second install has not changed since its own last sync: it takes the new save.
    let data = b.ok(&remote, T0 + 300, &on_b("pull"));
    assert_eq!(data["action"], "pulled", "{data}");
    assert!(data["backup"].is_null(), "not a conflict: {data}");
    assert_eq!(b.save(&save), on_a);

    // And the other way round.
    let on_b_played = on_a.played(2);
    b.plays(&on_b_played, T0 + 400);
    assert_eq!(
        a.ok(&remote, T0 + 450, &["3ds", "pull", &title])["action"],
        "noop"
    );
    assert_eq!(b.ok(&remote, T0 + 500, &on_b("push"))["action"], "pushed");
    let data = a.ok(&remote, T0 + 600, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled", "{data}");
    assert!(data["backup"].is_null(), "not a conflict: {data}");
    assert_eq!(a.save(&save), on_b_played);
    fs::remove_dir_all(root).unwrap();
}

/// `forget` covers every SD card: the record filed for the card that was not the last one
/// synced goes too, so that card's next sync is a first sync and takes the service's copy.
#[test]
fn forget_also_forgets_the_card_that_was_not_synced_last() {
    let root = scratch("cli-forget-cards");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(41, Extdata::Default);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let a = desktop_machine(&root, "one", Platform::Linux);
    let second = root.join("second install");
    let b = Desktop {
        user: second.clone(),
        ..desktop_machine(&root, "one", Platform::Linux)
    };
    let b_dir = second.to_str().unwrap();

    a.plays(&save, T0 - 100);
    assert_eq!(
        a.ok(&remote, T0, &["3ds", "push", &title])["action"],
        "pushed"
    );
    b.started(&save);
    let on_b = ["3ds", "push", &title, "--user-dir", b_dir];
    assert_eq!(b.ok(&remote, T0 + 10, &on_b)["action"], "pulled");

    let data = a.ok(&remote, T0 + 20, &["forget", &game]);
    let removed: Vec<&str> = data["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| kind.as_str().unwrap())
        .collect();
    assert!(removed.contains(&"last"), "{data}");
    assert!(removed.contains(&"card-last"), "{data}");

    // Played on the first install after the forget: its sync is a first sync all the same.
    a.plays(&save.played(1), T0 + 150);
    let data = a.ok(&remote, T0 + 200, &["3ds", "push", &title]);
    assert_eq!(data["action"], "pulled", "a first sync: {data}");
    assert!(data["local"]["revision"].is_null(), "{data}");
    assert_eq!(a.save(&save), save);
    fs::remove_dir_all(root).unwrap();
}

/// A pull that never reached the card has its record from before in the card's journal:
/// `forget` drops that too, so the next sync does not put the forgotten record back.
#[test]
fn forget_also_forgets_the_pull_noted_in_a_journal() {
    let root = scratch("cli-forget-journal");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(43, Extdata::Default);
    let title = save.title.to_string();
    let game = save.title.game_id();
    let one = desktop_machine(&root, "one", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);
    // What `3ds pull` notes before it fetches, with the run ended right there.
    let card = card_state(&one, &game);
    let sdmc = fs::canonicalize(one.user.join("sdmc")).unwrap();
    desktop::begin_pull(&card.join("journal.json"), &sdmc, &one.store, &game).unwrap();

    let data = one.ok(&remote, T0 + 20, &["forget", &game]);
    assert_eq!(
        data["removed"],
        serde_json::json!(["last", "card-last"]),
        "{data}"
    );
    assert!(!card.join("journal.json").exists());
    one.plays(&save.played(1), T0 + 150);
    let data = one.ok(&remote, T0 + 200, &["3ds", "push", &title]);
    assert_eq!(data["action"], "pulled", "a first sync: {data}");
    assert_eq!(one.save(&save), save);
    fs::remove_dir_all(root).unwrap();
}

// ---- a second cloud ----

/// Dropbox and Google Drive fakes behind one transport; either can be taken down.
struct TwoClouds {
    dropbox: FakeDropbox,
    drive: FakeDrive,
    dropbox_down: Cell<bool>,
}

impl Transport for TwoClouds {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        if !request.url.contains("dropbox") {
            self.drive.send(request)
        } else if self.dropbox_down.get() {
            Err(Error::Unreachable("this cloud is down".into()))
        } else {
            self.dropbox.send(request)
        }
    }
}

/// A desktop signed in to Dropbox, with Google Drive as its second cloud.
#[allow(clippy::arc_with_non_send_sync)]
fn mirrored_machine(root: &Path, name: &str, clouds: &Arc<TwoClouds>) -> Desktop {
    let mut machine = desktop_machine(root, name, Platform::Linux);
    machine.store.clear_config().unwrap();
    machine.transport = clouds.clone();
    let unused = MemoryRemote::new();
    for (line, input) in [
        (
            format!("setup --service dropbox --no-browser --device {name}"),
            String::new(),
        ),
        (
            format!("setup --service dropbox --finish --device {name}"),
            format!("{SIGN_IN_CODE}\n"),
        ),
        (
            format!("setup --service gdrive --mirror --no-browser --device {name}"),
            String::new(),
        ),
        (
            format!("setup --service gdrive --mirror --finish --device {name}"),
            String::new(),
        ),
    ] {
        let args: Vec<&str> = line.split_whitespace().collect();
        let (code, out) = machine.run_with_input(&unused, T0, &args, &input);
        assert_eq!(code, 0, "{line}: {out}");
    }
    machine
}

/// With a second cloud set up, `3ds push` writes to both and `3ds pull` is served by the second
/// when the first is down.
#[test]
#[allow(clippy::arc_with_non_send_sync)]
fn with_a_second_cloud_push_and_pull_go_through_the_mirror() {
    let root = scratch("cli-mirror");
    let clouds = Arc::new(TwoClouds {
        dropbox: FakeDropbox::new(),
        drive: FakeDrive::new(),
        dropbox_down: Cell::new(false),
    });
    let unused = MemoryRemote::new();
    let save = TitleSave::generate_with(40, Extdata::Default);
    let title = save.title.to_string();
    let one = mirrored_machine(&root, "one", &clouds);
    let two = mirrored_machine(&root, "two", &clouds);

    one.plays(&save, T0 - 100);
    let data = one.ok(&unused, T0, &["3ds", "push", &title]);
    assert_eq!(data["action"], "pushed", "{data}");
    assert_eq!(
        data["mirror"],
        serde_json::json!({"served_by": "primary", "verdict": "seed", "pending": false})
    );

    two.started(&save);
    clouds.dropbox_down.set(true);
    let data = two.ok(&unused, T0 + 100, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled", "{data}");
    assert_eq!(data["mirror"]["served_by"], "secondary");
    assert_eq!(two.save(&save), save);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bad_arguments_are_usage_errors() {
    let root = scratch("cli-usage");
    let one = desktop_machine(&root, "one", Platform::Linux);
    let remote = MemoryRemote::new();
    for args in [
        &["3ds", "pull"][..],
        &["3ds", "pull", "nope"],
        &["3ds", "push", "00040000e0000000", "--anyway"],
        &[
            "3ds",
            "push",
            "00040000e0000000",
            "--extdata-id",
            "f000000b",
        ],
        &["3ds", "list", "extra"],
    ] {
        let (code, out) = one.run(&remote, T0, args);
        assert_eq!(code, 2, "{args:?}: {out}");
    }
    // Nowhere to look, and no `--user-dir`.
    let (code, out) = one.run(&remote, T0, &["3ds", "list", "--json"]);
    assert_eq!(code, 2);
    assert!(out.contains("--user-dir"), "{out}");
    fs::remove_dir_all(root).unwrap();
}

// ---- wrap ----

/// Marks the arguments of the stand-in emulator: what follows is the file it writes.
const EMULATOR: &str = "stand-in-emulator-writes";
/// What the stand-in emulator adds to that file.
const PLAYED: &[u8] = b"played in the emulator --json";

/// The stand-in emulator: this test binary run again. It writes the file named after
/// [`EMULATOR`] and exits with 7; run by `cargo test -- --ignored` it does nothing.
#[test]
#[ignore = "the stand-in emulator of the wrap test"]
fn stand_in_emulator() {
    let mut args = std::env::args().skip_while(|a| a != EMULATOR);
    if args.next().is_some() {
        let file = args.next().unwrap();
        // It sees what the pull before it applied.
        let mut bytes = fs::read(&file).unwrap();
        bytes.extend_from_slice(PLAYED);
        fs::write(&file, bytes).unwrap();
        std::process::exit(7);
    }
}

fn emulator_command(file: &Path) -> Vec<String> {
    vec![
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        "--exact".into(),
        "stand_in_emulator".into(),
        "--ignored".into(),
        EMULATOR.into(),
        file.to_string_lossy().into_owned(),
    ]
}

#[test]
fn wrap_pulls_runs_the_emulator_and_pushes_what_it_saved() {
    let root = scratch("cli-wrap");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(35, Extdata::Default);
    let title = save.title.to_string();
    let one = desktop_machine(&root, "one", Platform::Linux);
    let two = desktop_machine(&root, "two", Platform::Linux);
    one.plays(&save, T0 - 100);
    one.ok(&remote, T0, &["3ds", "push", &title]);
    two.started(&save);
    let main = two.user.join(main_file().emulator_path(save.title));
    fs::File::options()
        .write(true)
        .open(&main)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(T0 - 1000))
        .unwrap();

    // As an AppImage: its mount helper keeps the AppImage's name for a moment after the
    // emulator quit, and the push waits for it instead of being refused.
    *two.lingers.borrow_mut() = Some((main.clone(), 3));
    let command = emulator_command(&main);
    let mut args = vec!["3ds", "wrap", &title, "--"];
    args.extend(command.iter().map(String::as_str));
    let (code, out) = two.run(&remote, T0 + 100, &args);
    assert_eq!((code, out.as_str()), (7, ""));
    assert_eq!(two.lingers.borrow().as_ref().unwrap().1, 0);
    let mut expected = save.files[&main_file()].clone();
    expected.extend_from_slice(PLAYED);
    assert_eq!(fs::read(&main).unwrap(), expected);

    let data = one.ok(&remote, T0 + 6000, &["3ds", "pull", &title]);
    assert_eq!(data["action"], "pulled");
    assert_eq!(one.save(&save).files[&main_file()], expected);
    fs::remove_dir_all(root).unwrap();
}

/// No sync can happen (no setup, an unreachable server, bad arguments, Azahar already running):
/// the emulator starts all the same.
#[test]
fn a_sync_failure_never_stops_the_emulator_from_starting() {
    let root = scratch("cli-wrap-fail");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(36, Extdata::None);
    let title = save.title.to_string();
    let one = desktop_machine(&root, "one", Platform::Linux);
    one.plays(&save, T0 - 100);
    let main = one.user.join(main_file().emulator_path(save.title));
    let command = emulator_command(&main);
    let wrap = |words: &[&str]| {
        let mut args = words.to_vec();
        args.push("--");
        args.extend(command.iter().map(String::as_str));
        let before = fs::read(&main).unwrap().len();
        let (code, out) = one.run(&remote, T0, &args);
        assert_eq!((code, out.as_str()), (7, ""), "{words:?}");
        assert!(fs::read(&main).unwrap().len() > before, "{words:?}");
    };
    remote.set_reachable(false);
    wrap(&["3ds", "wrap", &title]);
    remote.set_reachable(true);
    one.running.set(true);
    wrap(&["3ds", "wrap", &title]);
    one.running.set(false);
    wrap(&["3ds", "wrap", "not-a-title"]);
    wrap(&["--json", "3ds", "wrap"]);
    assert!(remote.file_paths().is_empty());
    one.store.clear_config().unwrap();
    wrap(&["3ds", "wrap", &title]);
    fs::remove_dir_all(root).unwrap();
}

// ---- a real server ----

/// The built binary against CI's Nextcloud: push from one user folder, pull into another.
#[test]
#[ignore = "needs a WebDAV server: see tests/cli_webdav.rs"]
fn live_nextcloud() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let get = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let (server, user, password) = (
        get("SR_WEBDAV_SERVER"),
        get("SR_WEBDAV_USER"),
        get("SR_WEBDAV_PASSWORD"),
    );
    let root = scratch("cli-live");
    let save = TitleSave::generate_with(std::process::id().into(), Extdata::Default);
    let title = save.title.to_string();
    let folder = format!(
        "sr-it-3ds-{}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let run = |machine: &str, args: &[&str]| {
        let base = root.join(machine);
        let mut child = Command::new(env!("CARGO_BIN_EXE_save-relay"))
            .args(args)
            .env("HOME", base.join("home"))
            .env("USERPROFILE", base.join("home"))
            .env("APPDATA", base.join("config"))
            .env("LOCALAPPDATA", base.join("data"))
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_DATA_HOME", base.join("data"))
            .env(save_relay::creds::TEST_PASSWORD_VAR, &password)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // Only `setup` reads it.
        let _ = stdin.write_all(format!("{password}\n").as_bytes());
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    for machine in ["one", "two"] {
        run(
            machine,
            &[
                "setup", "--server", &server, "--user", &user, "--device", machine, "--root",
                &folder,
            ],
        );
    }
    let (one, two) = (root.join("one/azahar"), root.join("two/azahar"));
    save.write_emulator(&one);
    let mut fresh = save.clone();
    fresh.files.values_mut().for_each(Vec::clear);
    fresh.write_emulator(&two);
    // The process check is this machine's own: no Azahar runs on a CI runner.
    run(
        "one",
        &["3ds", "push", &title, "--user-dir", one.to_str().unwrap()],
    );
    run(
        "two",
        &["3ds", "pull", &title, "--user-dir", two.to_str().unwrap()],
    );
    let (got, _) = TitleSave::read_emulator(&two, save.title, &save.name, &save.extdata_ids());
    assert_eq!(got, save);
    fs::remove_dir_all(root).unwrap();
}
