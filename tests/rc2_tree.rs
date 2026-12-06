//! The compatibility rule's locked test (`docs/adr/0007-compatibility-rule.md`, #377): a 1.x
//! build reads a server tree as `v1.0.0-rc.2` wrote it.
//!
//! `tests/fixtures/rc2_tree/` was produced by running the code at tag `v1.0.0-rc.2` itself (two
//! devices, `desktop` then `handheld`, `pull` and `push` over an in-memory server that asks for
//! revision claims, as a WebDAV server does), and the files were copied out unchanged. Every
//! save in it is synthetic text. Do not edit, regenerate or reformat a fixture file to make
//! this test pass: a failure here means the current build no longer reads what rc.2 wrote,
//! which the rule forbids. `.gitattributes` keeps the bytes as they are on every OS.

use save_relay::api::{Action, HistoryData};
use save_relay::card::Card;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::presence::Mark;
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition, Remote};
use save_relay::scan::hash_bytes;
use save_relay::state::{LastSynced, ServerState};
use save_relay::sync::{history, pull, push, Game, Session};
use save_relay::transfer::read_record;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const GAME: &str = "synthetic-game";
const FIXTURE: &str = "tests/fixtures/rc2_tree";
const FIRST: &str = "20261101T114000Z-desktop";
const SECOND: &str = "20261102T120000Z-handheld";
/// Well after the last time in the tree (2026-11-02T13:00:00Z).
const NOW: u64 = 1_793_700_000;
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Every fixture file and the SHA-256 of its bytes, as copied out of the rc.2 run.
const LOCKED: &[(&str, &str)] = &[
    (
        "history/20261101T114000Z-desktop/.save-relay-card.json",
        "582d328d4396dbbceeead3b922f09310fb7617210b49ca519680feded9615731",
    ),
    (
        "history/20261101T114000Z-desktop/.save-relay-files.json",
        "8c4d057a3b5f0d20ff63fe151da2f3aa5063261841f731820d099dff1dd0277b",
    ),
    (
        "history/20261101T114000Z-desktop/profile/options.sav",
        "89187d57abd5cf152305d6acc8920f220caaa7e89b03ffc228ed5c1f85546779",
    ),
    (
        "history/20261101T114000Z-desktop/slot1.sav",
        "a9c15697f121129f07d102214e9e833097f55f843edcff1daa94002546d5c888",
    ),
    (
        "history/20261102T120000Z-handheld/.save-relay-card.json",
        "c9c12b230dd78c1ef6bcf068cb49fd7d318debfc5a33df7eccb8b1bd10b45a02",
    ),
    (
        "history/20261102T120000Z-handheld/.save-relay-files.json",
        "c5aa40e71c736ef69f7245996e535fd5ed3df52d19f181e4c2b8c3bfaf555804",
    ),
    (
        "history/20261102T120000Z-handheld/profile/options.sav",
        "89187d57abd5cf152305d6acc8920f220caaa7e89b03ffc228ed5c1f85546779",
    ),
    (
        "history/20261102T120000Z-handheld/slot1.sav",
        "026cd37b35ad6c1a28580f965537f3841e18fded182de963b95b38b92d3e4789",
    ),
    (
        "playing.json",
        "548633bbf91c25c9649141ad220b43d5b8eb1d7380d27b72da81fa098442ddf6",
    ),
    (
        "rev/1",
        "23968510c869c07592c057a0f74342c142521deaec85d1bbc59ec12b26da8a92",
    ),
    (
        "rev/2",
        "7e2e3b7389d5a9ea7fab0db605d1882a30132555a918c55cd4720f9b303021a7",
    ),
    (
        "state.json",
        "1c0a79531f68a76f52bf02d775d8ed24704b44d12a12af075580928c8cd5d770",
    ),
];

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

fn fixture_file(relative: &str) -> Vec<u8> {
    let path = Path::new(FIXTURE)
        .join("save-relay")
        .join(GAME)
        .join(relative);
    fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn fixture_text(relative: &str) -> String {
    String::from_utf8(fixture_file(relative)).unwrap()
}

/// The rc.2 tree, copied into an in-memory server.
fn server() -> MemoryRemote {
    let remote = MemoryRemote::new();
    for (relative, _) in LOCKED {
        let path = format!("{}/{relative}", layout().game_dir(GAME));
        ensure_dir(&remote, path.rsplit_once('/').unwrap().0).unwrap();
        remote
            .put(&path, &fixture_file(relative), &Precondition::Any)
            .unwrap();
    }
    remote
}

struct Machine {
    root: PathBuf,
    game: Game,
    store: LocalStore,
}

impl Machine {
    fn new() -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-rc2-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"synthetic-game","name":"Synthetic Game","saves_from":"launcher","saves":{},"include":["**/*.sav"],"exclude":[]}"#,
        )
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
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn session<'a>(remote: &'a dyn Remote, device: &str, now: u64) -> Session<'a> {
    Session {
        remote,
        layout: layout(),
        device: device.into(),
        now,
    }
}

#[test]
fn the_fixture_is_the_bytes_rc2_wrote() {
    for (relative, digest) in LOCKED {
        assert_eq!(&hash_bytes(&fixture_file(relative)), digest, "{relative}");
    }
    let found = {
        let mut names = Vec::new();
        let base = Path::new(FIXTURE).join("save-relay").join(GAME);
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            for child in fs::read_dir(dir).unwrap() {
                let path = child.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let name = path.strip_prefix(&base).unwrap();
                    names.push(name.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        names.sort();
        names
    };
    let expected: Vec<String> = LOCKED.iter().map(|(name, _)| name.to_string()).collect();
    assert_eq!(
        found, expected,
        "a file was added to or removed from the tree"
    );
}

#[test]
fn every_record_rc2_wrote_still_parses() {
    let state = ServerState::from_json(&fixture_text("state.json")).unwrap();
    assert_eq!(state.format, 1);
    assert_eq!(state.game, GAME);
    assert_eq!(state.revision, 2);
    assert_eq!(state.device, "handheld");
    assert_eq!(state.entry, SECOND);
    assert_eq!(
        state
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.size))
            .collect::<Vec<_>>(),
        [("profile/options.sav", 18), ("slot1.sav", 41)]
    );

    let mark = Mark::from_json(&fixture_text("playing.json")).unwrap();
    assert_eq!(mark.format, 1);
    assert_eq!(mark.device, "handheld");
    assert_eq!(mark.since, "2026-11-02T13:00:00Z");
    assert_eq!(mark.revision_read, Some(2));

    let first = Card::from_json(&fixture_text(&format!(
        "history/{FIRST}/.save-relay-card.json"
    )))
    .unwrap();
    assert_eq!(first.device, "desktop");
    assert_eq!(first.place.as_deref(), Some("Synthetic Chapter 1"));
    assert_eq!(first.playtime_secs, None);
    let second = Card::from_json(&fixture_text(&format!(
        "history/{SECOND}/.save-relay-card.json"
    )))
    .unwrap();
    assert_eq!(second.playtime_secs, Some(1800));
    assert_eq!(second.picture, None);

    // The revision claims a WebDAV server holds name the entry of their revision.
    assert_eq!(fixture_text("rev/1"), FIRST);
    assert_eq!(fixture_text("rev/2"), SECOND);

    let remote = server();
    for entry in [FIRST, SECOND] {
        let record = read_record(&remote, &layout(), GAME, entry).unwrap();
        assert_eq!(record.files.len(), 2, "{entry}");
    }
}

#[test]
fn a_local_record_without_saves_folder_still_parses() {
    // What rc.2's `LastSynced::to_json` wrote before it learned the saves folder: the field is
    // `null` (rc.1 records may lack it altogether).
    let text = r#"{
  "format": 1,
  "game": "synthetic-game",
  "revision": 2,
  "time": "2026-11-02T12:00:00Z",
  "saves_folder": null,
  "files": []
}
"#;
    let last = LastSynced::from_json(text).unwrap();
    assert_eq!((last.revision, last.saves_folder), (2, None));
    let without = text.replace("  \"saves_folder\": null,\n", "");
    assert_eq!(LastSynced::from_json(&without).unwrap().saves_folder, None);
}

#[test]
fn history_reads_both_entries_with_their_cards() {
    let remote = server();
    let data: HistoryData = history(&session(&remote, "new-device", NOW), GAME).unwrap();
    assert_eq!(data.current.as_deref(), Some(SECOND));
    let names: Vec<&str> = data.entries.iter().map(|e| e.entry.as_str()).collect();
    assert_eq!(names, [SECOND, FIRST], "newest first");
    assert!(data.entries[0].current && !data.entries[1].current);
    assert_eq!(
        data.entries[1].card.as_ref().unwrap().place.as_deref(),
        Some("Synthetic Chapter 1")
    );
}

#[test]
fn a_new_machine_is_held_then_pulls_the_rc2_saves_and_pushes_on_top() {
    let remote = server();
    let machine = Machine::new();
    let s = session(&remote, "new-device", NOW);

    // rc.2's open-elsewhere mark still holds a launch.
    let held = pull(&s, &machine.game, &machine.store, None, false).unwrap();
    assert_eq!(held.sync.action, Action::Held);
    assert_eq!(held.held.as_ref().unwrap().device, "handheld");
    assert!(!machine.game.saves_dir.join("slot1.sav").exists());

    // Playing anyway pulls revision 2 byte for byte, and reports its card.
    let pulled = pull(&s, &machine.game, &machine.store, None, true).unwrap();
    assert_eq!(pulled.sync.action, Action::Pulled);
    assert_eq!(pulled.sync.revision, Some(2));
    assert_eq!(
        pulled.server_card.as_ref().unwrap().place.as_deref(),
        Some("Synthetic Chapter 2")
    );
    for (relative, source) in [
        ("slot1.sav", format!("history/{SECOND}/slot1.sav")),
        (
            "profile/options.sav",
            format!("history/{SECOND}/profile/options.sav"),
        ),
    ] {
        assert_eq!(
            fs::read(machine.game.saves_dir.join(relative)).unwrap(),
            fixture_file(&source),
            "{relative}"
        );
    }

    // A push on top of rc.2's revision 2 makes revision 3 and leaves rc.2's entries alone.
    fs::write(
        machine.game.saves_dir.join("slot1.sav"),
        "synthetic save, slot one, third version\n",
    )
    .unwrap();
    let pushed = push(
        &session(&remote, "new-device", NOW + 600),
        &machine.game,
        &machine.store,
        None,
    )
    .unwrap();
    assert_eq!(pushed.sync.action, Action::Pushed);
    assert_eq!(pushed.sync.revision, Some(3));
    let state = ServerState::from_json(
        std::str::from_utf8(&remote.read(&layout().state_path(GAME)).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!((state.format, state.revision), (1, 3));
    for entry in [FIRST, SECOND] {
        for file in ["slot1.sav", "profile/options.sav"] {
            let path = format!("{}/{file}", layout().entry_dir(GAME, entry));
            assert_eq!(
                remote.read(&path).unwrap(),
                fixture_file(&format!("history/{entry}/{file}")),
                "{entry}/{file}"
            );
        }
    }
}
