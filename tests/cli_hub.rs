// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/cli/tests/hub.rs, MIT; see NOTICE): the `hub publish`, `hub peers` and `hub forget`
// commands and their envelopes. Changes here: save-relay's `hub-publish`, `hub-peers` and
// `hub-forget` envelopes and store, `FileStore` coverage, and the no-absolute-path / no-key rules.
#![cfg(feature = "hub")]

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::ClientSet;
use save_relay::creds::{hub_account, CredentialStore, FileStore, MemoryStore};
use save_relay::http::{Request, Response, Transport};
use save_relay::hub::peers::{peers_path, remember_peer};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct NoNetwork;

impl Transport for NoNetwork {
    fn send(&self, _: &Request) -> Result<Response> {
        Err(Error::Unreachable("no network in this test".into()))
    }
}

fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser in this test".into()))
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: Box<dyn CredentialStore + Send + Sync>,
}

impl Machine {
    fn new() -> Self {
        Self::with_store(|_| Box::new(MemoryStore::new()))
    }

    fn with_file_store() -> (Self, PathBuf) {
        let mut file_path = PathBuf::new();
        let machine = Self::with_store(|root| {
            let path = root.join("credentials").join("logins.json");
            file_path = path.clone();
            Box::new(FileStore::new(path))
        });
        (machine, file_path)
    }

    fn with_store(
        make_creds: impl FnOnce(&PathBuf) -> Box<dyn CredentialStore + Send + Sync>,
    ) -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-hub-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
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
        let creds = make_creds(&root);
        Machine {
            root,
            store,
            vars,
            creds,
        }
    }

    /// A prepared build folder with an executable and one library file.
    fn prepared(&self, name: &str) -> PathBuf {
        let root = self.root.join(name);
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("player"), vec![1u8; 1000]).unwrap();
        fs::write(root.join("lib/big.bin"), vec![2u8; 10]).unwrap();
        fs::create_dir_all(root.join("logs")).unwrap();
        fs::write(root.join("logs/run.log"), b"the hub's log").unwrap();
        root
    }

    fn run(&self, args: &[String]) -> (i32, String) {
        self.run_with_stdin(args, &mut std::io::empty())
    }

    fn run_with_stdin(&self, args: &[String], stdin: &mut dyn std::io::Read) -> (i32, String) {
        let net = Net {
            transport: Arc::new(NoNetwork) as Arc<dyn Transport>,
            open_browser: &no_browser,
            clients: ClientSet::shipped(),
            game_mode: false,
            clock: || 1_793_476_260,
        };
        let mut output = Vec::new();
        let code = run_with_net(
            args,
            stdin,
            &mut output,
            &MemoryRemote::new(),
            &*self.creds,
            &self.store,
            &self.vars,
            1_793_476_260,
            &net,
        );
        (code, String::from_utf8(output).unwrap())
    }

    fn args(&self, words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    fn json(&self, words: &[&str]) -> (i32, Value) {
        let mut args = self.args(words);
        args.push("--json".into());
        let (code, out) = self.run(&args);
        assert_eq!(
            out.trim_end().lines().count(),
            1,
            "one envelope line: {out}"
        );
        (code, serde_json::from_str(out.trim_end()).unwrap())
    }

    fn app_hub_dir(&self, app_id: &str) -> PathBuf {
        self.vars.data.join("save-relay").join("hub").join(app_id)
    }

    fn hub_build(&self, build: &str) -> PathBuf {
        self.app_hub_dir("demo-game").join("linux").join(build)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn publish_prints_one_hub_publish_envelope_and_stores_the_build() {
    let machine = Machine::new();
    let source = machine.prepared("prepared");
    let from = source.to_str().unwrap();
    let (code, envelope) = machine.json(&[
        "hub",
        "publish",
        "--app",
        "demo-game",
        "--os",
        "linux",
        "--from",
        from,
    ]);

    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "hub-publish");
    let data = &envelope["data"];
    assert_eq!(data["app_id"], "demo-game");
    assert_eq!(data["os"], "linux");
    assert_eq!(data["store"], "demo-game/linux");
    assert_eq!(data["files_total"], 2);
    assert_eq!(data["bytes_total"], 1010);
    assert_eq!(data["pruned"], serde_json::json!([]));
    let build = data["build"].as_str().unwrap();
    assert_eq!(build.len(), 16, "{build}");
    assert!(
        build
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{build}"
    );
    let dir = machine.hub_build(build);
    assert!(dir.join("manifest.json").is_file());
    assert!(dir.join("lib/big.bin").is_file());
    assert!(!dir.join("logs").exists());

    // The hub picks the same build it just published.
    assert_eq!(
        save_relay::hub::newest(
            &machine.vars.data.join("save-relay").join("hub"),
            "demo-game",
            save_relay::gamefiles::HostOs::Linux
        )
        .unwrap(),
        Some(dir)
    );
}

#[test]
fn text_output_names_the_store_and_never_an_absolute_path() {
    let machine = Machine::new();
    let source = machine.prepared("prepared");
    let from = source.to_str().unwrap();
    let args = machine.args(&[
        "hub",
        "publish",
        "--app",
        "demo-game",
        "--os",
        "linux",
        "--from",
        from,
    ]);
    let (code, text) = machine.run(&args);

    assert_eq!(code, 0, "{text}");
    assert!(text.contains("published build"), "{text}");
    assert!(text.contains("demo-game/linux"), "{text}");
    let root = machine.root.display().to_string();
    assert!(!text.contains(&root), "an absolute path leaked: {text}");
}

#[test]
fn an_unknown_subcommand_is_a_usage_error_naming_publish() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&["hub", "frobnicate"]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "hub");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("publish"),
        "{envelope}"
    );
}

#[test]
fn bare_hub_is_a_usage_error() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&["hub"]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub");
    assert_eq!(envelope["error"]["code"], "usage");
}

#[test]
fn a_bad_os_or_missing_from_is_a_hub_publish_usage_error() {
    let machine = Machine::new();
    let source = machine.prepared("prepared");
    let from = source.to_str().unwrap();

    let (code, envelope) = machine.json(&[
        "hub",
        "publish",
        "--app",
        "demo-game",
        "--os",
        "beos",
        "--from",
        from,
    ]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub-publish");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(envelope["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--os"));

    let (code, envelope) = machine.json(&["hub", "publish", "--app", "demo-game", "--os", "linux"]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub-publish");
    assert!(envelope["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--from"));
}

#[test]
fn a_bad_app_id_is_a_hub_publish_usage_error() {
    let machine = Machine::new();
    let source = machine.prepared("prepared");
    let from = source.to_str().unwrap();
    let (code, envelope) = machine.json(&[
        "hub", "publish", "--app", "Bad_ID", "--os", "linux", "--from", from,
    ]);
    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub-publish");
    assert_eq!(envelope["error"]["code"], "usage");
}

// #509: `hub find` lists the home-network hubs for one app.

#[test]
fn find_with_zero_wait_prints_an_empty_hub_find_envelope() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&["hub", "find", "--app", "demo-game", "--wait-ms", "0"]);

    assert_eq!(code, 0, "{envelope}");
    assert_eq!(
        envelope,
        serde_json::json!({"ok": true, "command": "hub-find", "data": {"hubs": []}}),
        "{envelope}"
    );
}

#[test]
fn a_bad_app_id_is_a_hub_find_usage_error() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&["hub", "find", "--app", "Bad_ID"]);

    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub-find");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("--app: an app id"),
        "{envelope}"
    );
}

#[test]
fn a_bad_os_is_a_hub_find_usage_error() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&["hub", "find", "--app", "demo-game", "--os", "beos"]);

    assert_eq!(code, 2, "{envelope}");
    assert_eq!(envelope["command"], "hub-find");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("--os must be android, ios, linux, macos, windows or 3ds (got 'beos')"),
        "{envelope}"
    );
}

// Only Linux CI may send multicast: macOS must never prompt for Local Network access.
#[cfg(target_os = "linux")]
#[test]
fn find_lists_a_loopback_hub_with_its_name_address_port_and_targets() {
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::announce;
    use std::net::TcpListener;

    let machine = Machine::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let instance = format!("hub-find-{}", addr.port());
    let _announcement = announce(
        "game-find",
        &instance,
        &format!("{instance}.local."),
        "strix-halo",
        &[HostOs::Linux, HostOs::Android],
        &[addr.ip()],
        addr.port(),
        None,
    )
    .unwrap();

    let (code, envelope) =
        machine.json(&["hub", "find", "--app", "game-find", "--wait-ms", "5000"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "hub-find");
    let hubs = envelope["data"]["hubs"].as_array().unwrap();
    assert_eq!(hubs.len(), 1, "{envelope}");
    let hub = &hubs[0];
    assert_eq!(hub["hub"], "strix-halo");
    assert_eq!(hub["addr"], "127.0.0.1");
    assert_eq!(hub["port"], serde_json::json!(u64::from(addr.port())));
    assert_eq!(hub["targets"], serde_json::json!(["linux", "android"]));
}

// Only Linux CI may send multicast: macOS must never prompt for Local Network access.
#[cfg(target_os = "linux")]
#[test]
fn find_os_keeps_only_the_hubs_that_serve_it() {
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::announce;
    use std::net::TcpListener;

    let machine = Machine::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let instance = format!("hub-find-os-{}", addr.port());
    let _announcement = announce(
        "game-find-os",
        &instance,
        &format!("{instance}.local."),
        "desk",
        &[HostOs::Linux, HostOs::Android],
        &[addr.ip()],
        addr.port(),
        None,
    )
    .unwrap();

    let (code, envelope) = machine.json(&[
        "hub",
        "find",
        "--app",
        "game-find-os",
        "--wait-ms",
        "5000",
        "--os",
        "linux",
    ]);
    assert_eq!(code, 0, "{envelope}");
    let hubs = envelope["data"]["hubs"].as_array().unwrap();
    assert_eq!(hubs.len(), 1, "{envelope}");
    assert_eq!(hubs[0]["hub"], "desk");

    let (code, envelope) = machine.json(&[
        "hub",
        "find",
        "--app",
        "game-find-os",
        "--wait-ms",
        "5000",
        "--os",
        "windows",
    ]);
    assert_eq!(code, 0, "{envelope}");
    let hubs = envelope["data"]["hubs"].as_array().unwrap();
    assert!(hubs.is_empty(), "{envelope}");
}

#[test]
fn find_with_zero_wait_accepts_a_valid_os() {
    let machine = Machine::new();
    let (code, envelope) = machine.json(&[
        "hub",
        "find",
        "--app",
        "demo-game",
        "--wait-ms",
        "0",
        "--os",
        "linux",
    ]);

    assert_eq!(code, 0, "{envelope}");
    assert_eq!(
        envelope,
        serde_json::json!({"ok": true, "command": "hub-find", "data": {"hubs": []}}),
        "{envelope}"
    );
}

#[test]
fn bare_and_unknown_hub_commands_name_find_and_publish() {
    let machine = Machine::new();
    for words in [&["hub"][..], &["hub", "frobnicate"][..]] {
        let (code, envelope) = machine.json(words);
        assert_eq!(code, 2, "{envelope}");
        assert_eq!(envelope["error"]["code"], "usage");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains("find"), "{envelope}");
        assert!(message.contains("publish"), "{envelope}");
    }
}

#[test]
fn help_lists_hub_find() {
    assert!(save_relay::cli::usage().contains("hub find --app <id> [--wait-ms <n>] [--os <os>]"));
}

// #516: `hub peers` and `hub forget` over a file-backed credential store (`FileStore`).

fn test_key(seed: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    for (idx, slot) in key.iter_mut().enumerate() {
        *slot = seed.wrapping_add((idx as u8).wrapping_mul(7));
    }
    key
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn base64_unpadded(bytes: &[u8], alphabet: &[u8; 64]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(char::from(alphabet[(b0 >> 2) as usize]));
        out.push(char::from(
            alphabet[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize],
        ));
        if i + 1 < bytes.len() {
            out.push(char::from(
                alphabet[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize],
            ));
        }
        if i + 2 < bytes.len() {
            out.push(char::from(alphabet[(b2 & 0x3f) as usize]));
        }
        i += 3;
    }
    out
}

fn assert_contains_no_key_material(output: &str, key: &[u8; 32]) {
    let lower = hex_lower(key);
    let upper = lower.to_uppercase();
    let std_b64 = base64_unpadded(
        key,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
    );
    let url_b64 = base64_unpadded(
        key,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
    );
    assert!(
        !output.contains(&lower),
        "lowercase hex key leaked: {output}"
    );
    assert!(
        !output.contains(&upper),
        "uppercase hex key leaked: {output}"
    );
    assert!(!output.contains(&std_b64), "base64 key leaked: {output}");
    assert!(
        !output.contains(&url_b64),
        "url-safe base64 key leaked: {output}"
    );
    if let Ok(raw_utf8) = std::str::from_utf8(key) {
        assert!(!output.contains(raw_utf8), "raw key bytes leaked: {output}");
    }
}

#[test]
fn peers_and_forget_round_trip_with_file_store_and_never_print_keys_or_paths() {
    let (machine, creds_file) = Machine::with_file_store();
    let root_text = machine.root.display().to_string();

    // Empty state: JSON and human text.
    let (code, empty_json) = machine.json(&["hub", "peers", "--app", "demo-game"]);
    assert_eq!(code, 0, "{empty_json}");
    assert_eq!(
        empty_json,
        serde_json::json!({
            "ok": true,
            "command": "hub-peers",
            "data": { "peers": [] }
        })
    );
    let (code, empty_text) = machine.run(&machine.args(&["hub", "peers", "--app", "demo-game"]));
    assert_eq!(code, 0, "{empty_text}");
    assert_eq!(empty_text.trim_end(), "no paired devices");
    assert!(!empty_text.contains(&root_text), "{empty_text}");

    // Seed two peers in `demo-game` and one peer in `other-game` through `FileStore`.
    let key_handheld = test_key(0x21);
    let key_tablet = test_key(0x54);
    let key_other = test_key(0x89);
    let demo_dir = machine.app_hub_dir("demo-game");
    let other_dir = machine.app_hub_dir("other-game");
    remember_peer(
        &demo_dir,
        &*machine.creds,
        "demo-game",
        "handheld",
        &key_handheld,
    )
    .unwrap();
    remember_peer(
        &demo_dir,
        &*machine.creds,
        "demo-game",
        "tablet",
        &key_tablet,
    )
    .unwrap();
    remember_peer(
        &other_dir,
        &*machine.creds,
        "other-game",
        "handheld",
        &key_other,
    )
    .unwrap();
    assert!(creds_file.is_file());

    // `hub peers --json` lists names only, never a key or local path.
    let mut json_args = machine.args(&["hub", "peers", "--app", "demo-game"]);
    json_args.push("--json".into());
    let (code, raw_json) = machine.run(&json_args);
    assert_eq!(code, 0, "{raw_json}");
    for key in [&key_handheld, &key_tablet, &key_other] {
        assert_contains_no_key_material(&raw_json, key);
    }
    assert!(!raw_json.contains(&root_text), "{raw_json}");
    let envelope: Value = serde_json::from_str(raw_json.trim_end()).unwrap();
    assert_eq!(
        envelope,
        serde_json::json!({
            "ok": true,
            "command": "hub-peers",
            "data": {
                "peers": [
                    { "name": "handheld" },
                    { "name": "tablet" }
                ]
            }
        })
    );

    // `hub peers` text output lists names one per line, never a key or local path.
    let (code, text) = machine.run(&machine.args(&["hub", "peers", "--app", "demo-game"]));
    assert_eq!(code, 0, "{text}");
    assert_eq!(text.trim_end(), "handheld\ntablet");
    for key in [&key_handheld, &key_tablet, &key_other] {
        assert_contains_no_key_material(&text, key);
    }
    assert!(!text.contains(&root_text), "{text}");

    // `hub forget` removes the name from `peers.json` and deletes the key from `FileStore`.
    let (code, forget_env) = machine.json(&["hub", "forget", "--app", "demo-game", "handheld"]);
    assert_eq!(code, 0, "{forget_env}");
    assert_eq!(
        forget_env,
        serde_json::json!({
            "ok": true,
            "command": "hub-forget",
            "data": {
                "app_id": "demo-game",
                "forgotten": "handheld"
            }
        })
    );
    let forget_raw = forget_env.to_string();
    assert_contains_no_key_material(&forget_raw, &key_handheld);
    assert!(!forget_raw.contains(&root_text), "{forget_raw}");

    let peers_file_text = fs::read_to_string(peers_path(&demo_dir)).unwrap();
    assert_eq!(peers_file_text, r#"["tablet"]"#);
    assert!(machine
        .creds
        .get(&hub_account("demo-game", "handheld"))
        .unwrap()
        .is_none());
    let stored_file_text = fs::read_to_string(&creds_file).unwrap();
    assert_contains_no_key_material(&stored_file_text, &key_handheld);

    // Remaining peer in `demo-game` and same-named peer in `other-game` stay intact.
    assert!(machine
        .creds
        .get(&hub_account("demo-game", "tablet"))
        .unwrap()
        .is_some());
    assert!(machine
        .creds
        .get(&hub_account("other-game", "handheld"))
        .unwrap()
        .is_some());

    let (code, after_env) = machine.json(&["hub", "peers", "--app", "demo-game"]);
    assert_eq!(code, 0, "{after_env}");
    assert_eq!(
        after_env["data"]["peers"],
        serde_json::json!([{ "name": "tablet" }])
    );

    // Plain-text `hub forget` on the second peer removes the last entry cleanly.
    let (code, forget_text) =
        machine.run(&machine.args(&["hub", "forget", "--app", "demo-game", "tablet"]));
    assert_eq!(code, 0, "{forget_text}");
    assert!(forget_text.contains("tablet"), "{forget_text}");
    assert!(!forget_text.contains(&root_text), "{forget_text}");
    assert_contains_no_key_material(&forget_text, &key_tablet);
    assert!(machine
        .creds
        .get(&hub_account("demo-game", "tablet"))
        .unwrap()
        .is_none());
}

#[test]
fn forgetting_an_unknown_peer_returns_a_plain_hub_error_in_the_envelope() {
    let (machine, _creds_file) = Machine::with_file_store();
    let (code, envelope) = machine.json(&["hub", "forget", "--app", "demo-game", "ghost"]);

    assert_eq!(code, 1, "{envelope}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "hub-forget");
    assert_eq!(envelope["error"]["code"], "hub");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("ghost"), "{envelope}");
    assert!(
        !message.contains(&machine.root.display().to_string()),
        "{envelope}"
    );
}

#[test]
fn peers_and_forget_validate_flags_and_positionals_with_command_names() {
    let machine = Machine::new();

    for (words, expected_cmd) in [
        (&["hub", "peers"][..], "hub-peers"),
        (&["hub", "peers", "--app", "Bad_ID"][..], "hub-peers"),
        (
            &["hub", "peers", "--app", "demo-game", "extra"][..],
            "hub-peers",
        ),
        (&["hub", "forget"][..], "hub-forget"),
        (&["hub", "forget", "--app", "demo-game"][..], "hub-forget"),
        (
            &["hub", "forget", "--app", "Bad_ID", "phone"][..],
            "hub-forget",
        ),
        (
            &["hub", "forget", "--app", "demo-game", ""][..],
            "hub-forget",
        ),
        (
            &["hub", "forget", "--app", "demo-game", "bad/name"][..],
            "hub-forget",
        ),
        (
            &["hub", "forget", "--app", "demo-game", "a", "b"][..],
            "hub-forget",
        ),
    ] {
        let (code, envelope) = machine.json(words);
        assert_eq!(code, 2, "{words:?}: {envelope}");
        assert_eq!(envelope["ok"], false, "{words:?}: {envelope}");
        assert_eq!(envelope["command"], expected_cmd, "{words:?}: {envelope}");
        assert_eq!(envelope["error"]["code"], "usage", "{words:?}: {envelope}");
    }
}

#[test]
fn help_lists_hub_peers_and_forget() {
    let help = save_relay::cli::usage();
    assert!(help.contains("hub peers --app <id>"), "{help}");
    assert!(help.contains("hub forget --app <id> <name>"), "{help}");
}

// #520: `hub pair`, `ask_yes_no`, and the remembered hub (`hub.json`).

#[test]
fn ask_yes_no_reads_yes_no_reprompt_and_eof_accurately() {
    use save_relay::cli::ask_yes_no;
    use std::io::Cursor;

    let mut prompt_out = Vec::new();
    assert!(ask_yes_no(&mut Cursor::new(b"y\n"), Some(&mut prompt_out)).unwrap());
    assert!(prompt_out.is_empty());

    assert!(ask_yes_no(&mut Cursor::new(b"Yes\n"), Some(&mut prompt_out)).unwrap());
    assert!(prompt_out.is_empty());

    assert!(!ask_yes_no(&mut Cursor::new(b"n\n"), Some(&mut prompt_out)).unwrap());
    assert!(prompt_out.is_empty());

    assert!(!ask_yes_no(&mut Cursor::new(b"maybe\nno\n"), Some(&mut prompt_out)).unwrap());
    assert_eq!(
        String::from_utf8(prompt_out).unwrap(),
        "Please answer y or n: "
    );

    let mut second_out = Vec::new();
    assert!(ask_yes_no(&mut Cursor::new(b"maybe\nYES\r\n"), Some(&mut second_out)).unwrap());
    assert_eq!(
        String::from_utf8(second_out).unwrap(),
        "Please answer y or n: "
    );

    // Empty / closed stdin (EOF) counts as No.
    let mut eof_out = Vec::new();
    assert!(!ask_yes_no(&mut Cursor::new(b""), Some(&mut eof_out)).unwrap());
    assert!(eof_out.is_empty());

    // Unrecognized line followed by EOF also counts as No without looping.
    let mut trailing_eof_out = Vec::new();
    assert!(!ask_yes_no(&mut Cursor::new(b"maybe\n"), Some(&mut trailing_eof_out)).unwrap());
    assert_eq!(
        String::from_utf8(trailing_eof_out).unwrap(),
        "Please answer y or n: "
    );
}

#[test]
fn pair_refuses_public_addresses_zero_port_and_bad_flags_before_connecting() {
    let machine = Machine::new();

    for words in [
        &["hub", "pair"][..],
        &[
            "hub",
            "pair",
            "--app",
            "Bad_ID",
            "--address",
            "127.0.0.1:4123",
            "--hub",
            "desk",
        ][..],
        &["hub", "pair", "--app", "demo-game", "--hub", "desk"][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "8.8.8.8:4123",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "1.1.1.1:9000",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "[::ffff:192.168.1.10]:4123",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:0",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "192.168.1.10:0",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "not-an-ip",
            "--hub",
            "desk",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--hub",
            "",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--hub",
            "bad/hub",
        ][..],
        &[
            "hub",
            "pair",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--hub",
            "desk",
            "extra",
        ][..],
    ] {
        let (code, envelope) = machine.json(words);
        assert_eq!(code, 2, "{words:?}: {envelope}");
        assert_eq!(envelope["ok"], false, "{words:?}: {envelope}");
        assert_eq!(envelope["command"], "hub-pair", "{words:?}: {envelope}");
        assert_eq!(envelope["error"]["code"], "usage", "{words:?}: {envelope}");
    }
    assert!(!machine.app_hub_dir("demo-game").exists());
}

struct CliTestPairHandler<'a> {
    pair_wire: save_relay::hub::PairWire,
    session: &'a std::sync::Mutex<save_relay::hub::PairingSession>,
    peers: save_relay::hub::HubPeers<'a>,
}

impl save_relay::hub::RequestHandler for CliTestPairHandler<'_> {
    fn pair(
        &mut self,
        stream: &mut dyn save_relay::hub::Stream,
        device: &str,
        target: save_relay::gamefiles::HostOs,
    ) -> Result<()> {
        save_relay::hub::serve_pair(
            stream,
            &self.pair_wire,
            Some(self.session),
            device,
            target,
            &self.peers,
        )?;
        Ok(())
    }

    fn pair_v3(
        &mut self,
        stream: &mut dyn save_relay::hub::Stream,
        device: &str,
        target: save_relay::gamefiles::HostOs,
    ) -> Result<()> {
        save_relay::hub::serve_pair(
            stream,
            &self.pair_wire.v3().unwrap(),
            Some(self.session),
            device,
            target,
            &self.peers,
        )?;
        Ok(())
    }

    fn files(
        &mut self,
        _stream: &mut dyn save_relay::hub::Stream,
        _peer: &save_relay::hub::Peer,
        _target: save_relay::gamefiles::HostOs,
    ) -> Result<()> {
        unreachable!("cli_hub pairing test")
    }
}

#[test]
fn pair_with_closed_stdin_answers_no_writes_nothing_and_exits_nonzero() {
    use save_relay::hub::{
        read_peers, serve_request, HubPeers, PairWire, PairingSession, RouteWire, TcpHubStream,
        HUB_FILE,
    };
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;

    for with_json in [false, true] {
        let (device_machine, _creds_file) = Machine::with_file_store();
        let hub_machine = Machine::new();
        let hub_app_dir = hub_machine.app_hub_dir("demo-game");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let addr_str = addr.to_string();
        let session = Mutex::new(PairingSession::new());
        let route_wire = RouteWire::for_app("demo-game");
        let pair_wire = PairWire::for_app("demo-game");

        let (code, output) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_app_dir,
                    store: &*hub_machine.creds,
                    app: "demo-game",
                };
                let mut handler = CliTestPairHandler {
                    pair_wire,
                    session: &session,
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });

            let mut args = device_machine.args(&[
                "hub",
                "pair",
                "--app",
                "demo-game",
                "--address",
                &addr_str,
                "--hub",
                "studio-hub",
            ]);
            if with_json {
                args.push("--json".into());
            }
            let res = device_machine.run_with_stdin(&args, &mut std::io::empty());
            assert!(server.join().unwrap().is_err());
            res
        });

        assert_ne!(code, 0, "with_json={with_json}: {output}");
        let device_app_dir = device_machine.app_hub_dir("demo-game");
        assert!(!peers_path(&device_app_dir).exists());
        assert!(!device_app_dir.join(HUB_FILE).exists());
        assert!(device_machine
            .creds
            .get(&hub_account("demo-game", "studio-hub"))
            .unwrap()
            .is_none());
        assert!(read_peers(&hub_app_dir, &*hub_machine.creds, "demo-game")
            .unwrap()
            .is_empty());

        if with_json {
            let lines: Vec<&str> = output.trim_end().lines().collect();
            assert_eq!(lines.len(), 2, "{output}");
            let challenge: Value = serde_json::from_str(lines[0]).unwrap();
            assert_eq!(challenge["ok"], true);
            assert_eq!(challenge["command"], "hub-pair");
            assert_eq!(challenge["stage"], "confirm");
            assert_eq!(challenge["data"]["digits"].as_str().unwrap().len(), 6);
            let final_env: Value = serde_json::from_str(lines[1]).unwrap();
            assert_eq!(final_env["ok"], false);
            assert_eq!(final_env["command"], "hub-pair");
            assert_eq!(final_env["error"]["code"], "hub");
        }
    }
}

#[test]
fn pair_end_to_end_in_text_and_json_modes_writes_peer_key_and_hub_json_and_refusal_writes_nothing()
{
    use save_relay::hub::{
        pairing_key, read_peers, serve_request, HubPeers, PairWire, PairingSession, RouteWire,
        TcpHubStream, HUB_FILE,
    };
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    let auto_accept_owner = |session: &Mutex<PairingSession>, done: &AtomicBool| -> String {
        let start = Instant::now();
        while !done.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5) {
            let mut guard = session.lock().unwrap();
            if let Some(waiting) = guard.waiting() {
                let digits = waiting.digits;
                assert!(guard.answer(waiting.id, true));
                return digits;
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for pairing digits on hub");
    };

    // 1. Text mode with `"maybe\ny\n"` over `FileStore`.
    {
        let (device_machine, _creds_file) = Machine::with_file_store();
        let (hub_machine, _hub_creds_file) = Machine::with_file_store();
        let hub_app_dir = hub_machine.app_hub_dir("demo-game");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let addr_str = addr.to_string();
        let session = Mutex::new(PairingSession::new());
        let done = AtomicBool::new(false);
        let route_wire = RouteWire::for_app("demo-game");
        let pair_wire = PairWire::for_app("demo-game");

        let (code, text, hub_digits) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_app_dir,
                    store: &*hub_machine.creds,
                    app: "demo-game",
                };
                let mut handler = CliTestPairHandler {
                    pair_wire,
                    session: &session,
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });
            let owner = scope.spawn(|| auto_accept_owner(&session, &done));

            let args = device_machine.args(&[
                "hub",
                "pair",
                "--app",
                "demo-game",
                "--address",
                &addr_str,
                "--hub",
                "studio-hub",
            ]);
            let (code, text) =
                device_machine.run_with_stdin(&args, &mut Cursor::new(b"maybe\ny\n"));
            done.store(true, Ordering::SeqCst);
            server.join().unwrap().unwrap();
            let digits = owner.join().unwrap();
            (code, text, digits)
        });

        assert_eq!(code, 0, "{text}");
        assert!(text.contains(&hub_digits), "{text}");
        assert!(text.contains("Please answer y or n: "), "{text}");
        assert!(text.contains("paired with hub studio-hub"), "{text}");
        assert!(
            !text.contains(&device_machine.root.display().to_string()),
            "{text}"
        );

        let device_app_dir = device_machine.app_hub_dir("demo-game");
        let shared_key = *pairing_key(
            &device_app_dir,
            &*device_machine.creds,
            "demo-game",
            "studio-hub",
        )
        .unwrap();
        assert_contains_no_key_material(&text, &shared_key);

        let hub_peers = read_peers(&hub_app_dir, &*hub_machine.creds, "demo-game").unwrap();
        assert_eq!(hub_peers.len(), 1);
        let hub_key = *pairing_key(
            &hub_app_dir,
            &*hub_machine.creds,
            "demo-game",
            &hub_peers[0],
        )
        .unwrap();
        assert_eq!(shared_key, hub_key);

        let hub_json: Value =
            serde_json::from_str(&fs::read_to_string(device_app_dir.join(HUB_FILE)).unwrap())
                .unwrap();
        assert_eq!(hub_json["name"], "studio-hub");
        assert_eq!(hub_json["address"], addr_str);
    }

    // 2. `--json` mode with `"Yes\n"` over `FileStore`.
    {
        let (device_machine, _creds_file) = Machine::with_file_store();
        let (hub_machine, _hub_creds_file) = Machine::with_file_store();
        let hub_app_dir = hub_machine.app_hub_dir("demo-game");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let addr_str = addr.to_string();
        let session = Mutex::new(PairingSession::new());
        let done = AtomicBool::new(false);
        let route_wire = RouteWire::for_app("demo-game");
        let pair_wire = PairWire::for_app("demo-game");

        let (code, output, hub_digits) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_app_dir,
                    store: &*hub_machine.creds,
                    app: "demo-game",
                };
                let mut handler = CliTestPairHandler {
                    pair_wire,
                    session: &session,
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });
            let owner = scope.spawn(|| auto_accept_owner(&session, &done));

            let args = device_machine.args(&[
                "hub",
                "pair",
                "--app",
                "demo-game",
                "--address",
                &addr_str,
                "--hub",
                "studio-hub",
                "--json",
            ]);
            let (code, out) = device_machine.run_with_stdin(&args, &mut Cursor::new(b"Yes\n"));
            done.store(true, Ordering::SeqCst);
            server.join().unwrap().unwrap();
            let digits = owner.join().unwrap();
            (code, out, digits)
        });

        assert_eq!(code, 0, "{output}");
        let lines: Vec<&str> = output.trim_end().lines().collect();
        assert_eq!(lines.len(), 2, "{output}");
        let challenge: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            challenge,
            serde_json::json!({
                "ok": true,
                "command": "hub-pair",
                "stage": "confirm",
                "data": {
                    "app_id": "demo-game",
                    "hub": "studio-hub",
                    "address": addr_str,
                    "digits": hub_digits,
                }
            })
        );
        let done_env: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            done_env,
            serde_json::json!({
                "ok": true,
                "command": "hub-pair",
                "data": {
                    "app_id": "demo-game",
                    "hub": "studio-hub",
                    "address": addr_str,
                }
            })
        );

        let device_app_dir = device_machine.app_hub_dir("demo-game");
        let shared_key = *pairing_key(
            &device_app_dir,
            &*device_machine.creds,
            "demo-game",
            "studio-hub",
        )
        .unwrap();
        assert_contains_no_key_material(&output, &shared_key);

        let hub_json: Value =
            serde_json::from_str(&fs::read_to_string(device_app_dir.join(HUB_FILE)).unwrap())
                .unwrap();
        assert_eq!(hub_json["name"], "studio-hub");
        assert_eq!(hub_json["address"], addr_str);
    }

    // 3. Refusal (`"n\n"`) writes neither `peers.json`, credential key, nor `hub.json`.
    {
        let (device_machine, _creds_file) = Machine::with_file_store();
        let hub_machine = Machine::new();
        let hub_app_dir = hub_machine.app_hub_dir("demo-game");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let addr_str = addr.to_string();
        let session = Mutex::new(PairingSession::new());
        let route_wire = RouteWire::for_app("demo-game");
        let pair_wire = PairWire::for_app("demo-game");

        let (code, output) = thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (accepted, _) = listener.accept().unwrap();
                let mut stream = TcpHubStream::from_stream(accepted).unwrap();
                let peers = HubPeers {
                    hub_dir: &hub_app_dir,
                    store: &*hub_machine.creds,
                    app: "demo-game",
                };
                let mut handler = CliTestPairHandler {
                    pair_wire,
                    session: &session,
                    peers,
                };
                serve_request(&mut stream, &route_wire, &peers, &mut handler)
            });

            let args = device_machine.args(&[
                "hub",
                "pair",
                "--app",
                "demo-game",
                "--address",
                &addr_str,
                "--hub",
                "studio-hub",
                "--json",
            ]);
            let res = device_machine.run_with_stdin(&args, &mut Cursor::new(b"n\n"));
            assert!(server.join().unwrap().is_err());
            res
        });

        assert_eq!(code, 1, "{output}");
        let device_app_dir = device_machine.app_hub_dir("demo-game");
        assert!(!peers_path(&device_app_dir).exists());
        assert!(!device_app_dir.join(HUB_FILE).exists());
        assert!(device_machine
            .creds
            .get(&hub_account("demo-game", "studio-hub"))
            .unwrap()
            .is_none());
    }
}

#[test]
fn help_lists_hub_pair() {
    let help = save_relay::cli::usage();
    assert!(
        help.contains("hub pair --app <id> --address <ip:port> --hub <name>"),
        "{help}"
    );
}

// #524: `save-relay hub pull` over loopback TCP, JSON/text envelopes, folder protections,
// `EXIT_CANCELLED` (7), `storage_full` (1), and home-network `--address` enforcement.

fn pull_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

struct CliTestFilesHandler {
    files_wire: save_relay::hub::FilesWire,
    builds_root: PathBuf,
    app_id: String,
}

impl save_relay::hub::RequestHandler for CliTestFilesHandler {
    fn pair(
        &mut self,
        _stream: &mut dyn save_relay::hub::Stream,
        _device: &str,
        _target: save_relay::gamefiles::HostOs,
    ) -> Result<()> {
        unreachable!("cli_hub pull test")
    }

    fn files(
        &mut self,
        stream: &mut dyn save_relay::hub::Stream,
        peer: &save_relay::hub::Peer,
        target: save_relay::gamefiles::HostOs,
    ) -> Result<()> {
        save_relay::hub::serve_files(
            stream,
            &self.files_wire,
            peer,
            &self.builds_root,
            &self.app_id,
            target,
        )
    }
}

#[test]
fn help_lists_hub_pull() {
    let help = save_relay::cli::usage();
    assert!(
        help.contains("hub paired --app <id> [--wait-ms <n>]") && help.contains("hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir>"),
        "{help}"
    );
}

#[test]
fn pull_refuses_public_addresses_zero_port_bad_flags_and_protected_overlaps_before_connecting() {
    let _turn = pull_serial();
    let machine = Machine::new();
    let dest = machine.root.join("install");
    let state = machine.root.join("state");
    let dest_s = dest.to_str().unwrap();
    let state_s = state.to_str().unwrap();

    for words in [
        &["hub", "pull"][..],
        &[
            "hub",
            "pull",
            "--app",
            "Bad_ID",
            "--address",
            "127.0.0.1:4123",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--wait-ms",
            "not-a-number",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--dest",
            dest_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "8.8.8.8:4123",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "1.1.1.1:9000",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "[::ffff:192.168.1.10]:4123",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:0",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "192.168.1.10:0",
            "--dest",
            dest_s,
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--dest",
            "",
            "--state",
            state_s,
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--dest",
            dest_s,
            "--state",
            "",
        ][..],
        &[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:4123",
            "--dest",
            dest_s,
            "--state",
            state_s,
            "extra",
        ][..],
    ] {
        let (code, envelope) = machine.json(words);
        assert_eq!(code, 2, "{words:?}: {envelope}");
        assert_eq!(envelope["ok"], false, "{words:?}: {envelope}");
        assert_eq!(envelope["command"], "hub-pull", "{words:?}: {envelope}");
        assert_eq!(envelope["error"]["code"], "usage", "{words:?}: {envelope}");
    }

    // Protected folder overlaps and foreign `--state` files are refused with `destination_conflict`
    // (exit 1) before any TCP connection is attempted.
    let data_overlap = machine.vars.data.join("save-relay").join("inside-data");
    let foreign_state = machine.root.join("foreign-state");
    fs::create_dir_all(&foreign_state).unwrap();
    fs::write(foreign_state.join("notes.txt"), b"foreign").unwrap();

    for (bad_dest, bad_state) in [
        (&dest, &dest),
        (&data_overlap, &state),
        (&dest, &foreign_state),
    ] {
        let (code, envelope) = machine.json(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            "127.0.0.1:9",
            "--dest",
            bad_dest.to_str().unwrap(),
            "--state",
            bad_state.to_str().unwrap(),
        ]);
        assert_eq!(code, 1, "{envelope}");
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["command"], "hub-pull", "{envelope}");
        assert_eq!(
            envelope["error"]["code"], "destination_conflict",
            "{envelope}"
        );
    }
}

#[test]
fn pull_over_loopback_installs_published_tree_and_prints_valid_envelope_and_clean_text() {
    use save_relay::api::HubPullData;
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::{
        name_ok, remember_hub, serve_request, FilesWire, HubPeers, RouteWire, TcpHubStream,
        HUB_STAGE_DIR,
    };
    use std::net::TcpListener;
    use std::thread;

    let _turn = pull_serial();
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };

    let (device_machine, _dev_creds) = Machine::with_file_store();
    let (hub_machine, _hub_creds) = Machine::with_file_store();

    let source = hub_machine.prepared("prepared-pull");
    let (pub_code, pub_env) = hub_machine.json(&[
        "hub",
        "publish",
        "--app",
        "demo-game",
        "--os",
        os.token(),
        "--from",
        source.to_str().unwrap(),
        "--build-id",
        "build-524",
    ]);
    assert_eq!(pub_code, 0, "{pub_env}");

    let raw_device = save_relay::platform::machine_name();
    let device_name = if name_ok(&raw_device) {
        raw_device
    } else {
        "device".to_string()
    };
    let shared_key = test_key(0x73);
    let hub_app_dir = hub_machine.app_hub_dir("demo-game");
    let device_app_dir = device_machine.app_hub_dir("demo-game");
    remember_peer(
        &hub_app_dir,
        &*hub_machine.creds,
        "demo-game",
        &device_name,
        &shared_key,
    )
    .unwrap();
    remember_peer(
        &device_app_dir,
        &*device_machine.creds,
        "demo-game",
        "studio-hub",
        &shared_key,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let addr_str = addr.to_string();
    remember_hub(&device_app_dir, "studio-hub", &addr_str).unwrap();

    let dest = device_machine.root.join("game-install");
    let state = device_machine.root.join("game-state");

    let builds_root = hub_machine.vars.data.join("save-relay").join("hub");
    let route_wire = RouteWire::for_app("demo-game");
    let files_wire = FilesWire::for_app("demo-game");

    // 1. `--json` pull installs all files and prints one valid `HubPullData` envelope.
    let (code, raw_json) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let peers = HubPeers {
                hub_dir: &hub_app_dir,
                store: &*hub_machine.creds,
                app: "demo-game",
            };
            let mut handler = CliTestFilesHandler {
                files_wire: files_wire.clone(),
                builds_root: builds_root.clone(),
                app_id: "demo-game".into(),
            };
            serve_request(&mut stream, &route_wire, &peers, &mut handler)
        });

        let args = device_machine.args(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &addr_str,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--json",
        ]);
        let res = device_machine.run(&args);
        server.join().unwrap().unwrap();
        res
    });

    assert_eq!(code, 0, "{raw_json}");
    assert_eq!(raw_json.trim_end().lines().count(), 1, "{raw_json}");
    assert_contains_no_key_material(&raw_json, &shared_key);
    assert!(
        !raw_json.contains(&device_machine.root.display().to_string()),
        "absolute path leaked in JSON: {raw_json}"
    );
    let envelope: Value = serde_json::from_str(raw_json.trim_end()).unwrap();
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["command"], "hub-pull");
    let parsed_data: HubPullData = serde_json::from_value(envelope["data"].clone()).unwrap();
    assert_eq!(
        parsed_data,
        HubPullData {
            app_id: "demo-game".into(),
            hub: "studio-hub".into(),
            address: addr_str.clone(),
            state: "complete".into(),
            build_id: Some("build-524".into()),
            files_done: 2,
            files_total: 2,
            bytes_done: 1010,
            bytes_total: 1010,
            downloaded_files: 2,
            skipped_files: 0,
            bytes_fetched: 1010,
        }
    );
    assert_eq!(fs::read(dest.join("player")).unwrap(), vec![1u8; 1000]);
    assert_eq!(fs::read(dest.join("lib/big.bin")).unwrap(), vec![2u8; 10]);
    assert!(!dest.join("logs").exists());
    assert!(state.join("installed.json").is_file());

    // Leave a stale `.hub-stage` folder in the owned `--state` directory to verify
    // `refuse_foreign_state` permits it and the next `hub pull` sweeps it under the engine lock.
    fs::create_dir_all(state.join(HUB_STAGE_DIR)).unwrap();
    fs::write(state.join(HUB_STAGE_DIR).join("stale.tmp"), b"stale").unwrap();

    // 2. Second pull in human text mode sweeps `.hub-stage`, skips already-installed files, writes
    //    no absolute path or key to stdout, and exits 0.
    let (text_code, text_out) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let peers = HubPeers {
                hub_dir: &hub_app_dir,
                store: &*hub_machine.creds,
                app: "demo-game",
            };
            let mut handler = CliTestFilesHandler {
                files_wire: files_wire.clone(),
                builds_root: builds_root.clone(),
                app_id: "demo-game".into(),
            };
            serve_request(&mut stream, &route_wire, &peers, &mut handler)
        });

        let args = device_machine.args(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &addr_str,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ]);
        let res = device_machine.run(&args);
        server.join().unwrap().unwrap();
        res
    });

    assert_eq!(text_code, 0, "{text_out}");
    assert!(!state.join(HUB_STAGE_DIR).exists());
    assert!(
        text_out.contains("0 fetched now, 2 already there"),
        "{text_out}"
    );
    assert!(text_out.contains("studio-hub"), "{text_out}");
    assert_contains_no_key_material(&text_out, &shared_key);
    assert!(
        !text_out.contains(&device_machine.root.display().to_string()),
        "absolute path leaked in text: {text_out}"
    );
}

#[test]
fn pull_cancelled_via_interrupt_exits_with_7_and_next_pull_resumes_to_completion() {
    use save_relay::cli::{request_interrupt, EXIT_CANCELLED};
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::publish::publish;
    use save_relay::hub::{
        name_ok, serve_request, FilesWire, HubPeers, RouteWire, Stream, TcpHubStream, CHUNK_SIZE,
    };
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    struct InterruptingStream<S> {
        inner: S,
        written: usize,
        trigger_at: usize,
        parts_dir: PathBuf,
        fired: bool,
    }

    impl<S: Read> Read for InterruptingStream<S> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl<S: Write> Write for InterruptingStream<S> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = self.inner.write(buf)?;
            self.written += n;
            if !self.fired && self.written >= self.trigger_at {
                self.fired = true;
                let _ = self.inner.flush();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < deadline {
                    let has_verified_json = fs::read_dir(&self.parts_dir)
                        .ok()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.ok())
                        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"));
                    if has_verified_json {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                request_interrupt();
            }
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl<S: Stream> Stream for InterruptingStream<S> {}

    let _turn = pull_serial();
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };

    let device_machine = Machine::new();
    let hub_machine = Machine::new();

    let src = hub_machine.root.join("big-src");
    fs::create_dir_all(&src).unwrap();
    let file_a = vec![0x41u8; CHUNK_SIZE + 300];
    let file_b = vec![0x42u8; CHUNK_SIZE * 3 + 300];
    fs::write(src.join("a_first.pak"), &file_a).unwrap();
    fs::write(src.join("b_second.pak"), &file_b).unwrap();
    let builds_root = hub_machine.vars.data.join("save-relay").join("hub");
    publish(&builds_root, "demo-game", os, &src, Some("build-cancel")).unwrap();

    let raw_device = save_relay::platform::machine_name();
    let device_name = if name_ok(&raw_device) {
        raw_device
    } else {
        "device".to_string()
    };
    let shared_key = test_key(0x74);
    let hub_app_dir = hub_machine.app_hub_dir("demo-game");
    let device_app_dir = device_machine.app_hub_dir("demo-game");
    remember_peer(
        &hub_app_dir,
        &*hub_machine.creds,
        "demo-game",
        &device_name,
        &shared_key,
    )
    .unwrap();
    remember_peer(
        &device_app_dir,
        &*device_machine.creds,
        "demo-game",
        "studio-hub",
        &shared_key,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_str = listener.local_addr().unwrap().to_string();
    let dest = device_machine.root.join("dest");
    let state = device_machine.root.join("state");
    let route_wire = RouteWire::for_app("demo-game");
    let files_wire = FilesWire::for_app("demo-game");

    // 1. Trigger interrupt mid-pull -> exit code 7 (`EXIT_CANCELLED`) with `state: "cancelled"`.
    let (cancel_code, cancel_env) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = InterruptingStream {
                inner: TcpHubStream::from_stream(accepted).unwrap(),
                written: 0,
                trigger_at: file_a.len() + CHUNK_SIZE,
                parts_dir: state.join("parts"),
                fired: false,
            };
            let peers = HubPeers {
                hub_dir: &hub_app_dir,
                store: &*hub_machine.creds,
                app: "demo-game",
            };
            let mut handler = CliTestFilesHandler {
                files_wire: files_wire.clone(),
                builds_root: builds_root.clone(),
                app_id: "demo-game".into(),
            };
            let _ = serve_request(&mut stream, &route_wire, &peers, &mut handler);
        });

        let res = device_machine.json(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &addr_str,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ]);
        server.join().unwrap();
        res
    });

    assert_eq!(cancel_code, EXIT_CANCELLED, "{cancel_env}");
    assert_eq!(cancel_code, 7);
    assert_eq!(cancel_env["ok"], true);
    assert_eq!(cancel_env["command"], "hub-pull");
    assert_eq!(cancel_env["data"]["state"], "cancelled");
    assert!(!dest.join("a_first.pak").exists());
    assert!(!dest.join("b_second.pak").exists());

    // 2. Re-running `hub pull` clears the embedded interrupt flag, resumes `a_first.pak` from
    //    `state/parts`, and completes with exit code 0.
    let (resume_code, resume_env) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let peers = HubPeers {
                hub_dir: &hub_app_dir,
                store: &*hub_machine.creds,
                app: "demo-game",
            };
            let mut handler = CliTestFilesHandler {
                files_wire: files_wire.clone(),
                builds_root: builds_root.clone(),
                app_id: "demo-game".into(),
            };
            serve_request(&mut stream, &route_wire, &peers, &mut handler)
        });

        let res = device_machine.json(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &addr_str,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ]);
        server.join().unwrap().unwrap();
        res
    });

    assert_eq!(resume_code, 0, "{resume_env}");
    assert_eq!(resume_env["data"]["state"], "complete");
    assert_eq!(resume_env["data"]["skipped_files"], 1);
    assert_eq!(resume_env["data"]["downloaded_files"], 1);
    assert_eq!(resume_env["data"]["bytes_fetched"], file_b.len() as u64);
    assert_eq!(fs::read(dest.join("a_first.pak")).unwrap(), file_a);
    assert_eq!(fs::read(dest.join("b_second.pak")).unwrap(), file_b);
}

#[test]
fn pull_with_insufficient_free_space_exits_1_with_storage_full_before_requesting_payload() {
    use save_relay::gamefiles::{HostOs, MANIFEST_MAX_BYTES};
    use save_relay::hub::{
        handshake_peer, name_ok, serve_request, FilesWire, HubPeers, Peer, RequestHandler,
        RouteWire, Stream, TcpHubStream,
    };
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    struct HugeManifestHandler<'a> {
        files_wire: FilesWire,
        client_sent_have: &'a AtomicBool,
    }

    impl RequestHandler for HugeManifestHandler<'_> {
        fn pair(&mut self, _: &mut dyn Stream, _: &str, _: HostOs) -> Result<()> {
            unreachable!()
        }

        fn files(&mut self, stream: &mut dyn Stream, peer: &Peer, target: HostOs) -> Result<()> {
            let mut channel = handshake_peer(
                stream,
                self.files_wire.channel(),
                peer,
                target.token(),
                true,
            )?;
            let huge: u64 = 1 << 60;
            let manifest_json = format!(
                r#"{{"version":1,"app_id":"demo-game","files":[{{"path":"huge.pak","size":{huge},"sha256":"{}"}}]}}"#,
                "ab".repeat(32)
            );
            channel.send(
                stream,
                self.files_wire.manifest_aad(),
                manifest_json.into_bytes(),
            )?;
            if channel
                .receive(stream, self.files_wire.have_aad(), MANIFEST_MAX_BYTES)
                .is_ok()
            {
                self.client_sent_have.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    let _turn = pull_serial();
    if HostOs::current()
        .filter(|os| *os != HostOs::Threeds)
        .is_none()
    {
        return;
    }

    let device_machine = Machine::new();
    let hub_machine = Machine::new();

    let raw_device = save_relay::platform::machine_name();
    let device_name = if name_ok(&raw_device) {
        raw_device
    } else {
        "device".to_string()
    };
    let shared_key = test_key(0x75);
    let hub_app_dir = hub_machine.app_hub_dir("demo-game");
    let device_app_dir = device_machine.app_hub_dir("demo-game");
    remember_peer(
        &hub_app_dir,
        &*hub_machine.creds,
        "demo-game",
        &device_name,
        &shared_key,
    )
    .unwrap();
    remember_peer(
        &device_app_dir,
        &*device_machine.creds,
        "demo-game",
        "studio-hub",
        &shared_key,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_str = listener.local_addr().unwrap().to_string();
    let dest = device_machine.root.join("dest");
    let state = device_machine.root.join("state");
    let route_wire = RouteWire::for_app("demo-game");
    let files_wire = FilesWire::for_app("demo-game");
    let client_sent_have = AtomicBool::new(false);

    let (code, envelope) = thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (accepted, _) = listener.accept().unwrap();
            let mut stream = TcpHubStream::from_stream(accepted).unwrap();
            let peers = HubPeers {
                hub_dir: &hub_app_dir,
                store: &*hub_machine.creds,
                app: "demo-game",
            };
            let mut handler = HugeManifestHandler {
                files_wire: files_wire.clone(),
                client_sent_have: &client_sent_have,
            };
            let _ = serve_request(&mut stream, &route_wire, &peers, &mut handler);
        });

        let res = device_machine.json(&[
            "hub",
            "pull",
            "--app",
            "demo-game",
            "--address",
            &addr_str,
            "--dest",
            dest.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
        ]);
        server.join().unwrap();
        res
    });

    assert_eq!(code, 1, "{envelope}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["command"], "hub-pull");
    assert_eq!(envelope["error"]["code"], "storage_full", "{envelope}");
    assert!(
        !client_sent_have.load(Ordering::SeqCst),
        "device must fail with storage_full before sending have-list"
    );
    assert!(!dest.join("huge.pak").exists());
}

#[test]
fn paired_command_reports_choice_or_exits_1_with_hub_code_and_pull_uses_remembered_hub_without_address(
) {
    use save_relay::api::{HubPairedData, HubPullData};
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::{name_ok, remember_hub, HostConfig, HubHost};
    use std::net::TcpListener;

    let _turn = pull_serial();
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };

    let (device_machine, _dev_creds) = Machine::with_file_store();
    let (hub_machine, _hub_creds) = Machine::with_file_store();

    // 1. Usage errors on `hub paired` exit 2 with `command: "hub-paired"` and `code: "usage"`.
    for bad in [
        &["hub", "paired"][..],
        &["hub", "paired", "--app", "BAD APP"][..],
        &["hub", "paired", "--app", "demo-game", "--wait-ms", "abc"][..],
        &["hub", "paired", "--app", "demo-game", "extra"][..],
    ] {
        let (code, env) = device_machine.json(bad);
        assert_eq!(code, 2, "{bad:?}: {env}");
        assert_eq!(env["ok"], false);
        assert_eq!(env["command"], "hub-paired");
        assert_eq!(env["error"]["code"], "usage");
    }

    // 2. Nothing paired and nothing discovered -> exit 1 with `code: "hub"` ("No paired hub found").
    let (unpaired_code, unpaired_env) =
        device_machine.json(&["hub", "paired", "--app", "demo-game", "--wait-ms", "0"]);
    assert_eq!(unpaired_code, 1, "{unpaired_env}");
    assert_eq!(unpaired_env["ok"], false);
    assert_eq!(unpaired_env["command"], "hub-paired");
    assert_eq!(unpaired_env["error"]["code"], "hub");
    assert!(
        unpaired_env["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("No paired hub found"),
        "{unpaired_env}"
    );

    let dest_empty = device_machine.root.join("unpaired-dest");
    let state_empty = device_machine.root.join("unpaired-state");
    let (pull_unpaired_code, pull_unpaired_env) = device_machine.json(&[
        "hub",
        "pull",
        "--app",
        "demo-game",
        "--wait-ms",
        "0",
        "--dest",
        dest_empty.to_str().unwrap(),
        "--state",
        state_empty.to_str().unwrap(),
    ]);
    assert_eq!(pull_unpaired_code, 1, "{pull_unpaired_env}");
    assert_eq!(pull_unpaired_env["ok"], false);
    assert_eq!(pull_unpaired_env["command"], "hub-pull");
    assert_eq!(pull_unpaired_env["error"]["code"], "hub");

    // 3. Publish a build and start a running `HubHost` with `HostConfig::published_files`.
    let source = hub_machine.prepared("prepared-529");
    let (pub_code, pub_env) = hub_machine.json(&[
        "hub",
        "publish",
        "--app",
        "demo-game",
        "--os",
        os.token(),
        "--from",
        source.to_str().unwrap(),
        "--build-id",
        "build-529",
    ]);
    assert_eq!(pub_code, 0, "{pub_env}");

    let builds_root = hub_machine.vars.data.join("save-relay").join("hub");
    let hub_store = std::sync::Arc::new(save_relay::creds::MemoryStore::new());
    let raw_device = save_relay::platform::machine_name();
    let device_name = if name_ok(&raw_device) {
        raw_device
    } else {
        "device".to_string()
    };
    let shared_key = test_key(0x79);
    let hub_app_dir = hub_machine.app_hub_dir("demo-game");
    let device_app_dir = device_machine.app_hub_dir("demo-game");
    remember_peer(
        &hub_app_dir,
        &*hub_store,
        "demo-game",
        &device_name,
        &shared_key,
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = HubHost::start(
        vec![listener],
        HostConfig {
            app_id: "demo-game".into(),
            name: "studio-hub".into(),
            targets: vec![os],
            hub_dir: builds_root.clone(),
            store: hub_store,
            files: Some(HostConfig::published_files(builds_root, "demo-game")),
            pair: false,
            announce: false,
            on_request: None,
        },
    )
    .unwrap();
    let addr_str = host.address().to_string();
    remember_peer(
        &device_app_dir,
        &*device_machine.creds,
        "demo-game",
        "studio-hub",
        &shared_key,
    )
    .unwrap();
    remember_hub(&device_app_dir, "studio-hub", &addr_str).unwrap();

    // 4. `hub paired --app demo-game --wait-ms 0 --json` returns the remembered paired hub without keys.
    let (paired_code, paired_raw) = device_machine.run(&device_machine.args(&[
        "hub",
        "paired",
        "--app",
        "demo-game",
        "--wait-ms",
        "0",
        "--json",
    ]));
    assert_eq!(paired_code, 0, "{paired_raw}");
    assert_contains_no_key_material(&paired_raw, &shared_key);
    let paired_env: Value = serde_json::from_str(paired_raw.trim_end()).unwrap();
    assert_eq!(paired_env["ok"], true);
    assert_eq!(paired_env["command"], "hub-paired");
    let paired_data: HubPairedData = serde_json::from_value(paired_env["data"].clone()).unwrap();
    assert_eq!(
        paired_data,
        HubPairedData {
            app_id: "demo-game".into(),
            hub_name: "studio-hub".into(),
            hub_address: addr_str.clone(),
            peers: vec!["studio-hub".into()],
        }
    );

    // 5. `hub pull` with NO `--address` pulls from the paired hub via `find_paired`.
    let dest = device_machine.root.join("paired-dest");
    let state = device_machine.root.join("paired-state");
    let (pull_code, pull_env) = device_machine.json(&[
        "hub",
        "pull",
        "--app",
        "demo-game",
        "--wait-ms",
        "0",
        "--dest",
        dest.to_str().unwrap(),
        "--state",
        state.to_str().unwrap(),
    ]);
    assert_eq!(pull_code, 0, "{pull_env}");
    assert_eq!(pull_env["ok"], true);
    assert_eq!(pull_env["command"], "hub-pull");
    let pull_data: HubPullData = serde_json::from_value(pull_env["data"].clone()).unwrap();
    assert_eq!(pull_data.hub, "studio-hub");
    assert_eq!(pull_data.address, addr_str);
    assert_eq!(pull_data.build_id.as_deref(), Some("build-529"));
    assert_eq!(fs::read(dest.join("player")).unwrap(), vec![1u8; 1000]);
    assert_eq!(fs::read(dest.join("lib/big.bin")).unwrap(), vec![2u8; 10]);

    host.stop();
}

#[cfg(target_os = "linux")]
#[test]
fn pull_without_address_discovers_paired_hub_over_mdns_on_loopback() {
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::{name_ok, remember_hub, HostConfig, HubHost, HUB_FILE};
    use std::net::TcpListener;

    let _turn = pull_serial();
    let Some(os) = HostOs::current().filter(|os| *os != HostOs::Threeds) else {
        return;
    };

    let (device_machine, _dev_creds) = Machine::with_file_store();
    let (hub_machine, _hub_creds) = Machine::with_file_store();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let live_addr = listener.local_addr().unwrap();
    let app_id = format!("hub-pull-mdns-{}-{}", std::process::id(), live_addr.port());

    let source = hub_machine.prepared("prepared-mdns");
    let (pub_code, pub_env) = hub_machine.json(&[
        "hub",
        "publish",
        "--app",
        &app_id,
        "--os",
        os.token(),
        "--from",
        source.to_str().unwrap(),
        "--build-id",
        "build-mdns-529",
    ]);
    assert_eq!(pub_code, 0, "{pub_env}");

    let builds_root = hub_machine.vars.data.join("save-relay").join("hub");
    let hub_store = std::sync::Arc::new(save_relay::creds::MemoryStore::new());
    let raw_device = save_relay::platform::machine_name();
    let device_name = if name_ok(&raw_device) {
        raw_device
    } else {
        "device".to_string()
    };
    let shared_key = test_key(0x7a);
    let hub_app_dir = hub_machine.app_hub_dir(&app_id);
    let device_app_dir = device_machine.app_hub_dir(&app_id);
    remember_peer(
        &hub_app_dir,
        &*hub_store,
        &app_id,
        &device_name,
        &shared_key,
    )
    .unwrap();

    let host = HubHost::start(
        vec![listener],
        HostConfig {
            app_id: app_id.clone(),
            name: "loopback-hub".into(),
            targets: vec![os],
            hub_dir: builds_root.clone(),
            store: hub_store,
            files: Some(HostConfig::published_files(builds_root, &app_id)),
            pair: false,
            announce: true,
            on_request: None,
        },
    )
    .unwrap();
    remember_peer(
        &device_app_dir,
        &*device_machine.creds,
        &app_id,
        "loopback-hub",
        &shared_key,
    )
    .unwrap();
    // Record a stale unused remembered port in hub.json: live mDNS discovery must win over it
    // without rewriting hub.json on disk.
    let stale_addr = "127.0.0.1:9";
    remember_hub(&device_app_dir, "loopback-hub", stale_addr).unwrap();

    let dest = device_machine.root.join("mdns-dest");
    let state = device_machine.root.join("mdns-state");
    let (pull_code, pull_env) = device_machine.json(&[
        "hub",
        "pull",
        "--app",
        &app_id,
        "--dest",
        dest.to_str().unwrap(),
        "--state",
        state.to_str().unwrap(),
    ]);
    assert_eq!(pull_code, 0, "{pull_env}");
    assert_eq!(pull_env["data"]["hub"], "loopback-hub");
    assert_eq!(pull_env["data"]["address"], live_addr.to_string());
    assert_eq!(fs::read(dest.join("player")).unwrap(), vec![1u8; 1000]);

    // hub.json is not rewritten on discovery (#529).
    let hub_json: Value =
        serde_json::from_str(&fs::read_to_string(device_app_dir.join(HUB_FILE)).unwrap()).unwrap();
    assert_eq!(hub_json["address"], stale_addr);

    host.stop();
}

#[test]
fn hub_report_reaches_a_hub_over_loopback_and_hub_fleet_prints_it() {
    let device = Machine::new();
    let hub = Machine::new();
    let name = save_relay::platform::machine_name();
    let key = [5u8; 32];
    remember_peer(
        &hub.app_hub_dir("demo-game"),
        &*hub.creds,
        "demo-game",
        &name,
        &key,
    )
    .unwrap();
    remember_peer(
        &device.app_hub_dir("demo-game"),
        &*device.creds,
        "demo-game",
        "studio",
        &key,
    )
    .unwrap();
    let store = Arc::new(MemoryStore::new());
    store
        .set(
            &hub_account("demo-game", &name),
            &hub.creds
                .get(&hub_account("demo-game", &name))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let host = save_relay::hub::HubHost::start(
        vec![std::net::TcpListener::bind("127.0.0.1:0").unwrap()],
        save_relay::hub::HostConfig {
            app_id: "demo-game".into(),
            name: "studio".into(),
            targets: vec![save_relay::gamefiles::HostOs::Linux],
            hub_dir: hub.vars.data.join("save-relay").join("hub"),
            store,
            files: None,
            pair: false,
            announce: false,
            on_request: None,
        },
    )
    .unwrap();
    let address = host.address().to_string();

    let (code, envelope) = hub.json(&["hub", "fleet", "--app", "demo-game"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["devices"], serde_json::json!([]));

    let (code, envelope) = device.json(&[
        "hub",
        "report",
        "--app",
        "demo-game",
        "--address",
        &address,
        "--build-id",
        "build-7",
    ]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "hub-report");
    assert_eq!(envelope["data"]["hub"], "studio");
    assert_eq!(envelope["data"]["device"], name.as_str());
    assert_eq!(envelope["data"]["build_id"], "build-7");
    assert_eq!(envelope["data"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(envelope["data"]["last_sync"], Value::Null);
    assert!(envelope["data"]["free_bytes"].is_u64(), "{envelope}");

    let (code, envelope) = hub.json(&["hub", "fleet", "--app", "demo-game"]);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["command"], "hub-fleet");
    let devices = envelope["data"]["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{envelope}");
    assert_eq!(devices[0]["device"], name.as_str());
    assert_eq!(devices[0]["build_id"], "build-7");
    let (code, text) = hub.run(&hub.args(&["hub", "fleet", "--app", "demo-game"]));
    assert_eq!(code, 0);
    assert!(text.contains(&name) && text.contains("build-7"), "{text}");
    host.stop();

    for (words, command) in [
        (&["hub", "report"][..], "hub-report"),
        (
            &["hub", "report", "--app", "demo-game", "--build-id", ""][..],
            "hub-report",
        ),
        (
            &[
                "hub",
                "report",
                "--app",
                "demo-game",
                "--address",
                "8.8.8.8:1",
            ][..],
            "hub-report",
        ),
        (&["hub", "fleet"][..], "hub-fleet"),
    ] {
        let (code, envelope) = device.json(words);
        assert_eq!(code, 2, "{envelope}");
        assert_eq!(envelope["command"], command);
    }
}
