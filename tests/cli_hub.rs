// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/cli/tests/hub.rs, MIT; see NOTICE): the `hub publish` command and its envelope.
// Changes here: save-relay's `hub-publish` envelope and store, and the no-absolute-path rule.
#![cfg(feature = "hub")]

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::ClientSet;
use save_relay::creds::MemoryStore;
use save_relay::http::{Request, Response, Transport};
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
    creds: MemoryStore,
}

impl Machine {
    fn new() -> Self {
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
        Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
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
            &mut std::io::empty(),
            &mut output,
            &MemoryRemote::new(),
            &self.creds,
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

    fn hub_build(&self, build: &str) -> PathBuf {
        self.vars
            .data
            .join("save-relay")
            .join("hub")
            .join("demo-game")
            .join("linux")
            .join(build)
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
