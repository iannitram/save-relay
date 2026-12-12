//! `setup --mirror`, `sign-out --mirror` and `status` for the second cloud (X3), end to end
//! through `cli::run_with_net` against the in-memory Dropbox and Drive fakes and `MemoryStore`.
//! No network, no browser, invented accounts only.
#![allow(clippy::arc_with_non_send_sync)]
use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore};
use save_relay::fake::{FakeDrive, FakeDropbox, SIGN_IN_CODE};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::LocalStore;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::service::{token_account, Service};
use save_relay::{Error, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";

/// One transport for both clouds: a request goes to the fake whose host it names.
struct Router(FakeDropbox, FakeDrive);
impl Transport for Router {
    fn send(&self, request: &Request) -> Result<Response> {
        if request.url.contains("dropbox") {
            self.0.send(request)
        } else {
            self.1.send(request)
        }
    }
}

struct Machine {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
    transport: Arc<dyn Transport>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn clock() -> u64 {
    T0
}

fn no_browser(_url: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser here".into()))
}

impl Machine {
    fn new(name: &str) -> Machine {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root: PathBuf = std::env::temp_dir().join(format!(
            "save-relay-cli-mirror-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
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
        Machine {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
            transport: Arc::new(Router(FakeDropbox::new(), FakeDrive::new())),
        }
    }

    fn json(&self, line: &str, stdin: &str) -> (i32, Value) {
        let client = Client {
            id: "test-id",
            secret: Some("test-secret"),
        };
        let net = Net {
            transport: self.transport.clone(),
            open_browser: &no_browser,
            clients: ClientSet {
                google_desktop: client,
                google_device: client,
                dropbox: Client {
                    id: "test-key",
                    secret: None,
                },
            },
            game_mode: false,
            clock,
        };
        let args: Vec<String> = format!("{line} --json")
            .split_whitespace()
            .map(String::from)
            .collect();
        let mut input = stdin.as_bytes();
        let mut output = Vec::new();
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
        let out = String::from_utf8(output).unwrap();
        (
            code,
            serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("not JSON ({e}): {out}")),
        )
    }

    fn primary_dropbox(&self) {
        assert_eq!(
            self.json("setup --service dropbox --no-browser --device desk", "")
                .0,
            0
        );
        assert_eq!(
            self.json(
                "setup --service dropbox --finish --device desk",
                &format!("{SIGN_IN_CODE}\n")
            )
            .0,
            0
        );
    }

    fn mirror_drive(&self) -> (i32, Value) {
        assert_eq!(
            self.json(
                "setup --service gdrive --mirror --no-browser --device desk",
                ""
            )
            .0,
            0
        );
        self.json("setup --service gdrive --mirror --finish --device desk", "")
    }
}

#[test]
fn a_second_cloud_is_added_beside_the_first_and_both_tokens_are_kept() {
    let m = Machine::new("add");
    m.primary_dropbox();
    let (code, envelope) = m.mirror_drive();
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(envelope["data"]["service"], "gdrive");
    let config = m.store.load_config().unwrap().unwrap();
    assert_eq!(config.server, "dropbox", "the primary is unchanged");
    let mirror = m.store.load_mirror().unwrap().unwrap();
    assert_eq!(
        (mirror.server.as_str(), mirror.user.as_str()),
        ("gdrive", ACCOUNT)
    );
    assert!(m
        .creds
        .get(&token_account(Service::Dropbox, ACCOUNT).unwrap())
        .unwrap()
        .is_some());
    assert!(m
        .creds
        .get(&token_account(Service::Gdrive, ACCOUNT).unwrap())
        .unwrap()
        .is_some());
}

#[test]
fn status_names_the_mirror_and_is_null_without_one() {
    let m = Machine::new("status");
    m.primary_dropbox();
    let (code, envelope) = m.json("status", "");
    assert_eq!(code, 0, "{envelope}");
    assert!(envelope["data"].as_object().unwrap().contains_key("mirror"));
    assert!(envelope["data"]["mirror"].is_null());
    m.mirror_drive();
    let (_, envelope) = m.json("status", "");
    assert_eq!(
        envelope["data"]["mirror"],
        serde_json::json!({"service": "gdrive", "user": ACCOUNT, "signed_in": true})
    );
}

#[test]
fn the_mirror_cannot_be_the_same_service_as_the_primary_or_come_before_it() {
    let m = Machine::new("refuse");
    let (code, envelope) = m.json(
        "setup --service gdrive --mirror --no-browser --device desk",
        "",
    );
    assert_ne!(code, 0, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("set up"),
        "{envelope}"
    );
    m.primary_dropbox();
    let (code, envelope) = m.json(
        "setup --service dropbox --mirror --no-browser --device desk",
        "",
    );
    assert_ne!(code, 0, "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage");
    assert!(m.store.load_mirror().unwrap().is_none());
}

#[test]
fn sign_out_mirror_ends_only_the_mirror() {
    let m = Machine::new("signout");
    m.primary_dropbox();
    m.mirror_drive();
    let (code, envelope) = m.json("sign-out --mirror", "");
    assert_eq!(code, 0, "{envelope}");
    assert!(m.store.load_mirror().unwrap().is_none());
    assert!(m
        .creds
        .get(&token_account(Service::Gdrive, ACCOUNT).unwrap())
        .unwrap()
        .is_none());
    assert!(m.store.load_config().unwrap().is_some());
    assert!(m
        .creds
        .get(&token_account(Service::Dropbox, ACCOUNT).unwrap())
        .unwrap()
        .is_some());
}

#[test]
fn plain_sign_out_ends_both_clouds() {
    let m = Machine::new("signout-all");
    m.primary_dropbox();
    m.mirror_drive();
    assert_eq!(m.json("sign-out", "").0, 0);
    assert!(m.store.load_mirror().unwrap().is_none() && m.store.load_config().unwrap().is_none());
    assert!(m
        .creds
        .get(&token_account(Service::Gdrive, ACCOUNT).unwrap())
        .unwrap()
        .is_none());
    assert!(m
        .creds
        .get(&token_account(Service::Dropbox, ACCOUNT).unwrap())
        .unwrap()
        .is_none());
}
