//! The two-cloud calls of the C interface (X10): `save_relay_mirror_status`, `_sync` and `_off`,
//! `save_relay_game_files_list` over both clouds (#733), and the `mirror` object that
//! `save_relay_push` and `_pull` carry once a second cloud is set up. The app brings its
//! credential store and, here, one fake transport for both clouds. Invented account, app ids and
//! saves only.
#![cfg(feature = "ffi")]
use save_relay::clients::ClientSet;
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
use save_relay::ffi::*;
use save_relay::gamefiles::HostOs;
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, LocalStore, MirrorConfig};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{ensure_dir, Precondition};
use save_relay::service::{self, Service};
use save_relay::{Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MANIFEST: &str = r#"{"format":1,"id":"ffi-game","name":"FFI Game","saves":{},"saves_from":"launcher","include":["**/*"]}"#;
const ACCOUNT: &str = "fake@example.com";

/// `FakeDrive` holds a non-`Send` hook; these tests run one request at a time on one thread.
struct Single<T>(T);
unsafe impl<T> Send for Single<T> {}
unsafe impl<T> Sync for Single<T> {}

struct Router {
    dbx: FakeDropbox,
    drv: Single<FakeDrive>,
    drv_down: AtomicBool,
    dbx_down: AtomicBool,
    /// Every Dropbox token refresh also rotates the refresh token.
    dbx_rotates: AtomicBool,
    /// The same for Drive.
    drv_rotates: AtomicBool,
}
impl Transport for Router {
    fn send(&self, request: &Request) -> Result<Response> {
        let dropbox = request.url.contains("dropbox");
        if !dropbox && self.drv_down.load(Ordering::SeqCst) {
            return Err(Error::Unreachable("drive is down".into()));
        }
        if dropbox && self.dbx_down.load(Ordering::SeqCst) {
            return Err(Error::Unreachable("dropbox is down".into()));
        }
        let (rotates, fake): (_, &dyn Transport) = if dropbox {
            (&self.dbx_rotates, &self.dbx)
        } else {
            (&self.drv_rotates, &self.drv.0)
        };
        let response = fake.send(request)?;
        if rotates.load(Ordering::SeqCst) && request.url.ends_with("/token") {
            let mut answer: Value = serde_json::from_slice(&response.body).unwrap();
            answer["refresh_token"] = json!(if dropbox {
                "rotated-dbx"
            } else {
                "rotated-drv"
            });
            return Ok(Response::new(response.status, answer.to_string()));
        }
        Ok(response)
    }
}

type Secrets = Mutex<HashMap<String, String>>;

unsafe extern "C" fn cred_get(
    ud: *mut c_void,
    account: *const c_char,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    let secrets = (*(ud as *const Secrets)).lock().unwrap();
    match secrets.get(CStr::from_ptr(account).to_str().unwrap()) {
        Some(s) if s.len() <= cap => {
            std::ptr::copy_nonoverlapping(s.as_ptr(), buf, s.len());
            *len = s.len();
            0
        }
        Some(_) => 2,
        None => 1,
    }
}
unsafe extern "C" fn cred_set(
    ud: *mut c_void,
    account: *const c_char,
    secret: *const c_char,
) -> c_int {
    (*(ud as *const Secrets)).lock().unwrap().insert(
        CStr::from_ptr(account).to_str().unwrap().into(),
        CStr::from_ptr(secret).to_str().unwrap().into(),
    );
    0
}
unsafe extern "C" fn cred_delete(ud: *mut c_void, account: *const c_char) -> c_int {
    (*(ud as *const Secrets))
        .lock()
        .unwrap()
        .remove(CStr::from_ptr(account).to_str().unwrap());
    0
}
unsafe extern "C" fn http(
    _: *mut c_void,
    _: *const SaveRelayHttpRequest,
    _: *mut SaveRelayHttpSink,
) -> c_int {
    7
}

fn envelope(pointer: *mut c_char) -> Value {
    assert!(!pointer.is_null());
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { save_relay_free(pointer) };
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

struct Device {
    root: PathBuf,
    secrets: &'static Secrets,
    router: Arc<Router>,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One device already signed in to Dropbox, and to Drive as the second cloud when `mirror`.
fn device(name: &str, mirror: bool) -> Device {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "sr-ffi-mirror-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    for sub in ["home", "data", "config", "saves"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    let vars = PathVars {
        home: root.join("home"),
        data: root.join("data"),
        config: root.join("config"),
        documents: None,
    };
    let store = LocalStore::new(AppDirs::from_vars(&vars));
    store
        .save_config(&Config {
            format: 1,
            server: "dropbox".into(),
            user: ACCOUNT.into(),
            root: "save-relay".into(),
            device: "tablet".into(),
        })
        .unwrap();
    let secrets: &'static Secrets = Box::leak(Box::new(Mutex::new(HashMap::from([(
        format!("dropbox:{ACCOUNT}"),
        REFRESH_TOKEN.to_string(),
    )]))));
    if mirror {
        store
            .save_mirror(&MirrorConfig {
                format: 1,
                server: "gdrive".into(),
                user: ACCOUNT.into(),
            })
            .unwrap();
        secrets
            .lock()
            .unwrap()
            .insert(format!("gdrive:{ACCOUNT}"), REFRESH_TOKEN.to_string());
    }
    let router = Arc::new(Router {
        dbx: FakeDropbox::new(),
        drv: Single(FakeDrive::new()),
        drv_down: AtomicBool::new(false),
        dbx_down: AtomicBool::new(false),
        dbx_rotates: AtomicBool::new(false),
        drv_rotates: AtomicBool::new(false),
    });
    let path = |sub: &str| CString::new(root.join(sub).to_str().unwrap()).unwrap();
    let (home, data, config) = (path("home"), path("data"), path("config"));
    let host = SaveRelayHost {
        user_data: secrets as *const Secrets as *mut c_void,
        home: home.as_ptr(),
        data: data.as_ptr(),
        config: config.as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(cred_get),
        cred_set: Some(cred_set),
        cred_delete: Some(cred_delete),
        http: Some(http),
    };
    let transport: Arc<dyn Transport + Send + Sync> = router.clone();
    let init: Value = serde_json::from_str(&unsafe {
        init_with_net(&host, None, Some(transport), ClientSet::shipped())
    })
    .unwrap();
    assert_eq!(init["ok"], true, "{init}");
    Device {
        root,
        secrets,
        router,
    }
}

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

impl Device {
    fn push(&self, content: &str) -> Value {
        std::fs::write(self.root.join("saves/a.sav"), content).unwrap();
        envelope(unsafe {
            save_relay_push(
                c(MANIFEST).as_ptr(),
                c(self.root.join("saves").to_str().unwrap()).as_ptr(),
                std::ptr::null(),
            )
        })
    }
}

#[test]
fn push_carries_the_mirror_object_and_status_says_both_clouds_agree() {
    let d = device("push", true);
    let pushed = d.push("first");
    assert_eq!(pushed["data"]["action"], "pushed", "{pushed}");
    assert_eq!(
        pushed["data"]["mirror"],
        json!({"served_by": "primary", "verdict": "seed", "pending": false})
    );
    let status = envelope(save_relay_mirror_status());
    assert_eq!(status["data"]["primary"], "dropbox");
    assert_eq!(status["data"]["secondary"], "gdrive");
    assert_eq!(
        status["data"]["games"],
        json!([{"game": "ffi-game", "verdict": "in_sync"}])
    );
    assert_eq!(status["data"]["pending"], json!([]));
}

#[test]
fn a_down_second_cloud_is_pending_and_mirror_sync_catches_it_up() {
    let d = device("pending", true);
    d.router.drv_down.store(true, Ordering::SeqCst);
    assert_eq!(d.push("first")["data"]["mirror"]["pending"], true);
    assert_eq!(
        envelope(save_relay_mirror_status())["data"]["pending"],
        json!(["ffi-game"])
    );
    d.router.drv_down.store(false, Ordering::SeqCst);
    assert_eq!(
        envelope(save_relay_mirror_sync())["data"]["synced"],
        json!(["ffi-game"])
    );
    assert_eq!(
        envelope(save_relay_mirror_status())["data"]["pending"],
        json!([])
    );
}

#[test]
fn mirror_off_removes_only_the_second_cloud_and_its_token() {
    let d = device("off", true);
    let off = envelope(save_relay_mirror_off());
    assert_eq!(off["ok"], true, "{off}");
    let secrets = d.secrets.lock().unwrap();
    assert!(!secrets.contains_key(&format!("gdrive:{ACCOUNT}")));
    assert!(secrets.contains_key(&format!("dropbox:{ACCOUNT}")));
    drop(secrets);
    assert!(d.push("first")["data"]["mirror"].is_null());
}

#[test]
fn without_a_second_cloud_the_mirror_calls_say_so() {
    let _d = device("none", false);
    let status = envelope(save_relay_mirror_status());
    assert_eq!(status["ok"], false);
    assert_eq!(status["error"]["code"], "usage");
}

/// The folder name the library lists for the machine running this test.
fn this_os() -> &'static str {
    HostOs::current().unwrap().token()
}

impl Device {
    /// Publish a manifest for `app` on the cloud `server` ("dropbox" or "gdrive").
    fn publish(&self, server: &str, app: &str) {
        let creds = MemoryStore::new();
        creds
            .set(
                &service::token_account(Service::from_server(server).unwrap(), ACCOUNT).unwrap(),
                &Secret::new(REFRESH_TOKEN),
            )
            .unwrap();
        let config = Config {
            format: 1,
            server: server.into(),
            user: ACCOUNT.into(),
            root: "save-relay".into(),
            device: "builder".into(),
        };
        let remote =
            service::open(&config, &creds, self.router.clone(), save_relay::stamp::now).unwrap();
        let dir = format!("game-files/{app}/{}", this_os());
        ensure_dir(&*remote, &dir).unwrap();
        remote
            .put(&format!("{dir}/manifest.json"), b"{}", &Precondition::Any)
            .unwrap();
    }
}

fn game_list() -> Value {
    envelope(save_relay_game_files_list())
}

#[test]
fn the_game_list_is_the_union_of_both_clouds() {
    let d = device("list", true);
    let empty = game_list();
    assert_eq!(empty["command"], "game-files-list", "{empty}");
    assert_eq!(
        empty["data"],
        json!({"games": [], "unreachable": [], "reauth_needed": []}),
        "{empty}"
    );
    d.publish("dropbox", "invented.one");
    d.publish("dropbox", "invented.two");
    d.publish("gdrive", "invented.two");
    let listed = game_list();
    assert_eq!(
        listed["data"],
        json!({
            "games": [
                {"app_id": "invented.one", "clouds": ["dropbox"]},
                {"app_id": "invented.two", "clouds": ["dropbox", "gdrive"]},
            ],
            "unreachable": [],
            "reauth_needed": [],
        }),
        "{listed}"
    );
}

#[test]
fn a_cloud_that_is_down_is_named_and_both_down_is_offline() {
    let d = device("list-down", true);
    d.publish("dropbox", "invented.one");
    d.router.drv_down.store(true, Ordering::SeqCst);
    let listed = game_list();
    assert_eq!(listed["data"]["unreachable"], json!(["gdrive"]), "{listed}");
    assert_eq!(listed["data"]["games"][0]["app_id"], "invented.one");
    d.router.dbx_down.store(true, Ordering::SeqCst);
    let offline = game_list();
    assert_eq!(offline["ok"], false, "{offline}");
    assert_eq!(offline["error"]["code"], "server_unreachable", "{offline}");
    assert_eq!(offline["error"]["class"], "retryable", "{offline}");
}

#[test]
fn a_rejected_sign_in_is_named_and_the_other_cloud_still_answers() {
    let d = device("list-revoked", true);
    d.publish("dropbox", "invented.one");
    d.router.drv.0.revoke();
    let listed = game_list();
    assert_eq!(
        listed["data"],
        json!({
            "games": [{"app_id": "invented.one", "clouds": ["dropbox"]}],
            "unreachable": [],
            "reauth_needed": ["gdrive"],
        }),
        "{listed}"
    );
    d.router.dbx.revoke();
    let out = game_list();
    assert_eq!(out["ok"], false, "{out}");
    assert_eq!(out["error"]["class"], "reauth_needed", "{out}");
}

#[test]
fn the_game_list_still_answers_after_save_sync_is_turned_off() {
    let d = device("list-off", true);
    d.publish("dropbox", "invented.one");
    d.publish("gdrive", "invented.two");
    let off = envelope(save_relay_sync_off());
    assert_eq!(off["ok"], true, "{off}");
    assert!(!d
        .secrets
        .lock()
        .unwrap()
        .contains_key(&format!("dropbox:{ACCOUNT}")));
    let listed = game_list();
    assert_eq!(
        listed["data"]["games"],
        json!([
            {"app_id": "invented.one", "clouds": ["dropbox"]},
            {"app_id": "invented.two", "clouds": ["gdrive"]},
        ]),
        "{listed}"
    );
}

#[test]
fn without_a_setup_the_game_list_says_not_set_up() {
    let d = device("list-none", false);
    d.secrets.lock().unwrap().clear();
    let out = game_list();
    assert_eq!(out["error"]["code"], "not_set_up", "{out}");
}

#[test]
fn a_token_rotated_while_listing_is_stored_in_the_account_it_came_from() {
    let d = device("list-rotate", false);
    assert_eq!(envelope(save_relay_sync_off())["ok"], true);
    let account = service::game_files_account(Service::Dropbox, ACCOUNT).unwrap();
    d.router.dbx_rotates.store(true, Ordering::SeqCst);
    let listed = game_list();
    assert_eq!(listed["ok"], true, "{listed}");
    let secrets = d.secrets.lock().unwrap();
    assert_eq!(secrets[&account], "rotated-dbx");
    assert!(!secrets.contains_key(&format!("dropbox:{ACCOUNT}")));
}

#[test]
fn tokens_rotated_while_listing_are_stored_for_both_synced_clouds() {
    let d = device("list-rotate-both", true);
    d.router.dbx_rotates.store(true, Ordering::SeqCst);
    d.router.drv_rotates.store(true, Ordering::SeqCst);
    let listed = game_list();
    assert_eq!(listed["ok"], true, "{listed}");
    let secrets = d.secrets.lock().unwrap();
    assert_eq!(secrets[&format!("dropbox:{ACCOUNT}")], "rotated-dbx");
    assert_eq!(secrets[&format!("gdrive:{ACCOUNT}")], "rotated-drv");
}
