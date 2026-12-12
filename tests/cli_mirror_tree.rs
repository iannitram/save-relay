//! `save-relay mirror verify` and `mirror copy` (X12), end to end through `cli::run_with_net`
//! against the in-memory Dropbox and Drive fakes, either of which a test can take down: the
//! check behind "byte for byte" and the one-time copy that never deletes. No network, no browser,
//! invented saves only.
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

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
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
            "save-relay-cli-mirror-tree-{}-{name}",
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
fn verify_says_ok_when_both_clouds_hold_the_same_bytes() {
    let m = Machine::new("verify-ok", true);
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    let (code, out) = m.json("mirror verify", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["ok"], true);
    assert!(out["data"]["files"].as_u64().unwrap() >= 3, "{out}");
    assert_eq!(out["data"]["differ"], json!([]));
}

#[test]
fn a_cloud_that_missed_a_push_fails_verify_and_a_copy_fixes_it_without_deleting() {
    let m = Machine::new("verify-copy", true);
    m.save("first");
    m.router.drv_down.store(true, Ordering::SeqCst);
    assert_eq!(m.json(&format!("push {}", m.flags()), "").0, 0);
    m.router.drv_down.store(false, Ordering::SeqCst);
    let (code, out) = m.json("mirror verify", "");
    assert_eq!(code, 1, "{out}");
    assert_eq!(out["data"]["ok"], false);
    assert!(
        !out["data"]["only_primary"].as_array().unwrap().is_empty(),
        "{out}"
    );

    let (code, dry) = m.json("mirror copy --dry-run", "");
    assert_eq!(code, 0, "{dry}");
    assert!(!dry["data"]["planned"].as_array().unwrap().is_empty());
    assert_eq!(dry["data"]["copied"], json!([]));
    assert_eq!(
        m.json("mirror verify", "").0,
        1,
        "a dry run changes nothing"
    );

    let (code, done) = m.json("mirror copy", "");
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["data"]["verified"], true);
    assert!(
        done["data"]["deleted"].is_null(),
        "there is no delete anywhere in this command"
    );
    assert_eq!(m.json("mirror verify", "").0, 0);
    let (_, again) = m.json("mirror copy", "");
    assert_eq!(
        again["data"]["copied"],
        json!([]),
        "a second copy finds nothing to do"
    );
}

#[test]
fn copy_can_run_the_other_way_and_needs_a_second_cloud() {
    let m = Machine::new("copy-reverse", true);
    m.save("first");
    m.router.dbx_down.store(true, Ordering::SeqCst);
    assert_eq!(
        m.json(&format!("push {}", m.flags()), "").0,
        0,
        "served by the second cloud"
    );
    m.router.dbx_down.store(false, Ordering::SeqCst);
    let (code, out) = m.json("mirror copy --from secondary", "");
    assert_eq!(code, 0, "{out}");
    assert_eq!(m.json("mirror verify", "").0, 0);
    let single = Machine::new("copy-single", false);
    let (code, out) = single.json("mirror copy", "");
    assert_ne!(code, 0);
    assert_eq!(out["error"]["code"], "usage");
}
