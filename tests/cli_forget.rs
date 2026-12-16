use save_relay::cli;
use save_relay::creds::MemoryStore;
use save_relay::local::{Config, LocalStore, FORMAT};
use save_relay::lock;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use serde_json::{json, Value};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Env {
    root: PathBuf,
    vars: PathVars,
    store: LocalStore,
    creds: MemoryStore,
}

impl Env {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-forget-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for sub in ["home", "data", "config", "saves"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs::from_vars(&vars));
        Self {
            root,
            vars,
            store,
            creds: MemoryStore::new(),
        }
    }

    fn cli_raw(&self, args: &[&str]) -> (i32, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut stdin = Cursor::new(Vec::<u8>::new());
        let mut stdout = Vec::new();
        let remote = MemoryRemote::new();
        let code = cli::run_with(
            &args,
            &mut stdin,
            &mut stdout,
            &remote,
            &self.creds,
            &self.store,
            &self.vars,
            1_793_476_260,
        );
        (code, String::from_utf8(stdout).unwrap())
    }

    fn cli(&self, args: &[&str]) -> (i32, Value) {
        let (code, text) = self.cli_raw(args);
        let value = serde_json::from_str(text.trim())
            .unwrap_or_else(|e| panic!("invalid JSON ({e}): {text:?}"));
        (code, value)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

const KINDS: [&str; 10] = [
    "last",
    "game",
    "session",
    "pending",
    "waiting",
    "push-waiting",
    "mark-waiting",
    "drive-claim-evidence",
    "manifest",
    "safety",
];

fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn seed_game(data: &Path, game: &str) {
    write(
        &data.join("last").join(format!("{game}.json")),
        format!("last-{game}").as_bytes(),
    );
    write(
        &data.join("games").join(format!("{game}.json")),
        format!("game-{game}").as_bytes(),
    );
    write(
        &data.join("session").join(format!("{game}.json")),
        format!("session-{game}").as_bytes(),
    );
    write(
        &data.join("pending").join(format!("{game}.json")),
        format!("pending-{game}").as_bytes(),
    );
    write(
        &data.join("waiting").join(game),
        format!("waiting-{game}").as_bytes(),
    );
    write(
        &data.join("push-waiting").join(format!("{game}.json")),
        format!("push-waiting-{game}").as_bytes(),
    );
    write(
        &data.join("mark-waiting").join(format!("{game}.json")),
        format!("mark-waiting-{game}").as_bytes(),
    );
    write(
        &data
            .join("drive-claim-evidence")
            .join(format!("{game}.json")),
        format!("drive-claim-{game}").as_bytes(),
    );
    write(
        &data.join("ffi").join(format!("{game}.manifest.json")),
        format!("manifest-{game}").as_bytes(),
    );
    write(
        &data
            .join("safety")
            .join(game)
            .join("20260101T000000Z-1")
            .join("nested")
            .join("save.bin"),
        format!("safety-{game}").as_bytes(),
    );
}

fn seed_bystanders(env: &Env, game: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let dirs = env.store.dirs().clone();
    let config = Config {
        format: FORMAT,
        server: "https://cloud.example.org".into(),
        user: "me".into(),
        root: "save-relay".into(),
        device: "device".into(),
    };
    env.store.save_config(&config).unwrap();
    let config_bytes = fs::read(dirs.config.join("config.json")).unwrap();

    let saves = env.root.join("saves").join(game);
    let bystanders = vec![
        (dirs.config.join("config.json"), config_bytes),
        (
            dirs.config.join("credentials.dat"),
            b"secret-bytes".to_vec(),
        ),
        (dirs.data.join("game-files.json"), b"game-files".to_vec()),
        (
            dirs.data.join("ludusavi").join("cache.json"),
            b"ludusavi-cache".to_vec(),
        ),
        (
            dirs.data.join("steam").join("cloud.json"),
            b"steam-cloud".to_vec(),
        ),
        (saves.join("slot1.sav"), b"player-save".to_vec()),
    ];
    for (path, bytes) in &bystanders {
        if path != &dirs.config.join("config.json") {
            write(path, bytes);
        }
    }
    seed_game(&dirs.data, "other-game");
    seed_game(&dirs.data, "demo-game");
    bystanders
}

fn assert_bystanders_whole(bystanders: &[(PathBuf, Vec<u8>)]) {
    for (path, bytes) in bystanders {
        assert_eq!(
            &fs::read(path).unwrap(),
            bytes,
            "changed {}",
            path.display()
        );
    }
}

#[test]
fn forget_json_removes_only_that_game_and_is_idempotent() {
    let env = Env::new("json");
    let game = "demo-game-slot-2";
    seed_game(&env.store.dirs().data, game);
    let bystanders = seed_bystanders(&env, game);

    let (code, envelope) = env.cli(&["forget", game, "--json"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(
        envelope,
        json!({
            "ok": true,
            "command": "forget",
            "data": {"game": game, "removed": KINDS}
        })
    );
    assert_bystanders_whole(&bystanders);
    assert!(!env.store.dirs().data.join("safety").join(game).exists());
    for other in ["other-game", "demo-game"] {
        assert!(env.store.dirs().data.join("safety").join(other).is_dir());
        assert!(env
            .store
            .dirs()
            .data
            .join("last")
            .join(format!("{other}.json"))
            .is_file());
    }
    assert!(!lock::path(&env.store.dirs().data, game).exists());

    let (code, envelope) = env.cli(&["forget", game, "--json"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(
        envelope,
        json!({
            "ok": true,
            "command": "forget",
            "data": {"game": game, "removed": []}
        })
    );
    assert_bystanders_whole(&bystanders);
}

#[test]
fn forget_human_text_names_the_game_and_removed_kinds() {
    let env = Env::new("text");
    let game = "demo-game-slot-2";
    write(
        &env.store
            .dirs()
            .data
            .join("ffi")
            .join(format!("{game}.manifest.json")),
        b"manifest",
    );
    write(
        &env.store
            .dirs()
            .data
            .join("last")
            .join(format!("{game}.json")),
        b"last",
    );

    let (code, text) = env.cli_raw(&["forget", game]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains(game), "{text}");
    assert!(text.contains("last"), "{text}");
    assert!(text.contains("manifest"), "{text}");

    let (code, text) = env.cli_raw(&["forget", game]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains(game), "{text}");
}

#[test]
fn held_game_lock_answers_busy_and_changes_nothing() {
    let env = Env::new("busy");
    let game = "demo-game-slot-2";
    seed_game(&env.store.dirs().data, game);
    let held = lock::acquire(&env.store.dirs().data, game).unwrap();

    let (code, envelope) = env.cli(&["forget", game, "--json"]);
    assert_eq!(code, 1, "{envelope}");
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["command"], "forget", "{envelope}");
    assert_eq!(envelope["error"]["code"], "busy", "{envelope}");
    assert_eq!(
        fs::read(
            env.store
                .dirs()
                .data
                .join("last")
                .join(format!("{game}.json"))
        )
        .unwrap(),
        format!("last-{game}").as_bytes()
    );
    assert!(env.store.dirs().data.join("safety").join(game).is_dir());
    assert!(lock::path(&env.store.dirs().data, game).is_file());

    drop(held);
    let (code, envelope) = env.cli(&["forget", game, "--json"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["removed"], json!(KINDS));
}

#[test]
fn invalid_game_id_is_usage_and_touches_nothing() {
    let env = Env::new("invalid");
    let (code, envelope) = env.cli(&["forget", "../evil", "--json"]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["command"], "forget", "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage", "{envelope}");
}
