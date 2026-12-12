//! The `Mirror:` line a mirrored `push` prints when the primary cloud is unreachable (X8, #717):
//! the operation is served by the secondary, so the PRIMARY is the cloud named as behind. Checked
//! end to end through `cli::run_with_net` against the in-memory Dropbox and Drive fakes, taking the
//! primary down the same way `tests/cli_mirror_run.rs` does. No network, no browser, invented saves
//! only.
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
use serde_json::Value;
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
    fn new(name: &str) -> Machine {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-mirror-line-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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
            m.run("setup --service dropbox --no-browser --device desk", "")
                .0,
            0
        );
        assert_eq!(
            m.run(
                "setup --service dropbox --finish --device desk",
                &format!("{SIGN_IN_CODE}\n")
            )
            .0,
            0
        );
        assert_eq!(
            m.run(
                "setup --service gdrive --mirror --no-browser --device desk",
                ""
            )
            .0,
            0
        );
        assert_eq!(
            m.run("setup --service gdrive --mirror --finish --device desk", "")
                .0,
            0
        );
        m
    }
    fn run(&self, line: &str, stdin: &str) -> (i32, String) {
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
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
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
        (code, String::from_utf8(output).unwrap())
    }
    fn json(&self, line: &str) -> (i32, Value) {
        let (code, text) = self.run(&format!("{line} --json"), "");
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
fn a_push_with_the_primary_down_names_the_primary_as_behind() {
    let m = Machine::new("down");
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags())).0, 0);
    m.save("second");
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, text) = m.run(&format!("push {}", m.flags()), "");
    assert_eq!(code, 0, "{text}");
    assert!(
        text.contains("Mirror: Dropbox is behind; run save-relay mirror sync."),
        "{text}"
    );
    assert!(!text.contains("Google Drive is behind"), "{text}");
}

#[test]
fn the_json_summary_reports_the_secondary_served_the_push() {
    let m = Machine::new("down-json");
    m.save("first");
    assert_eq!(m.json(&format!("push {}", m.flags())).0, 0);
    m.save("second");
    m.router.dbx_down.store(true, Ordering::SeqCst);
    let (code, out) = m.json(&format!("push {}", m.flags()));
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["mirror"]["served_by"], "secondary");
    assert_eq!(out["data"]["mirror"]["pending"], true);
}
