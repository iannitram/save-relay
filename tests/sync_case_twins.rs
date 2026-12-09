//! A push of a save set holding `Save.sav` and `save.sav` is refused before anything is
//! uploaded, on every service: Dropbox folds case, and Windows and macOS would collide the two
//! names too, so one file could be lost. The refusal leaves the remote and `state.json` alone;
//! removing one twin lets the same set push.

mod common;

use save_relay::api::Action;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::remote::Remote;
use save_relay::sync::{self, Game, Session};
use save_relay::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const GAME: &str = "fixture";
const NOW: u64 = 1_793_476_260;
static NEXT: AtomicUsize = AtomicUsize::new(0);

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

struct Fixture {
    root: PathBuf,
    game: Game,
    store: LocalStore,
}

impl Fixture {
    fn new() -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "save-relay-case-twins-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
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
        }
    }

    fn session<'a>(&self, remote: &'a dyn Remote) -> Session<'a> {
        Session {
            remote,
            layout: layout(),
            device: "case-twin-device".into(),
            now: NOW,
        }
    }

    fn push(&self, remote: &dyn Remote) -> save_relay::Result<save_relay::api::SyncData> {
        sync::push(&self.session(remote), &self.game, &self.store, None).map(|report| report.sync)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Every path in the remote tree, folders with a trailing `/`.
fn tree(remote: &dyn Remote) -> Vec<String> {
    fn walk(remote: &dyn Remote, dir: &str, out: &mut Vec<String>) {
        let entries = match remote.list(dir) {
            Ok(entries) => entries,
            Err(Error::NotFound(_)) => return,
            Err(error) => panic!("{error}"),
        };
        for entry in entries {
            let path = if dir.is_empty() {
                entry.name.clone()
            } else {
                format!("{dir}/{}", entry.name)
            };
            out.push(if entry.is_dir {
                format!("{path}/")
            } else {
                path.clone()
            });
            if entry.is_dir {
                walk(remote, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(remote, "", &mut out);
    out
}

fn scenario(remote: &dyn Remote) {
    let fixture = Fixture::new();
    let saves = &fixture.game.saves_dir;
    fs::create_dir_all(saves).unwrap();
    fs::write(saves.join("Save.sav"), b"upper").unwrap();
    fs::write(saves.join("save.sav"), b"lower").unwrap();
    // A case-folding disk cannot hold the two names apart; the case being tested only exists
    // on a case-sensitive one (Linux, Proton).
    if fs::read(saves.join("Save.sav")).unwrap() != b"upper" {
        return;
    }

    let before = tree(remote);
    let error = fixture
        .push(remote)
        .expect_err("a set with two names that differ only in case must not push");
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    let message = error.to_string();
    assert!(message.contains("Save.sav"), "{message}");
    assert!(message.contains("save.sav"), "{message}");
    assert!(
        message.contains("differ only in case"),
        "the refusal must say why: {message}"
    );
    assert_eq!(tree(remote), before, "the remote is unchanged");
    let history = sync::history(&fixture.session(remote), GAME).unwrap();
    assert!(history.entries.is_empty(), "{history:?}");
    assert!(history.current.is_none());
    assert_eq!(
        fs::read(saves.join("Save.sav")).unwrap(),
        b"upper",
        "the refusal does not touch the saves"
    );
    assert_eq!(fs::read(saves.join("save.sav")).unwrap(), b"lower");

    // With one twin removed the same set pushes.
    fs::remove_file(saves.join("save.sav")).unwrap();
    let pushed = fixture.push(remote).unwrap();
    assert_eq!(pushed.action, Action::Pushed);
    assert_eq!(
        tree(remote).iter().filter(|p| p.ends_with(".sav")).count(),
        1
    );
}

#[test]
fn memory() {
    common::memory(|remote, _online| scenario(remote));
}

#[test]
fn dropbox() {
    common::dropbox(|remote, _online| scenario(remote));
}

#[test]
fn drive() {
    common::drive(|remote, _online| scenario(remote));
}
