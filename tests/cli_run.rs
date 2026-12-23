//! `cli::run_with` end to end against `MemoryRemote` and `MemoryStore`: every command's
//! `--json` envelope (field names exactly as docs/code-map.md § API shape), the exit codes, a
//! parse error printed as an envelope, and the app password never reaching stdout or a file.

use save_relay::api::{Held, Side};
use save_relay::cli::{connection, needs_server, parse, run_with};
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::local::LocalStore;
use save_relay::pending::{Answer, ChoiceKind, PendingChoice};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::{Error, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

const PASSWORD: &str = "xK9p-Q2mR-7vLd-W4tY-hN8z";
const SERVER: &str = "https://cloud.example.org";
const GAME: &str = "demo-game";
const T0: u64 = 1_793_476_260; // 2026-10-31T19:51:00Z
static NEXT: AtomicUsize = AtomicUsize::new(0);

/// One machine: its own folders and credential store, sharing the server with the others.
struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    remote: Arc<MemoryRemote>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Machine {
    fn new(remote: &Arc<MemoryRemote>) -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-run-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("saves")).unwrap();
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs {
            config: root.join("config").join("save-relay"),
            data: root.join("data").join("save-relay"),
        });
        let manifest = r#"{"format":1,"id":"demo-game","name":"Demo Game",
            "saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#;
        fs::write(root.join("demo.json"), manifest).unwrap();
        Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
            remote: remote.clone(),
        }
    }

    /// Run one command line (split on spaces) with `stdin`; returns the exit code and stdout.
    fn run(&self, line: &str, stdin: &str, now: u64) -> (i32, String) {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        self.run_args(&args, stdin, now)
    }

    fn run_args(&self, args: &[String], stdin: &str, now: u64) -> (i32, String) {
        self.run_on(&*self.remote, args, stdin, now)
    }

    fn run_on(&self, remote: &dyn Remote, args: &[String], stdin: &str, now: u64) -> (i32, String) {
        let mut input = stdin.as_bytes();
        let mut output = Vec::new();
        let code = run_with(
            args,
            &mut input,
            &mut output,
            remote,
            &self.creds,
            &self.store,
            &self.vars,
            now,
        );
        (code, String::from_utf8(output).unwrap())
    }

    fn setup(&self, device: &str) {
        let line = format!("setup --server {SERVER} --user player --device {device} --json");
        let (code, out) = self.run(&line, &format!("{PASSWORD}\n"), T0);
        assert_eq!(code, 0, "{out}");
    }

    /// The common flags of a game command.
    fn game_flags(&self) -> String {
        format!(
            "{GAME} --manifest {} --saves-dir {}",
            self.root.join("demo.json").display(),
            self.root.join("saves").display()
        )
    }

    fn write_save(&self, name: &str, text: &str) {
        let path = self.root.join("saves").join(name);
        fs::write(&path, text).unwrap();
        // A fixed modification time, so the local side of a report reads the same every run.
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(T0 + 30))
            .unwrap();
    }

    fn json(&self, line: &str, now: u64) -> (i32, Value) {
        let (code, out) = self.run(&format!("{line} --json"), "", now);
        (code, one_envelope(&out))
    }
}

/// Exactly one line, and it is JSON.
fn one_envelope(out: &str) -> Value {
    assert_eq!(
        out.lines().count(),
        1,
        "expected one envelope line, got: {out}"
    );
    serde_json::from_str(out).unwrap_or_else(|error| panic!("not JSON ({error}): {out}"))
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn set(names: &[&'static str]) -> BTreeSet<&'static str> {
    names.iter().copied().collect()
}

fn files_under(dir: &Path, found: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path, found);
            } else {
                found.push(path);
            }
        }
    }
}

/// Every file under `dir` with its bytes, so a test can show that nothing changed.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = Vec::new();
    files_under(dir, &mut found);
    found
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

/// A machine set up as `device`, with one save file and one revision pushed.
fn pushed_machine(remote: &Arc<MemoryRemote>, device: &str) -> Machine {
    let machine = Machine::new(remote);
    machine.setup(device);
    machine.write_save("slot1.sav", "chapter one");
    let (code, out) = machine.run(&format!("push {} --json", machine.game_flags()), "", T0);
    assert_eq!(code, 0, "{out}");
    machine
}

#[test]
fn setup_envelope_has_the_exact_fields_and_never_the_password() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    let (code, out) = machine.run(
        &format!("setup --server {SERVER} --user player --device Strix-Tablet --json"),
        &format!("{PASSWORD}\r\n"),
        T0,
    );
    assert_eq!(code, 0, "{out}");
    let envelope = one_envelope(&out);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "setup");
    let data = &envelope["data"];
    assert_eq!(
        keys(data),
        set(&[
            "service",
            "server",
            "user",
            "device",
            "root",
            "credential_store"
        ])
    );
    assert_eq!(data["service"], "nextcloud");
    assert_eq!(data["server"], SERVER);
    assert_eq!(data["user"], "player");
    assert_eq!(data["device"], "strix-tablet");
    assert_eq!(data["root"], "save-relay");
    assert_eq!(data["credential_store"], "memory");

    // The password is in the credential store and nowhere else.
    let stored = machine
        .creds
        .get("player@cloud.example.org")
        .unwrap()
        .unwrap();
    assert_eq!(stored.expose(), PASSWORD);
    assert!(!out.contains(PASSWORD));
    let mut files = Vec::new();
    files_under(&machine.root, &mut files);
    assert!(files.iter().any(|f| f.ends_with("config.json")));
    for file in &files {
        let bytes = fs::read(file).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(PASSWORD),
            "password found in {}",
            file.display()
        );
    }
    for path in remote.file_paths() {
        let bytes = remote.read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(PASSWORD));
    }
    // The server folder exists.
    assert!(remote
        .list("")
        .unwrap()
        .iter()
        .any(|e| e.name == "save-relay"));
}

#[test]
fn password_stays_out_of_every_later_command() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = pushed_machine(&remote, "tablet");
    for line in ["status", "pull", "push"] {
        for json in ["", " --json"] {
            let (_, out) = machine.run(
                &format!("{line} {}{json}", machine.game_flags()),
                "",
                T0 + 5,
            );
            assert!(!out.contains(PASSWORD), "{line}: {out}");
        }
    }
    let (_, out) = machine.run(&format!("history {GAME}"), "", T0 + 5);
    assert!(!out.contains(PASSWORD));
    let mut files = Vec::new();
    files_under(&machine.root, &mut files);
    for file in &files {
        let bytes = fs::read(file).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(PASSWORD));
    }
}

#[test]
fn setup_text_mode_says_what_was_set_up() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    let (code, out) = machine.run(
        &format!("setup --server {SERVER} --user player --device tablet --root games/saves"),
        &format!("{PASSWORD}\n"),
        T0,
    );
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "Set up: this machine (tablet) syncs through https://cloud.example.org as player, in the folder 'games/saves'.\n\
         The app password is stored in the memory credential store.\n"
    );
}

#[test]
fn setup_refuses_an_empty_password_and_a_wrong_one_stores_nothing() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    let line = format!("setup --server {SERVER} --user player --device tablet --json");

    let (code, out) = machine.run(&line, "\n", T0);
    assert_eq!(code, 2);
    assert_eq!(one_envelope(&out)["error"]["code"], "usage");

    struct Refuses;
    impl Remote for Refuses {
        fn list(&self, _: &str) -> Result<Vec<RemoteEntry>> {
            Err(Error::AuthFailed)
        }
        fn get(&self, _: &str) -> Result<(Vec<u8>, String)> {
            Err(Error::AuthFailed)
        }
        fn put(&self, _: &str, _: &[u8], _: &Precondition) -> Result<String> {
            Err(Error::AuthFailed)
        }
        fn mkcol(&self, _: &str) -> Result<()> {
            Err(Error::AuthFailed)
        }
        fn copy(&self, _: &str, _: &str) -> Result<()> {
            Err(Error::AuthFailed)
        }
        fn move_to(&self, _: &str, _: &str) -> Result<()> {
            Err(Error::AuthFailed)
        }
        fn delete(&self, _: &str) -> Result<()> {
            Err(Error::AuthFailed)
        }
    }
    let args: Vec<String> = line.split_whitespace().map(String::from).collect();
    let (code, out) = machine.run_on(&Refuses, &args, &format!("{PASSWORD}\n"), T0);
    assert_eq!(code, 4);
    let envelope = one_envelope(&out);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "setup");
    assert_eq!(envelope["error"]["code"], "auth_failed");
    assert!(!out.contains(PASSWORD));
    assert!(machine
        .creds
        .get("player@cloud.example.org")
        .unwrap()
        .is_none());
    assert!(machine.store.load_config().unwrap().is_none());
}

#[test]
fn a_machine_that_is_not_set_up_exits_4() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    let (code, envelope) = machine.json(&format!("pull {}", machine.game_flags()), T0);
    assert_eq!(code, 4);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "pull");
    assert_eq!(envelope["error"]["code"], "not_set_up");
    assert_eq!(keys(&envelope["error"]), set(&["code", "message"]),);
    assert_eq!(keys(&envelope), set(&["ok", "command", "error"]));

    // Config present, password missing: also not set up.
    machine.setup("tablet");
    machine.creds.delete("player@cloud.example.org").unwrap();
    assert_eq!(
        connection(&machine.store, &machine.creds).unwrap_err(),
        Error::NotSetUp
    );
    machine
        .creds
        .set("player@cloud.example.org", &Secret::new(PASSWORD))
        .unwrap();
    assert!(connection(&machine.store, &machine.creds).is_ok());
}

#[test]
fn push_pull_status_history_restore_envelopes() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.setup("tablet");
    machine.write_save("slot1.sav", "chapter one");
    let flags = machine.game_flags();

    let sync_keys = set(&[
        "game",
        "action",
        "revision",
        "server",
        "local",
        "backup",
        "counts",
        "message",
        "held",
        "server_card",
        "local_card",
        "safety_copy",
    ]);
    let side_keys = set(&["device", "time", "revision"]);
    let count_keys = set(&["uploaded", "downloaded", "deleted"]);

    // push
    let (code, envelope) = machine.json(&format!("push {flags}"), T0);
    assert_eq!(code, 0);
    assert_eq!(keys(&envelope), set(&["ok", "command", "data"]));
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "push");
    let data = &envelope["data"];
    assert_eq!(keys(data), sync_keys);
    assert_eq!(data["game"], GAME);
    assert_eq!(data["action"], "pushed");
    assert_eq!(data["revision"], 1);
    assert_eq!(keys(&data["server"]), side_keys);
    assert_eq!(data["server"]["device"], "tablet");
    assert_eq!(keys(&data["counts"]), count_keys);
    assert_eq!(data["counts"]["uploaded"], 1);
    assert!(data["message"].as_str().unwrap().len() > 3);

    // pull: nothing to do
    let (code, envelope) = machine.json(&format!("pull {flags}"), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["command"], "pull");
    assert_eq!(keys(&envelope["data"]), sync_keys);
    assert_eq!(envelope["data"]["action"], "noop");

    let (code, envelope) = machine.json(&format!("status {flags}"), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["command"], "status");
    let data = &envelope["data"];
    assert_eq!(
        keys(data),
        set(&[
            "game",
            "service",
            "reachable",
            "would",
            "server",
            "local",
            "last_synced_revision",
            "local_changed",
            "message",
            "held",
            "pending",
            "push_waiting",
            "mark_waiting",
            "mirror",
        ])
    );
    assert_eq!(data["service"], "nextcloud");
    assert_eq!(data["reachable"], true);
    assert_eq!(data["would"], "noop");
    assert_eq!(data["last_synced_revision"], 1);
    assert_eq!(data["local_changed"], false);
    assert_eq!(data["mark_waiting"], false);

    machine.store.save_pending(&waiting_conflict()).unwrap();
    let (code, envelope) = machine.json(&format!("status {flags}"), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["data"]["pending"]["game"], GAME);
    assert_eq!(envelope["data"]["pending"]["kind"], "conflict");

    // history
    let (code, envelope) = machine.json(&format!("history {GAME}"), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["command"], "history");
    let data = &envelope["data"];
    assert_eq!(keys(data), set(&["game", "current", "entries"]));
    assert_eq!(data["current"], "20261031T195100Z-tablet");
    let entries = data["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        keys(&entries[0]),
        set(&["entry", "device", "time", "current", "card"])
    );
    assert_eq!(entries[0]["entry"], "20261031T195100Z-tablet");
    assert_eq!(entries[0]["current"], true);

    // restore (after a local change, which is kept as a backup first)
    machine.write_save("slot1.sav", "chapter two, not pushed");
    let (code, envelope) = machine.json(
        &format!("restore {flags} 20261031T195100Z-tablet"),
        T0 + 120,
    );
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "restore");
    let data = &envelope["data"];
    assert_eq!(
        keys(data),
        set(&[
            "game",
            "entry",
            "revision",
            "new_entry",
            "backup",
            "counts",
            "message",
            "safety_copy"
        ])
    );
    assert_eq!(data["entry"], "20261031T195100Z-tablet");
    assert_eq!(data["revision"], 2);
    assert!(data["backup"].is_string());
    assert!(
        data["safety_copy"].is_string(),
        "a restore names the copy of the files it replaced"
    );
    assert_eq!(
        fs::read_to_string(machine.root.join("saves/slot1.sav")).unwrap(),
        "chapter one"
    );
}

/// Two machines, a conflict between them. Returns (a, b), A holding unpushed local changes.
fn conflicting_machines(remote: &Arc<MemoryRemote>) -> (Machine, Machine) {
    let a = pushed_machine(remote, "amd-handheld");
    let b = Machine::new(remote);
    b.setup("strix-tablet");
    let (code, out) = b.run(&format!("pull {} --json", b.game_flags()), "", T0 + 60);
    assert_eq!(code, 0, "{out}");
    b.write_save("slot1.sav", "chapter two on the tablet");
    let (code, out) = b.run(&format!("push {} --json", b.game_flags()), "", T0 + 120);
    assert_eq!(code, 0, "{out}");
    a.write_save("slot1.sav", "chapter two on the handheld");
    (a, b)
}

#[test]
fn a_conflict_exits_3_and_resolves_both_ways() {
    let remote = Arc::new(MemoryRemote::new());
    let (a, _b) = conflicting_machines(&remote);

    let (code, envelope) = a.json(&format!("pull {}", a.game_flags()), T0 + 180);
    assert_eq!(code, 3);
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["data"]["action"], "conflict");
    assert_eq!(envelope["data"]["server"]["device"], "strix-tablet");
    assert_eq!(envelope["data"]["local"]["device"], "amd-handheld");
    assert_eq!(
        fs::read_to_string(a.root.join("saves/slot1.sav")).unwrap(),
        "chapter two on the handheld",
        "a conflict touches nothing"
    );

    let (code, envelope) = a.json(
        &format!("pull {} --resolve keep-server", a.game_flags()),
        T0 + 240,
    );
    assert_eq!(code, 0);
    assert_eq!(envelope["data"]["action"], "pulled");
    assert!(envelope["data"]["backup"].is_string());
    assert_eq!(
        fs::read_to_string(a.root.join("saves/slot1.sav")).unwrap(),
        "chapter two on the tablet"
    );
}

#[test]
fn a_push_conflict_resolves_with_keep_local() {
    let remote = Arc::new(MemoryRemote::new());
    let (a, _b) = conflicting_machines(&remote);
    let (code, envelope) = a.json(&format!("push {}", a.game_flags()), T0 + 180);
    assert_eq!(code, 3);
    assert_eq!(envelope["data"]["action"], "conflict");
    let (code, envelope) = a.json(
        &format!("push {} --resolve keep-local", a.game_flags()),
        T0 + 240,
    );
    assert_eq!(code, 0);
    assert_eq!(envelope["data"]["action"], "pushed");
}

#[test]
fn a_game_open_elsewhere_exits_6() {
    let remote = Arc::new(MemoryRemote::new());
    let a = pushed_machine(&remote, "amd-handheld");
    let b = Machine::new(&remote);
    b.setup("strix-tablet");
    let (code, out) = b.run(&format!("pull {} --json", b.game_flags()), "", T0 + 60);
    assert_eq!(code, 0, "{out}");
    // B has the game open now; A asks.
    let (code, envelope) = a.json(&format!("pull {}", a.game_flags()), T0 + 120);
    assert_eq!(code, 6);
    assert_eq!(envelope["data"]["action"], "held");
    assert_eq!(envelope["data"]["held"]["device"], "strix-tablet");
}

#[test]
fn an_unreachable_server_exits_5_for_history_and_0_for_pull() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = pushed_machine(&remote, "tablet");
    remote.set_reachable(false);

    let (code, envelope) = machine.json(&format!("history {GAME}"), T0 + 60);
    assert_eq!(code, 5);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "history");
    assert_eq!(envelope["error"]["code"], "server_unreachable");

    // Playing offline is not a failure: the game must still start.
    let (code, envelope) = machine.json(&format!("pull {}", machine.game_flags()), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["data"]["action"], "offline");

    let (code, envelope) = machine.json(&format!("status {}", machine.game_flags()), T0 + 60);
    assert_eq!(code, 0);
    assert_eq!(envelope["data"]["reachable"], false);
}

#[test]
fn a_game_is_remembered_after_one_run_with_its_manifest() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.setup("tablet");
    let platform = save_relay::platform::Platform::current().key();
    let manifest = format!(
        r#"{{"format":1,"id":"tmpl-game","name":"Template Game",
            "saves":{{"{platform}":"{{home}}/tmpl-saves"}},"include":["**/*.sav"]}}"#
    );
    let path = machine.root.join("tmpl.json");
    fs::write(&path, manifest).unwrap();
    let saves = machine.root.join("home").join("tmpl-saves");
    fs::create_dir_all(&saves).unwrap();
    fs::write(saves.join("a.sav"), "one").unwrap();

    let (code, envelope) =
        machine.json(&format!("push tmpl-game --manifest {}", path.display()), T0);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["action"], "pushed");

    // No flags now: the manifest and its folder are remembered.
    let (code, envelope) = machine.json("status tmpl-game", T0 + 60);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["would"], "noop");
    let (code, envelope) = machine.json("pull tmpl-game", T0 + 60);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["action"], "noop");
}

#[test]
fn usage_errors_exit_2() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.setup("tablet");

    // A game this machine has never seen, without --manifest.
    let (code, envelope) = machine.json("pull never-seen", T0);
    assert_eq!(code, 2);
    assert_eq!(envelope["error"]["code"], "game_unknown");

    // --manifest for another game.
    let manifest = machine.root.join("demo.json");
    let (code, envelope) = machine.json(
        &format!("pull other-game --manifest {}", manifest.display()),
        T0,
    );
    assert_eq!(code, 2);
    assert_eq!(envelope["error"]["code"], "usage");

    // A launcher game without --saves-dir (#48): refused before any server call or file write.
    let (code, envelope) = machine.json(
        &format!("pull {GAME} --manifest {}", manifest.display()),
        T0,
    );
    assert_eq!(code, 2);
    assert_eq!(envelope["command"], "pull");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(envelope["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--saves-dir"));
    assert!(remote.file_paths().is_empty(), "no server call was made");
    assert!(
        machine.store.load_game(GAME).unwrap().is_none(),
        "nothing was remembered"
    );
    // The same refusal in text mode.
    let (code, out) = machine.run(
        &format!("push {GAME} --manifest {}", manifest.display()),
        "",
        T0,
    );
    assert_eq!(code, 2);
    assert!(out.contains("--saves-dir"), "{out}");
}

#[test]
fn a_parse_error_under_json_is_an_envelope() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);

    let (code, out) = machine.run("pull --json", "", T0);
    assert_eq!(code, 2);
    let envelope = one_envelope(&out);
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "pull");
    assert_eq!(envelope["error"]["code"], "usage");
    assert_eq!(envelope["error"]["message"], "missing <game>");

    let (code, out) = machine.run("--json frobnicate", "", T0);
    assert_eq!(code, 2);
    let envelope = one_envelope(&out);
    assert_eq!(envelope["command"], "unknown");
    assert_eq!(envelope["error"]["code"], "usage");

    // --password is refused, and never echoed.
    let line = format!("setup --server {SERVER} --user player --password {PASSWORD} --json");
    let (code, out) = machine.run(&line, "", T0);
    assert_eq!(code, 2);
    assert_eq!(one_envelope(&out)["command"], "setup");
    assert!(!out.contains(PASSWORD));

    // Without --json the same error is plain text.
    let (code, out) = machine.run("pull", "", T0);
    assert_eq!(code, 2);
    assert_eq!(
        out,
        "save-relay: missing <game>\nRun `save-relay help` for the commands.\n"
    );
}

#[test]
fn help_and_version_and_commands() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);

    let (code, out) = machine.run("help", "", T0);
    assert_eq!(code, 0);
    assert!(out.starts_with("save-relay <command>"));
    let (code, out) = machine.run("version --json", "", T0);
    assert_eq!(code, 0);
    let envelope = one_envelope(&out);
    assert_eq!(envelope["command"], "version");
    assert_eq!(envelope["data"]["version"], env!("CARGO_PKG_VERSION"));
    let (code, out) = machine.run("", "", T0);
    assert_eq!(code, 0);
    assert!(out.starts_with("save-relay <command>"));
}

/// A conflict `wrap` wrote for `GAME`, waiting for an answer.
fn waiting_conflict() -> PendingChoice {
    PendingChoice {
        format: 1,
        game: GAME.into(),
        kind: ChoiceKind::Conflict,
        server: Some(Side {
            device: "device-b".into(),
            time: "2026-10-31T19:53:00Z".into(),
            revision: Some(2),
        }),
        local: Some(Side {
            device: "device-a".into(),
            time: "2026-10-31T19:51:00Z".into(),
            revision: None,
        }),
        server_card: None,
        local_card: None,
        held: None,
        time: "2026-10-31T19:54:00Z".into(),
        answer: None,
    }
}

/// A held game `wrap` wrote for `GAME`, waiting for an answer.
fn waiting_held() -> PendingChoice {
    PendingChoice {
        format: 1,
        game: GAME.into(),
        kind: ChoiceKind::Held,
        server: None,
        local: None,
        server_card: None,
        local_card: None,
        held: Some(Held {
            device: "device-b".into(),
            since: "2026-10-31T19:52:00Z".into(),
        }),
        time: "2026-10-31T19:54:00Z".into(),
        answer: None,
    }
}

#[test]
fn pull_anyway_in_text_mode_plays_past_the_other_machines_mark() {
    let remote = Arc::new(MemoryRemote::new());
    let amd = pushed_machine(&remote, "device-a");
    // amd has the game open: its pull writes the open-elsewhere mark.
    let (code, out) = amd.run(&format!("pull {}", amd.game_flags()), "", T0 + 60);
    assert_eq!(code, 0, "{out}");
    let tablet = Machine::new(&remote);
    tablet.setup("device-b");

    let (code, out) = tablet.run(&format!("pull {}", tablet.game_flags()), "", T0 + 120);
    assert_eq!(code, 6, "{out}");
    assert!(
        !tablet.root.join("saves/slot1.sav").exists(),
        "a held game touches nothing"
    );

    let (code, out) = tablet.run(
        &format!("pull {} --anyway", tablet.game_flags()),
        "",
        T0 + 180,
    );
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out,
        "Pulled revision 1 from device-a (2026-10-31T19:51:00Z).\n"
    );
    assert_eq!(
        fs::read_to_string(tablet.root.join("saves/slot1.sav")).unwrap(),
        "chapter one"
    );
}

#[test]
fn pull_anyway_with_json_returns_the_pull_envelope() {
    let remote = Arc::new(MemoryRemote::new());
    let amd = pushed_machine(&remote, "device-a");
    let (code, out) = amd.run(&format!("pull {}", amd.game_flags()), "", T0 + 60);
    assert_eq!(code, 0, "{out}");
    let tablet = Machine::new(&remote);
    tablet.setup("device-b");

    let (code, envelope) = tablet.json(&format!("pull {}", tablet.game_flags()), T0 + 120);
    assert_eq!(code, 6, "{envelope}");
    assert_eq!(envelope["data"]["action"], "held");

    let (code, envelope) = tablet.json(&format!("pull {} --anyway", tablet.game_flags()), T0 + 180);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(keys(&envelope), set(&["ok", "command", "data"]));
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "pull");
    let data = &envelope["data"];
    assert_eq!(
        keys(data),
        set(&[
            "game",
            "action",
            "revision",
            "server",
            "local",
            "backup",
            "counts",
            "message",
            "held",
            "server_card",
            "local_card",
            "safety_copy",
        ])
    );
    assert_eq!(data["game"], GAME);
    assert_eq!(data["action"], "pulled");
    assert_eq!(data["revision"], 1);
    assert!(data["held"].is_null());
    assert_eq!(
        fs::read_to_string(tablet.root.join("saves/slot1.sav")).unwrap(),
        "chapter one"
    );
}

#[test]
fn answer_with_nothing_waiting_is_no_pending_choice_exit_2() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);

    let (code, envelope) = machine.json(&format!("answer {GAME} keep-server"), T0);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "answer");
    assert_eq!(envelope["error"]["code"], "no_pending_choice");
}

#[test]
fn answer_records_a_conflict_choice_in_text_mode() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_conflict()).unwrap();

    let (code, out) = machine.run(&format!("answer {GAME} keep-local"), "", T0 + 180);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out,
        "Recorded keep-local for demo-game: this machine's saves win the conflict.\n"
    );
    let stored = machine.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(stored.kind, ChoiceKind::Conflict);
    assert_eq!(stored.answer, Some(Answer::KeepLocal));
}

#[test]
fn a_late_answer_resolves_the_conflict_and_clears_the_pending_choice() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    let second = Machine::new(&remote);
    second.setup("device-b");
    second.run(&format!("pull {}", second.game_flags()), "", T0 + 30);
    second.write_save("slot1.sav", "server changed");
    let (code, envelope) = second.json(&format!("push {}", second.game_flags()), T0 + 60);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["action"], "pushed");

    first.write_save("slot1.sav", "keep local");
    first.store.save_pending(&waiting_conflict()).unwrap();
    let (code, envelope) = first.json(&format!("answer {GAME} keep-local"), T0 + 90);

    assert_eq!(code, 0, "{envelope}");
    assert!(envelope["data"]["message"]
        .as_str()
        .unwrap()
        .contains("Pushed revision 3"));
    assert!(first.store.load_pending(GAME).unwrap().is_none());
    let (code, status) = first.json(&format!("status {}", first.game_flags()), T0 + 100);
    assert_eq!(code, 0, "{status}");
    assert!(status["data"]["pending"].is_null());
}

#[test]
fn a_late_play_anyway_answer_pulls_past_the_open_elsewhere_mark() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    let second = Machine::new(&remote);
    second.setup("device-b");
    let (code, envelope) = second.json(&format!("pull {}", second.game_flags()), T0 + 30);
    assert_eq!(code, 0, "{envelope}");

    first.store.save_pending(&waiting_held()).unwrap();
    let (code, envelope) = first.json(&format!("answer {GAME} play-anyway"), T0 + 60);

    assert_eq!(code, 0, "{envelope}");
    assert!(envelope["data"]["message"]
        .as_str()
        .unwrap()
        .contains("Applied play-anyway"));
    assert!(first.store.load_pending(GAME).unwrap().is_none());
}

#[test]
fn answer_records_a_held_choice_with_json() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_held()).unwrap();

    let (code, envelope) = machine.json(&format!("answer {GAME} play-anyway"), T0 + 180);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(keys(&envelope), set(&["ok", "command", "data"]));
    assert_eq!(envelope["command"], "answer");
    let data = &envelope["data"];
    assert_eq!(keys(data), set(&["game", "kind", "answer", "message"]));
    assert_eq!(data["game"], GAME);
    assert_eq!(data["kind"], "held");
    assert_eq!(data["answer"], "play_anyway");
    assert_eq!(
        data["message"],
        "Recorded play-anyway for demo-game: the game starts past the open-elsewhere mark."
    );
    let stored = machine.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(stored.answer, Some(Answer::PlayAnyway));
}

#[test]
fn answer_that_does_not_fit_the_choice_is_usage_and_changes_nothing() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_conflict()).unwrap();

    let (code, envelope) = machine.json(&format!("answer {GAME} wait"), T0 + 180);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "answer");
    assert_eq!(envelope["error"]["code"], "usage");
    assert_eq!(
        envelope["error"]["message"],
        "wait does not answer a conflict choice"
    );
    let stored = machine.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(stored.answer, None);
}

#[test]
fn answer_with_nothing_waiting_in_text_mode_says_so_and_exits_2() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);

    let (code, out) = machine.run(&format!("answer {GAME} keep-server"), "", T0);
    assert_eq!(code, 2, "{out}");
    assert_eq!(
        out,
        "save-relay: no choice is waiting for game 'demo-game'\n"
    );
}

#[test]
fn answer_records_a_conflict_choice_with_json() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_conflict()).unwrap();

    let (code, envelope) = machine.json(&format!("answer {GAME} keep-server"), T0 + 180);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(keys(&envelope), set(&["ok", "command", "data"]));
    assert_eq!(envelope["command"], "answer");
    let data = &envelope["data"];
    assert_eq!(keys(data), set(&["game", "kind", "answer", "message"]));
    assert_eq!(data["kind"], "conflict");
    assert_eq!(data["answer"], "keep_server");
    assert_eq!(
        data["message"],
        "Recorded keep-server for demo-game: the server's saves win the conflict."
    );
    let stored = machine.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(stored.answer, Some(Answer::KeepServer));
}

#[test]
fn answer_records_a_held_choice_in_text_mode() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_held()).unwrap();

    let (code, out) = machine.run(&format!("answer {GAME} play-anyway"), "", T0 + 180);
    assert_eq!(code, 0, "{out}");
    assert_eq!(
        out,
        "Recorded play-anyway for demo-game: the game starts past the open-elsewhere mark.\n"
    );
    let stored = machine.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(stored.answer, Some(Answer::PlayAnyway));
}

/// The file `wrap` and `answer` keep the pending choice for `game` in.
fn pending_file(machine: &Machine, game: &str) -> PathBuf {
    machine
        .root
        .join("data")
        .join("save-relay")
        .join("pending")
        .join(format!("{game}.json"))
}

#[test]
fn answer_with_a_game_id_that_is_not_the_manifest_id_is_usage_and_changes_nothing() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_conflict()).unwrap();
    let stored = fs::read(pending_file(&machine, GAME)).unwrap();

    // The file is demo-game's; on a case-insensitive file system the upper-case name finds it.
    let (code, envelope) = machine.json("answer DEMO-GAME keep-server", T0 + 180);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "answer");
    assert_eq!(envelope["error"]["code"], "usage");
    assert_eq!(fs::read(pending_file(&machine, GAME)).unwrap(), stored);
}

#[test]
fn answer_with_a_traversing_game_id_is_usage_and_reads_and_writes_nothing() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    // A valid choice for another game, planted where `../../x` resolves from pending/: the
    // store's data folder, next to save-relay.
    let mut planted = waiting_conflict();
    planted.game = "other-game".into();
    fs::create_dir_all(machine.root.join("data")).unwrap();
    let outside = machine.root.join("data").join("x.json");
    fs::write(&outside, planted.to_json()).unwrap();
    let before = fs::read(&outside).unwrap();

    let (code, envelope) = machine.json("answer ../../x keep-server", T0 + 180);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "answer");
    assert_eq!(envelope["error"]["code"], "usage");
    assert_eq!(fs::read(&outside).unwrap(), before);
    assert!(!pending_file(&machine, "other-game").exists());
}

#[test]
fn answer_refuses_every_game_id_outside_the_manifest_rule() {
    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    machine.store.save_pending(&waiting_conflict()).unwrap();
    let stored = fs::read(pending_file(&machine, GAME)).unwrap();

    // Reserved device names, a leading hyphen, underscore, dot, and 65 characters.
    let too_long = "a".repeat(65);
    for id in [
        "con",
        "nul",
        "com1",
        "-demo-game",
        "demo_game",
        "demo.game",
        too_long.as_str(),
    ] {
        let (code, envelope) = machine.json(&format!("answer {id} keep-server"), T0 + 180);
        assert_eq!(code, 2, "{id}: {envelope}");
        assert_eq!(envelope["error"]["code"], "usage", "{id}");
    }
    assert_eq!(fs::read(pending_file(&machine, GAME)).unwrap(), stored);

    // The longest id the rule allows is a game id: nothing is waiting for it, so no_pending_choice.
    let longest = "a".repeat(64);
    let (code, envelope) = machine.json(&format!("answer {longest} keep-server"), T0 + 180);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["error"]["code"], "no_pending_choice");
}

/// `pending::answer` checks that the stored choice names the game the command named. A file for
/// demo-game that names another game, or a name that leads out of pending/, is refused with
/// state_invalid, and no file under the machine's folder changes.
#[test]
fn answer_refuses_a_stored_choice_that_names_another_game() {
    for stored_game in ["other-game", "../../x"] {
        let remote = Arc::new(MemoryRemote::new());
        let machine = Machine::new(&remote);
        // A real choice for other-game, which must not change.
        let mut other = waiting_conflict();
        other.game = "other-game".into();
        machine.store.save_pending(&other).unwrap();
        // demo-game's file, but it names `stored_game` inside.
        let mut planted = waiting_conflict();
        planted.game = stored_game.into();
        fs::write(pending_file(&machine, GAME), planted.to_json()).unwrap();
        let before = snapshot(&machine.root);

        let (code, envelope) = machine.json(&format!("answer {GAME} keep-local"), T0 + 180);
        assert_eq!(code, 5, "{stored_game}: {envelope}");
        assert_eq!(envelope["command"], "answer", "{stored_game}");
        assert_eq!(envelope["error"]["code"], "state_invalid", "{stored_game}");
        assert_eq!(
            snapshot(&machine.root),
            before,
            "{stored_game}: a file changed"
        );
    }
}

/// `run` connects before a command only if `needs_server` says so: `pull --anyway` must (the
/// real binary gave it NoRemote before), and the local `answer` and `panel` must not.
#[test]
fn only_the_commands_that_talk_to_the_server_connect_first() {
    let server = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        needs_server(&parse(&args).unwrap().command)
    };
    assert!(server("pull demo-game --anyway"));
    assert!(server("pull demo-game"));
    assert!(!server("answer demo-game keep-local"));
    assert!(!server("panel"));
}

/// `pull --anyway` gets a server remote from `connect_before`, the connection `run` makes, and
/// `answer` gets `NoRemote` even on a set-up machine. The machine is set up the way setup stores
/// it, with the server on 127.0.0.1:9 (a closed port). A refused connection there is
/// `server_unreachable`, and `NoRemote` answers `io`, so a `NoRemote` where the server should be
/// fails this test. It needs the `http` feature: the remote is then a real WebDAV connection.
#[cfg(feature = "http")]
#[test]
fn pull_anyway_connects_to_the_saved_server_and_answer_does_not() {
    use save_relay::cli::connect_before;

    let remote = Arc::new(MemoryRemote::new());
    let machine = Machine::new(&remote);
    let (code, out) = machine.run(
        "setup --server http://127.0.0.1:9 --user player --device amd-handheld --json",
        &format!("{PASSWORD}\n"),
        T0,
    );
    assert_eq!(code, 0, "{out}");

    let command = |line: &str| {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        parse(&args).unwrap().command
    };
    let anyway = command("pull demo-game --anyway");
    let server = connect_before(&anyway, &machine.store, &machine.creds)
        .unwrap_or_else(|error| panic!("pull --anyway should connect: {error}"));
    let error = server
        .list("")
        .expect_err("nothing listens on 127.0.0.1:9, so the list fails");
    assert_eq!(
        error.code(),
        "server_unreachable",
        "pull --anyway got NoRemote"
    );

    let answer = command("answer demo-game keep-local");
    let local = connect_before(&answer, &machine.store, &machine.creds)
        .unwrap_or_else(|error| panic!("answer should not connect: {error}"));
    let error = local.list("").expect_err("NoRemote fails every call");
    assert_eq!(error.code(), "io", "answer should get NoRemote");
}

#[test]
fn text_mode_conflict_prompt_and_history_table() {
    let remote = Arc::new(MemoryRemote::new());
    let (a, _b) = conflicting_machines(&remote);

    let (code, out) = a.run(&format!("pull {}", a.game_flags()), "", T0 + 180);
    assert_eq!(code, 3);
    assert_eq!(
        out,
        "Your saves changed on this machine and on the server since they last synced.\n\
         Server: saved on strix-tablet, 2026-10-31 19:53 UTC (revision 2).\n\
         This machine: amd-handheld, 2026-10-31 19:51 UTC.\n\
         Keep which? The other one stays in history and can be restored.\n\
         \x20 save-relay pull demo-game --resolve keep-server    keep the server's\n\
         \x20 save-relay pull demo-game --resolve keep-local     keep this machine's\n"
    );

    let (code, out) = a.run(&format!("history {GAME}"), "", T0 + 180);
    assert_eq!(code, 0);
    let table = [
        "  ENTRY                          DEVICE        TIME",
        "* 20261031T195300Z-strix-tablet  strix-tablet  2026-10-31 19:53 UTC",
        "  20261031T195100Z-amd-handheld  amd-handheld  2026-10-31 19:51 UTC",
        "* is the current entry. Bring one back with: save-relay restore demo-game <entry>",
    ];
    assert_eq!(
        out,
        format!(
            "{}
",
            table.join(
                "
"
            )
        )
    );
}

/// Executable consumer contract for the rc.2 slotted launcher example.
#[test]
fn rc2_slot_contract_keeps_two_slots_and_an_empty_third_separate() {
    let contract: Value =
        serde_json::from_str(include_str!("../examples/slot-contract-v1.0.0-rc.2.json")).unwrap();
    assert_eq!(contract["contract_for"], "v1.0.0-rc.2");
    let remote = Arc::new(MemoryRemote::new());
    let a = Machine::new(&remote);
    let b = Machine::new(&remote);
    a.setup("first");
    b.setup("second");
    let invoke = |m: &Machine, command: &str, slot: u32, now| {
        let dir = m.root.join(format!("slot-{slot}"));
        fs::create_dir_all(&dir).unwrap();
        let args: Vec<String> = contract["commands"][command]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                x.as_str()
                    .unwrap()
                    .replace("{manifest}", &m.root.join("demo.json").to_string_lossy())
                    .replace("{slot_dir}", &dir.to_string_lossy())
                    .replace("{slot}", &slot.to_string())
            })
            .collect();
        let (code, out) = m.run_args(&args, "", now);
        let v = one_envelope(&out);
        assert_eq!(
            v["data"]["game"],
            contract["expected_game"]
                .as_str()
                .unwrap()
                .replace("{slot}", &slot.to_string()),
            "{v}"
        );
        (code, v)
    };
    for slot in 1..=3 {
        fs::create_dir_all(a.root.join(format!("slot-{slot}"))).unwrap();
    }
    fs::write(a.root.join("slot-1/progress.sav"), "one").unwrap();
    fs::write(a.root.join("slot-2/progress.sav"), "two").unwrap();
    for slot in 1..=2 {
        assert_eq!(invoke(&a, "push", slot, T0 + slot as u64).0, 0);
    }
    let slot2_before = invoke(&a, "history", 2, T0 + 25).1["data"].clone();
    let (code, third) = invoke(&a, "pull", 3, T0 + 10);
    assert_eq!(code, 0, "{third}");
    assert!(!a.root.join("slot-3/progress.sav").exists());
    assert!(invoke(&a, "history", 3, T0 + 11).1["data"]["entries"]
        .as_array()
        .unwrap()
        .is_empty());
    for slot in 1..=2 {
        assert_eq!(invoke(&b, "pull", slot, T0 + 20 + slot as u64).0, 0);
        assert_eq!(
            fs::read_to_string(b.root.join(format!("slot-{slot}/progress.sav"))).unwrap(),
            if slot == 1 { "one" } else { "two" }
        );
    }
    fs::write(b.root.join("slot-1/progress.sav"), "remote change").unwrap();
    assert_eq!(invoke(&b, "push", 1, T0 + 30).0, 0);
    fs::write(a.root.join("slot-1/progress.sav"), "local change").unwrap();
    let (code, conflict) = invoke(&a, "pull", 1, T0 + 40);
    assert_eq!(code, 3, "{conflict}");
    assert_eq!(conflict["data"]["action"], "conflict");
    let (code, resolved) = invoke(&a, "resolve_pull", 1, T0 + 50);
    assert_eq!(code, 0, "{resolved}");
    assert_eq!(
        fs::read_to_string(a.root.join("slot-1/progress.sav")).unwrap(),
        "remote change"
    );
    assert_eq!(
        fs::read_to_string(a.root.join("slot-2/progress.sav")).unwrap(),
        "two"
    );
    fs::write(b.root.join("slot-1/progress.sav"), "second remote change").unwrap();
    assert_eq!(invoke(&b, "push", 1, T0 + 55).0, 0);
    fs::write(a.root.join("slot-1/progress.sav"), "keep this local change").unwrap();
    let (code, conflict) = invoke(&a, "push", 1, T0 + 56);
    assert_eq!(code, 3, "{conflict}");
    assert_eq!(conflict["data"]["action"], "conflict");
    let (code, resolved) = invoke(&a, "resolve_push", 1, T0 + 57);
    assert_eq!(code, 0, "{resolved}");
    assert_eq!(resolved["data"]["action"], "pushed");
    assert_eq!(
        fs::read_to_string(a.root.join("slot-1/progress.sav")).unwrap(),
        "keep this local change"
    );
    assert_eq!(invoke(&a, "history", 2, T0 + 60).1["data"], slot2_before);
    assert!(invoke(&a, "history", 3, T0 + 60).1["data"]["entries"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!a.root.join("slot-3/progress.sav").exists());
    assert_eq!(
        invoke(&a, "history", 2, T0 + 60).1["data"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        invoke(&a, "history", 1, T0 + 60).1["data"]["entries"]
            .as_array()
            .unwrap()
            .len()
            >= 2
    );
}

#[test]
fn literal_slot_suffix_id_and_explicit_desktop_slot_are_distinct() {
    let remote = Arc::new(MemoryRemote::new());
    let m = Machine::new(&remote);
    m.setup("first");
    fs::write(m.root.join("demo.json"), r#"{"format":1,"id":"demo-game-slot-2","name":"Demo","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#).unwrap();
    m.write_save("progress.sav", "progress");
    let flags = format!(
        "demo-game-slot-2 --manifest {} --saves-dir {}",
        m.root.join("demo.json").display(),
        m.root.join("saves").display()
    );
    let (code, direct) = m.json(&format!("push {flags}"), T0 + 1);
    assert_eq!(code, 0, "{direct}");
    assert_eq!(direct["data"]["game"], "demo-game-slot-2");
    let (code, slotted) = m.json(&format!("push {flags} --slot 3"), T0 + 2);
    assert_eq!(code, 0, "{slotted}");
    assert_eq!(slotted["data"]["game"], "demo-game-slot-2-slot-3");
    let (code, mismatch) = m.json(
        &format!(
            "status another-game --manifest {} --saves-dir {}",
            m.root.join("demo.json").display(),
            m.root.join("saves").display()
        ),
        T0 + 3,
    );
    assert_eq!(code, 2, "{mismatch}");
    assert_eq!(mismatch["error"]["code"], "usage");
}

/// Run `body` while a real `wrap` of `machine` runs its game. Then the game writes the save it had
/// in memory ("older progress") and quits, and this returns after the exit push.
#[cfg(unix)]
fn while_wrap_runs(machine: &Machine, body: impl FnOnce()) {
    let started = machine.root.join("started");
    let quit = machine.root.join("quit");
    // The game: says it runs, waits to be quit, then saves what it had in memory.
    let script = format!(
        "touch '{}'; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'older progress' > '{}'",
        started.display(),
        quit.display(),
        machine.root.join("saves/slot1.sav").display()
    );
    let mut wrap: Vec<String> = format!(
        "wrap --game {GAME} --manifest {} --saves-dir {} -- sh -c",
        machine.root.join("demo.json").display(),
        machine.root.join("saves").display()
    )
    .split_whitespace()
    .map(String::from)
    .collect();
    wrap.push(script);

    std::thread::scope(|scope| {
        // Lets the game quit even when an assertion below fails.
        struct Quit<'a>(&'a Path);
        impl Drop for Quit<'_> {
            fn drop(&mut self) {
                let _ = fs::write(self.0, "");
            }
        }
        let running = scope.spawn(|| machine.run_args(&wrap, "", T0 + 10));
        let release = Quit(&quit);
        for _ in 0..1000 {
            if started.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "the game never started");
        body();
        drop(release);
        assert_eq!(running.join().unwrap().0, 0);
    });
}

/// #853: `wrap` stopped waiting and runs the game; the choice is still pending. A late answer
/// leaves the running game's saves alone, and the exit push still asks.
#[cfg(unix)]
#[test]
fn a_late_answer_while_wrap_runs_the_game_changes_nothing() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    let second = Machine::new(&remote);
    second.setup("device-b");
    let save = first.root.join("saves/slot1.sav");

    while_wrap_runs(&first, || {
        let (code, out) = second.json(&format!("pull {} --anyway", second.game_flags()), T0 + 30);
        assert_eq!(code, 0, "{out}");
        second.write_save("slot1.sav", "device-b progress");
        let (code, out) = second.json(&format!("push {}", second.game_flags()), T0 + 60);
        assert_eq!(out["data"]["action"], "pushed", "{code} {out}");
        first.store.save_pending(&waiting_held()).unwrap();

        let (code, envelope) = first.json(&format!("answer {GAME} play-anyway"), T0 + 90);
        assert_eq!(code, 1, "{envelope}");
        assert_eq!(envelope["error"]["code"], "busy");
        assert_eq!(fs::read_to_string(&save).unwrap(), "chapter one");
        assert_eq!(
            first.store.load_pending(GAME).unwrap(),
            Some(waiting_held())
        );
    });

    // Both sides changed: the exit push asks, and device-b's save is still the server's.
    let choice = first.store.load_pending(GAME).unwrap().unwrap();
    assert_eq!(choice.kind, ChoiceKind::Conflict);
    assert_eq!(choice.server.unwrap().device, "device-b");
    assert_eq!(fs::read_to_string(&save).unwrap(), "older progress");
}

/// #853: `wrap` was killed during its wait and the game started again at once. The old `waiting`
/// flag does not make `answer` record an answer that the new `wrap` never reads.
#[cfg(unix)]
#[test]
fn an_answer_is_busy_when_a_killed_wrap_left_its_flag_and_a_new_one_runs() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    first.store.save_pending(&waiting_conflict()).unwrap();
    first.store.set_waiting(GAME, true).unwrap();
    // The new launch finds no choice to wait for.
    remote.set_reachable(false);

    while_wrap_runs(&first, || {
        let (code, envelope) = first.json(&format!("answer {GAME} keep-server"), T0 + 90);
        assert_eq!(code, 1, "{envelope}");
        assert_eq!(envelope["error"]["code"], "busy");
    });
    assert_eq!(
        first.store.load_pending(GAME).unwrap(),
        Some(waiting_conflict())
    );
}

/// #853: a second `wrap` of the game leaves the flag of one that still waits.
#[cfg(unix)]
#[test]
fn a_second_wrap_keeps_the_waiting_flag_of_a_live_one() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    while_wrap_runs(&first, || {
        first.store.set_waiting(GAME, true).unwrap();
        let (code, _) = first.run(&format!("wrap {} -- true", first.game_flags()), "", T0 + 20);
        assert_eq!(code, 0);
        assert!(first.store.is_waiting(GAME).unwrap());
    });
}

/// #858: a launch that synced settles an older conflict, so an offline exit does not bring it back
/// and no late answer runs for it.
#[cfg(unix)]
#[test]
fn a_synced_launch_settles_an_old_conflict_even_when_the_exit_is_offline() {
    let remote = Arc::new(MemoryRemote::new());
    let (first, _second) = two_changed_machines(&remote);
    // Settled outside `answer`: the pending file is still there.
    let (code, out) = first.json(
        &format!("pull {} --resolve keep-server", first.game_flags()),
        T0 + 200,
    );
    assert_eq!(code, 0, "{out}");
    first.store.save_pending(&waiting_conflict()).unwrap();

    while_wrap_runs(&first, || remote.set_reachable(false));

    assert_eq!(first.store.load_pending(GAME).unwrap(), None);
}

/// #853: a `waiting` flag left by a killed `wrap` does not swallow the answer.
#[test]
fn an_answer_after_a_killed_wrap_applies_itself() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    first.store.save_pending(&waiting_conflict()).unwrap();
    first.store.set_waiting(GAME, true).unwrap();

    let (code, envelope) = first.json(&format!("answer {GAME} keep-server"), T0 + 90);
    assert_eq!(code, 0, "{envelope}");
    assert!(
        envelope["data"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Applied keep-server"),
        "{envelope}"
    );
    assert!(first.store.load_pending(GAME).unwrap().is_none());
}

/// #858: nothing can be applied offline, so the answer fails and the choice stays.
#[test]
fn a_late_answer_while_offline_fails_and_keeps_the_choice_pending() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    remote.set_reachable(false);
    for (choice, answer) in [
        (waiting_conflict(), "keep-server"),
        (waiting_conflict(), "keep-local"),
        (waiting_held(), "play-anyway"),
    ] {
        first.store.save_pending(&choice).unwrap();
        let (code, envelope) = first.json(&format!("answer {GAME} {answer}"), T0 + 90);
        assert_eq!(code, 5, "{envelope}");
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["command"], "answer");
        assert_eq!(envelope["error"]["code"], "server_unreachable");
        let (code, out) = first.run(&format!("answer {GAME} {answer}"), "", T0 + 95);
        assert_eq!(code, 5, "{out}");
        assert!(!out.contains("Applied"), "{out}");
        assert_eq!(first.store.load_pending(GAME).unwrap(), Some(choice));
    }
}

/// #853: while a late answer is applied, the flag of a killed `wrap` is no live wait.
#[test]
fn a_late_answer_lowers_the_flag_a_killed_wrap_left() {
    let remote = Arc::new(MemoryRemote::new());
    let first = pushed_machine(&remote, "device-a");
    first.store.save_pending(&waiting_conflict()).unwrap();
    first.store.set_waiting(GAME, true).unwrap();
    remote.set_reachable(false);
    let (code, envelope) = first.json(&format!("answer {GAME} keep-server"), T0 + 90);
    assert_eq!(code, 5, "{envelope}");
    assert!(!first.store.is_waiting(GAME).unwrap());
}

/// `device-a` and `device-b` both changed their saves; device-a's choice waits.
fn two_changed_machines(remote: &Arc<MemoryRemote>) -> (Machine, Machine) {
    let first = pushed_machine(remote, "device-a");
    let second = Machine::new(remote);
    second.setup("device-b");
    second.run(&format!("pull {}", second.game_flags()), "", T0 + 30);
    second.write_save("slot1.sav", "server changed");
    let (code, out) = second.json(&format!("push {}", second.game_flags()), T0 + 60);
    assert_eq!(code, 0, "{out}");
    first.write_save("slot1.sav", "local changed");
    first.store.save_pending(&waiting_conflict()).unwrap();
    (first, second)
}

fn put_mark(remote: &MemoryRemote, device: &str, since: u64) {
    let mark = save_relay::presence::Mark {
        format: save_relay::presence::FORMAT,
        device: device.into(),
        since: save_relay::stamp::rfc3339(since),
        revision_read: Some(1),
    };
    remote
        .put(
            "save-relay/demo-game/playing.json",
            mark.to_json().as_bytes(),
            &Precondition::Any,
        )
        .unwrap();
}

/// #859: a late answer starts no game, so it leaves no mark and no play session.
#[test]
fn a_late_answer_leaves_no_mark_and_no_play_session() {
    for answer in ["keep-server", "keep-local"] {
        let remote = Arc::new(MemoryRemote::new());
        let (first, second) = two_changed_machines(&remote);

        let (code, envelope) = first.json(&format!("answer {GAME} {answer}"), T0 + 200);
        assert_eq!(code, 0, "{envelope}");

        assert_eq!(first.store.load_session(GAME).unwrap(), None, "{answer}");
        let (code, envelope) = second.json(&format!("pull {}", second.game_flags()), T0 + 7200);
        assert_eq!(code, 0, "{answer}: {envelope}");
    }
}

/// #859: the mark an ended session left (its exit push met the conflict) goes with the answer;
/// one written after the choice belongs to a session started since, and stays.
#[test]
fn a_late_answer_clears_only_the_mark_of_the_session_that_ended() {
    // `waiting_conflict` was asked at T0 + 180.
    for (since, held) in [(T0 + 100, false), (T0 + 600, true)] {
        let remote = Arc::new(MemoryRemote::new());
        let (first, second) = two_changed_machines(&remote);
        put_mark(&remote, "device-a", since);

        let (code, envelope) = first.json(&format!("answer {GAME} keep-local"), T0 + 900);
        assert_eq!(code, 0, "{envelope}");

        let (code, envelope) = second.json(&format!("pull {}", second.game_flags()), T0 + 7200);
        assert_eq!(code == 6, held, "mark since {since}: {envelope}");
    }
}

/// #852 on one server: a late answer holds when only the other side changed since the last sync,
/// where the plain rule would pull or push. A `pull --resolve` in the same state still pulls.
#[test]
fn a_late_answer_holds_when_only_the_other_side_changed() {
    let save = |m: &Machine| fs::read_to_string(m.root.join("saves/slot1.sav")).unwrap();
    let newer_elsewhere = |remote: &Arc<MemoryRemote>| {
        let first = pushed_machine(remote, "device-a");
        let second = Machine::new(remote);
        second.setup("device-b");
        second.run(&format!("pull {}", second.game_flags()), "", T0 + 30);
        second.write_save("slot1.sav", "server changed");
        let (code, out) = second.json(&format!("push {}", second.game_flags()), T0 + 60);
        assert_eq!(code, 0, "{out}");
        first.store.save_pending(&waiting_conflict()).unwrap();
        first
    };

    // Only the server changed: keep-local publishes this machine's save.
    let first = newer_elsewhere(&Arc::new(MemoryRemote::new()));
    let (code, out) = first.json(&format!("answer {GAME} keep-local"), T0 + 200);
    assert_eq!(code, 0, "{out}");
    let message = out["data"]["message"].as_str().unwrap();
    assert!(message.contains("Pushed revision 3"), "{message}");
    assert_eq!(save(&first), "chapter one");

    // No saves here: nothing to keep, so nothing is taken or published and the choice stays.
    let first = newer_elsewhere(&Arc::new(MemoryRemote::new()));
    fs::remove_file(first.root.join("saves/slot1.sav")).unwrap();
    let (code, out) = first.json(&format!("answer {GAME} keep-local"), T0 + 200);
    assert_eq!(code, 3, "{out}");
    let message = out["data"]["message"].as_str().unwrap();
    assert!(message.starts_with("Still unresolved"), "{message}");
    assert!(!first.root.join("saves/slot1.sav").exists());
    assert!(first.store.load_pending(GAME).unwrap().is_some());

    // Not an answer to a pending choice: `--resolve` settles only a conflict.
    let first = newer_elsewhere(&Arc::new(MemoryRemote::new()));
    let (code, out) = first.json(
        &format!("pull {} --resolve keep-local", first.game_flags()),
        T0 + 200,
    );
    assert_eq!(out["data"]["action"], "pulled", "{code} {out}");

    // Only this machine changed: keep-server takes the server's save and keeps this one there.
    let first = pushed_machine(&Arc::new(MemoryRemote::new()), "device-a");
    first.write_save("slot1.sav", "local changed");
    first.store.save_pending(&waiting_conflict()).unwrap();
    let (code, out) = first.json(&format!("answer {GAME} keep-server"), T0 + 200);
    assert_eq!(code, 0, "{out}");
    let message = out["data"]["message"].as_str().unwrap();
    assert!(message.contains("Pulled revision 1"), "{message}");
    assert_eq!(save(&first), "chapter one");
    let (_, history) = first.json(&format!("history {GAME}"), T0 + 260);
    assert_eq!(history["data"]["entries"].as_array().unwrap().len(), 2);
}

/// Every history entry on the server and the current revision, to see that nothing was published.
fn server_state(machine: &Machine, now: u64) -> (Value, Value) {
    let (_, history) = machine.json(&format!("history {GAME}"), now);
    let (_, status) = machine.json(&format!("status {}", machine.game_flags()), now);
    (history["data"].clone(), status["data"]["server"].clone())
}

/// #894: a conflict settled with `--resolve` asks nothing any more. A late `answer` finds no
/// choice, so it neither publishes this machine's saves over newer ones nor replaces new play.
#[test]
fn a_conflict_settled_by_hand_leaves_no_question_for_a_late_answer() {
    for command in ["pull", "push"] {
        for resolve in ["keep-server", "keep-local"] {
            let case = format!("{command} --resolve {resolve}");
            let remote = Arc::new(MemoryRemote::new());
            let (first, second) = two_changed_machines(&remote);
            let (code, out) = first.json(
                &format!("{command} {} --resolve {resolve}", first.game_flags()),
                T0 + 200,
            );
            assert_eq!(code, 0, "{case}: {out}");
            let done = if resolve == "keep-server" {
                "pulled"
            } else {
                "pushed"
            };
            assert_eq!(out["data"]["action"], done, "{case}");
            let (_, status) = first.json(&format!("status {}", first.game_flags()), T0 + 210);
            assert!(status["data"]["pending"].is_null(), "{case}: {status}");

            // The other machine publishes a newer save, and this one is played on.
            let flags = second.game_flags();
            let (code, out) = second.json(&format!("pull {flags} --anyway"), T0 + 300);
            assert_eq!(code, 0, "{case}: {out}");
            second.write_save("slot1.sav", "newer on the server");
            let (code, out) = second.json(&format!("push {flags}"), T0 + 360);
            assert_eq!(code, 0, "{case}: {out}");
            first.write_save("slot1.sav", "newer here");
            let before = server_state(&first, T0 + 400);

            for answer in ["keep-local", "keep-server"] {
                let (code, out) = first.json(&format!("answer {GAME} {answer}"), T0 + 420);
                assert_eq!(code, 2, "{case}, {answer}: {out}");
                assert_eq!(out["error"]["code"], "no_pending_choice", "{case}");
            }
            assert_eq!(server_state(&first, T0 + 400), before, "{case}");
            assert_eq!(
                fs::read_to_string(first.root.join("saves/slot1.sav")).unwrap(),
                "newer here",
                "{case}"
            );
        }
    }
}

/// #894: a sync that needed no `--resolve` but left the saves in step settles the question too.
#[test]
fn a_sync_that_leaves_the_saves_in_step_clears_the_question() {
    // This machine's save ("chapter one" is revision 1), the command, and what it answers.
    for (local, command, action) in [
        ("chapter one", "pull", "noop"),
        ("local changed", "pull", "pushed"),
        ("local changed", "push", "pushed"),
        ("local changed", "push --checkpoint", "pushed"),
    ] {
        for choice in [waiting_conflict(), waiting_held()] {
            let first = pushed_machine(&Arc::new(MemoryRemote::new()), "device-a");
            first.write_save("slot1.sav", local);
            first.store.save_pending(&choice).unwrap();
            let (code, out) = first.json(&format!("{command} {}", first.game_flags()), T0 + 200);
            assert_eq!(code, 0, "{command}: {out}");
            assert_eq!(out["data"]["action"], action, "{command}");
            assert_eq!(first.store.load_pending(GAME).unwrap(), None, "{command}");
        }
    }

    // The same files as the server's: adopted.
    for command in ["pull", "push"] {
        let (first, _second) = two_changed_machines(&Arc::new(MemoryRemote::new()));
        first.write_save("slot1.sav", "server changed");
        let (code, out) = first.json(&format!("{command} {}", first.game_flags()), T0 + 200);
        assert_eq!(code, 0, "{command}: {out}");
        assert_eq!(out["data"]["action"], "adopted", "{command}");
        assert_eq!(first.store.load_pending(GAME).unwrap(), None, "{command}");
    }
}

/// #894: a sync that settled nothing keeps the question. So does a `push` with nothing to do,
/// which is also the answer while only the server's saves differ (#852).
#[test]
fn a_sync_that_settles_nothing_keeps_the_question() {
    let kept = |machine: &Machine, line: &str, code: i32, action: &str| {
        let before = machine.store.load_pending(GAME).unwrap();
        assert!(before.is_some(), "{line}");
        let (got, out) = machine.json(&format!("{line} {}", machine.game_flags()), T0 + 200);
        assert_eq!(got, code, "{line}: {out}");
        assert_eq!(out["data"]["action"], action, "{line}");
        assert_eq!(machine.store.load_pending(GAME).unwrap(), before, "{line}");
    };

    let remote = Arc::new(MemoryRemote::new());
    let (first, _second) = two_changed_machines(&remote);
    kept(&first, "pull", 3, "conflict");
    kept(&first, "push", 3, "conflict");
    put_mark(&remote, "device-b", T0 + 100);
    kept(&first, "pull", 6, "held");
    // Only the server's save differs.
    first.write_save("slot1.sav", "chapter one");
    kept(&first, "push", 0, "noop");
    remote.set_reachable(false);
    kept(&first, "pull", 0, "offline");
    kept(&first, "push", 0, "deferred");
}

/// #894 while a `wrap` waits on the question: an answer it has not read yet stays for it, and so
/// does a hold a push says nothing about. A conflict nobody answered yet is settled and goes. A
/// `wrap` waits only while it runs with its flag up: a killed one left the flag, and one that
/// runs the game has none, so then an old answer goes too.
#[test]
fn a_sync_beside_a_waiting_wrap_never_takes_its_answer() {
    let mut answered = waiting_conflict();
    answered.answer = Some(Answer::KeepServer);
    let push = "push --resolve keep-local";
    let pull = "pull --anyway --resolve keep-local";
    for (choice, command, runs, waits, stays) in [
        (answered.clone(), push, true, true, true),
        (answered.clone(), push, false, true, false),
        (answered, push, true, false, false),
        (waiting_held(), push, true, true, true),
        (waiting_held(), pull, true, true, false),
        (waiting_conflict(), push, true, true, false),
    ] {
        let (first, _second) = two_changed_machines(&Arc::new(MemoryRemote::new()));
        let data = &first.store.dirs().data;
        let _running = runs.then(|| save_relay::lock::wrap_running(data, GAME).unwrap());
        first.store.save_pending(&choice).unwrap();
        first.store.set_waiting(GAME, waits).unwrap();
        let (code, out) = first.json(&format!("{command} {}", first.game_flags()), T0 + 200);
        assert_eq!(code, 0, "{command}: {out}");
        assert_eq!(out["data"]["action"], "pushed", "{command}");
        assert_eq!(
            first.store.load_pending(GAME).unwrap(),
            stays.then_some(choice.clone()),
            "{command}, runs {runs}, waits {waits}: {choice:?}"
        );
    }
}

/// #894: only the question that was there before the sync is settled by it. One that another
/// process writes while the sync runs stays.
#[test]
fn a_question_written_during_the_sync_stays() {
    /// Writes a newer question the first time the sync reads the server.
    struct AsksMeanwhile<'a> {
        inner: &'a MemoryRemote,
        store: &'a LocalStore,
        choice: PendingChoice,
    }
    impl Remote for AsksMeanwhile<'_> {
        fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
            self.inner.list(path)
        }
        fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
            self.store.save_pending(&self.choice)?;
            self.inner.get(path)
        }
        fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
            self.inner.put(path, bytes, pre)
        }
        fn mkcol(&self, path: &str) -> Result<()> {
            self.inner.mkcol(path)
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

    let remote = Arc::new(MemoryRemote::new());
    let (first, _second) = two_changed_machines(&remote);
    let mut newer = waiting_conflict();
    newer.time = "2026-10-31T19:55:00Z".into();
    let asks = AsksMeanwhile {
        inner: &remote,
        store: &first.store,
        choice: newer.clone(),
    };
    let args: Vec<String> = format!("pull {} --resolve keep-server", first.game_flags())
        .split_whitespace()
        .map(String::from)
        .collect();
    let (code, out) = first.run_on(&asks, &args, "", T0 + 200);
    assert_eq!(code, 0, "{out}");
    assert_eq!(first.store.load_pending(GAME).unwrap(), Some(newer));
}

/// The entry of revision 1 ("chapter one"), the oldest in the history.
fn first_entry(machine: &Machine) -> String {
    let (_, history) = machine.json(&format!("history {GAME}"), T0 + 190);
    let entries = history["data"]["entries"].as_array().unwrap();
    entries.last().unwrap()["entry"].as_str().unwrap().into()
}

/// #894: a restore puts this machine and the server on the restored save, so the question that
/// waited before it is settled: a late `answer` neither undoes the restore nor publishes over it.
#[test]
fn a_restore_leaves_no_question_for_a_late_answer() {
    for (choice, answers) in [
        (waiting_conflict(), ["keep-server", "keep-local"]),
        (waiting_held(), ["play-anyway", "wait"]),
    ] {
        for answer in answers {
            let (first, second) = two_changed_machines(&Arc::new(MemoryRemote::new()));
            first.store.save_pending(&choice).unwrap();
            let entry = first_entry(&first);
            let (code, out) =
                first.json(&format!("restore {} {entry}", first.game_flags()), T0 + 200);
            assert_eq!(code, 0, "{out}");
            let save = first.root.join("saves/slot1.sav");
            assert_eq!(fs::read_to_string(&save).unwrap(), "chapter one");

            // The other machine goes on from the restored save, and so does this one.
            let flags = second.game_flags();
            second.json(&format!("pull {flags} --resolve keep-server"), T0 + 300);
            second.write_save("slot1.sav", "newer on the server");
            let (code, out) = second.json(&format!("push {flags}"), T0 + 360);
            assert_eq!(code, 0, "{out}");
            first.write_save("slot1.sav", "newer here");
            let before = server_state(&first, T0 + 400);

            let (code, out) = first.json(&format!("answer {GAME} {answer}"), T0 + 420);
            assert_eq!(server_state(&first, T0 + 430), before, "{answer}: {out}");
            assert_eq!(
                fs::read_to_string(&save).unwrap(),
                "newer here",
                "{answer}: {out}"
            );
            assert_eq!(code, 2, "{answer}: {out}");
            assert_eq!(out["error"]["code"], "no_pending_choice", "{answer}");
        }
    }
}

/// #894: a restore that failed settled nothing.
#[test]
fn a_restore_that_fails_keeps_the_question() {
    let remote = Arc::new(MemoryRemote::new());
    let (first, _second) = two_changed_machines(&remote);
    let entry = first_entry(&first);
    let flags = first.game_flags();
    let (code, out) = first.json(
        &format!("restore {flags} 20260101T000000Z-nowhere"),
        T0 + 200,
    );
    assert_eq!(out["error"]["code"], "no_such_entry", "{code} {out}");
    remote.set_reachable(false);
    let (code, out) = first.json(&format!("restore {flags} {entry}"), T0 + 210);
    assert_eq!(code, 5, "{out}");
    assert_eq!(
        first.store.load_pending(GAME).unwrap(),
        Some(waiting_conflict())
    );
}

/// #894 while a `wrap` runs: as for a push, an answer a waiting `wrap` has not read yet stays for
/// it, and so does a hold, because a restore leaves the other machine's mark. A conflict goes, and
/// so does an old answer when no `wrap` waits: a killed one left its flag, or one runs the game.
#[test]
fn a_restore_beside_a_wrap_never_takes_its_answer() {
    let mut answered = waiting_conflict();
    answered.answer = Some(Answer::KeepLocal);
    for (choice, runs, waits, stays) in [
        (answered.clone(), true, true, true),
        (answered.clone(), false, true, false),
        (answered, true, false, false),
        (waiting_held(), true, true, true),
        (waiting_conflict(), true, true, false),
        (waiting_conflict(), true, false, false),
    ] {
        let (first, _second) = two_changed_machines(&Arc::new(MemoryRemote::new()));
        let entry = first_entry(&first);
        let data = &first.store.dirs().data;
        let _running = runs.then(|| save_relay::lock::wrap_running(data, GAME).unwrap());
        first.store.save_pending(&choice).unwrap();
        first.store.set_waiting(GAME, waits).unwrap();
        let (code, out) = first.json(&format!("restore {} {entry}", first.game_flags()), T0 + 200);
        assert_eq!(code, 0, "{out}");
        assert_eq!(
            first.store.load_pending(GAME).unwrap(),
            stays.then_some(choice.clone()),
            "runs {runs}, waits {waits}: {choice:?}"
        );
    }
}
