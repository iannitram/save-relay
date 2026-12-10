//! One machine for the mirror tests (X5-X8): its own saves folder, local records and clock,
//! pushing and pulling through the engine against whichever cloud it is handed. Invented data.
#![allow(dead_code)]
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::remote::Remote;
use save_relay::state::ServerState;
use save_relay::sync::Game;
use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

pub const GAME: &str = "fixture";
pub const START: u64 = 1_793_476_260;
static NEXT: AtomicUsize = AtomicUsize::new(0);

pub fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

pub struct Machine {
    pub root: PathBuf,
    pub game: Game,
    pub store: LocalStore,
    pub device: &'static str,
    pub clock: Cell<u64>,
}

impl Machine {
    pub fn new(device: &'static str) -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-mirror-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"fixture","name":"Fixture","saves_from":"launcher","saves":{},
                "include":["**/*.sav"],"exclude":[]}"#,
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
            device,
            clock: Cell::new(START),
        }
    }

    /// The next time, 10 minutes after the last: every operation gets its own entry stamp.
    pub fn tick(&self) -> u64 {
        let now = self.clock.get() + 600;
        self.clock.set(now);
        now
    }

    pub fn session<'a>(&self, remote: &'a dyn Remote) -> save_relay::sync::Session<'a> {
        save_relay::sync::Session {
            remote,
            layout: layout(),
            device: self.device.into(),
            now: self.tick(),
        }
    }

    /// Replace this machine's one save file, its modification time fixed in the past.
    pub fn write(&self, content: &str) {
        fs::create_dir_all(&self.game.saves_dir).unwrap();
        let path = self.game.saves_dir.join("a.sav");
        fs::write(&path, content).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(START - 500))
            .unwrap();
    }

    pub fn saves(&self) -> String {
        fs::read_to_string(self.game.saves_dir.join("a.sav")).unwrap()
    }

    /// A plain engine push to one cloud (no mirror).
    pub fn push_to(&self, remote: &dyn Remote) -> save_relay::api::Action {
        let session = self.session(remote);
        save_relay::sync::push(&session, &self.game, &self.store, None)
            .unwrap()
            .sync
            .action
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A cloud's `state.json` for the fixture game, or `None` when it has none.
pub fn state_of(remote: &dyn Remote) -> Option<ServerState> {
    let (bytes, _) = remote.get(&layout().state_path(GAME)).ok()?;
    Some(ServerState::from_json(std::str::from_utf8(&bytes).unwrap()).unwrap())
}

/// The history entry names a cloud holds for the fixture game, sorted.
pub fn history_of(remote: &dyn Remote) -> Vec<String> {
    remote
        .list(&layout().history_dir(GAME))
        .map(|v| v.into_iter().map(|e| e.name).collect())
        .unwrap_or_default()
}
