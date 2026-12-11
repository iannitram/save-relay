//! `pull` and `push` with a second cloud, and `save-relay mirror status` and `mirror sync` (X8),
//! end to end through `cli::run_with_net` against the in-memory Dropbox and Drive fakes, either of
//! which a test can take down. No network, no browser, invented saves only.
#![allow(clippy::arc_with_non_send_sync)]
use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::MemoryStore;
use save_relay::fake::{FakeDrive, FakeDropbox, SIGN_IN_CODE};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::{Error, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const T0: u64 = 1_793_476_260;

struct Router {
    dbx: FakeDropbox,
    drv: FakeDrive,
    dbx_down: AtomicBool,
    drv_down: AtomicBool,
}
impl Transport for Router {
    fn send(&self, request: &Request) -> Result<Response> {
        let dropbox = request.url.contains("dropbox");
        if (dropbox && self.dbx_down.load(Ordering::SeqCst))
            || (!dropbox && self.drv_down.load(Ordering::SeqCst))
        {
            return Err(Error::Unreachable("this cloud is down".into()));
        }
        if dropbox {
            self.dbx.send(request)
        } else {
            self.drv.send(request)
        }
    }
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    router: Arc<Router>,
}

fn clock() -> u64 {
    T0
}
fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser here".into()))
}

impl Machine {
    fn new(name: &str, with_mirror: bool) -> Machine {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-mirror-run-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("saves")).unwrap();
        fs::write(root.join("demo.json"), r#"{"format":1,"id":"demo-game","name":"Demo Game","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#).unwrap();
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs {
            config: root.join("config/save-relay"),
            data: root.join("data/save-relay"),
        });
        let router = Arc::new(Router {
            dbx: FakeDropbox::new(),
            drv: FakeDrive::new(),
            dbx_down: AtomicBool::new(false),
            drv_down: AtomicBool::new(false),
        });
        let m = Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
            router,
        };
        assert_eq!(
            m.json("setup --service dropbox --no-browser --device desk", "")
                .0,
            0
        );
        assert_eq!(
            m.json(
                "setup --service dropbox --finish --device desk",
                &format!("{SIGN_IN_CODE}\n")
            )
            .0,
            0
        );
        if with_mirror {
            assert_eq!(
                m.json(
                    "setup --service gdrive --mirror --no-browser --device desk",
                    ""
                )
                .0,
                0
            );
            assert_eq!(
                m.json("setup --service gdrive --mirror --finish --device desk", "")
                    .0,
                0
            );
        }
        m
    }
    fn json(&self, line: &str, stdin: &str) -> (i32, Value) {
        let client = Client {
            id: "test-id",
            secret: Some("test-secret"),
        };
        let transport: Arc<dyn Transport> = self.router.clone();
        let net = Net {
            transport,
            open_browser: &no_browser,
            game_mode: false,
            clock,
            clients: ClientSet {
                google_desktop: client,
                google_device: client,
                dropbox: Client {
                    id: "test-key",
                    secret: None,
                },
            },
        };
        let args: Vec<String> = format!("{line} --json")
            .split_whitespace()
            .map(String::from)
            .collect();
        let (mut input, mut output) = (stdin.as_bytes(), Vec::new());
        let code = run_with_net(
            &args,
            &mut input,
            &mut output,
            &MemoryRemote::new(),
            &self.creds,
            &self.store,
            &self.vars,
            T0,
            &net,
        );
        let text = String::from_utf8(output).unwrap();
        (
            code,
            serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {text}")),
        )
    }
    fn flags(&self) -> String {
        format!(
            "demo-game --manifest {} --saves-dir {}",
            self.root.join("demo.json").display(),
            self.root.join("saves").display()
        )
    }
    fn save(&self, text: &str) {
        fs::write(self.root.join("saves/demo.sav"), text).unwrap();
    }
}

#[test]
fn a_push_goes_to_both_clouds_and_mirror_status_says_they_agree() {
    let m = Machine::new("push", true);
    m.save("first");
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pushed");
    assert_eq!(
        out["data"]["mirror"],
        json!({"served_by": "primary", "verdict": "seed", "pending": false})
    );
    let (code, out) = m.json("mirror status", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["primary"], "dropbox");
    assert_eq!(out["data"]["secondary"], "gdrive");
    assert_eq!(
        out["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
    assert_eq!(out["data"]["pending"], json!([]));
}

#[test]
fn a_pull_with_the_primary_down_is_served_by_the_secondary() {
    let m = Machine::new("pull", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    fs::remove_file(m.root.join("saves/demo.sav")).unwrap();
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json(&format!("pull {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pulled");
    assert_eq!(out["data"]["mirror"]["served_by"], "secondary");
    assert_eq!(
        fs::read_to_string(m.root.join("saves/demo.sav")).unwrap(),
        "first"
    );
}

#[test]
fn a_secondary_that_was_down_is_pending_until_mirror_sync_catches_it_up() {
    let m = Machine::new("pending", true);
    m.save("first");
    m.router.drv_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["action"], "pushed");
    assert_eq!(out["data"]["mirror"]["pending"], true);
    let (_, out) = m.json("mirror status", "");
    assert_eq!(out["data"]["pending"], json!(["demo-game"]));
    m.router.drv_down.store(false, Ordering::SeqCst);
    let (code, out) = m.json("mirror sync", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["synced"], json!(["demo-game"]));
    let (_, out) = m.json("mirror status", "");
    assert_eq!(out["data"]["pending"], json!([]));
    assert_eq!(
        out["data"]["games"],
        json!([{"game": "demo-game", "verdict": "in_sync"}])
    );
}

#[test]
fn mirror_sync_reports_no_games_when_the_clouds_are_already_in_step() {
    let m = Machine::new("already-in-step", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (code, out) = m.json("mirror sync", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["synced"], json!([]));
    assert_eq!(out["data"]["pending"], json!([]));
}

#[test]
fn with_no_second_cloud_pull_and_push_are_as_before_and_mirror_commands_say_so() {
    let m = Machine::new("single", false);
    m.save("first");
    let (code, out) = m.json(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{out}");
    assert!(out["data"]["mirror"].is_null());
    let (code, out) = m.json("mirror status", "");
    assert_ne!(code, 0, "{out}");
    assert_eq!(out["error"]["code"], "usage");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--mirror"),
        "{out}"
    );
}
