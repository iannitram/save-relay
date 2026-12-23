//! The C functions driven from the host side against `MemoryRemote`: the envelopes of pulled,
//! pushed, conflict and offline; null and invalid input; and that a password reaches only the
//! app's credential callback.
#![cfg(feature = "ffi")]

use save_relay::api::{Action, Side, SyncData, SyncReport};
use save_relay::clients::ClientSet;
use save_relay::fake::{FakeDropbox, REFRESH_TOKEN, SIGN_IN_CODE};
use save_relay::ffi::*;
use save_relay::remote::MemoryRemote;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(feature = "http")]
mod support_gamefiles;
#[cfg(feature = "http")]
use support_gamefiles::RangeServer;

const MANIFEST: &str = r#"{"format":1,"id":"ffi-game","name":"FFI Game","saves":{},"saves_from":"launcher","include":["**/*"]}"#;
const PASSWORD: &str = "hunter2-app-password";

/// The app's side: a credential store in a map, and a record of the network calls.
#[derive(Default)]
struct App {
    secrets: HashMap<String, String>,
    set_calls: Vec<String>,
    requests: Vec<(String, String, String)>,
    http_status: Option<u16>,
    /// `cred_set` fails (a locked keychain, a full store) while this is set.
    refuse_sets: bool,
}

unsafe fn app<'a>(user_data: *mut c_void) -> std::sync::MutexGuard<'a, App> {
    (*(user_data as *const Mutex<App>)).lock().unwrap()
}

unsafe extern "C" fn cred_get(
    ud: *mut c_void,
    account: *const c_char,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    let state = app(ud);
    let account = CStr::from_ptr(account).to_str().unwrap();
    match state.secrets.get(account) {
        Some(secret) if secret.len() <= cap => {
            std::ptr::copy_nonoverlapping(secret.as_ptr(), buf, secret.len());
            *len = secret.len();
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
    let mut state = app(ud);
    if state.refuse_sets {
        return 2;
    }
    let account = CStr::from_ptr(account).to_str().unwrap().to_string();
    state.set_calls.push(account.clone());
    state.secrets.insert(
        account,
        CStr::from_ptr(secret).to_str().unwrap().to_string(),
    );
    0
}

unsafe extern "C" fn cred_delete(ud: *mut c_void, account: *const c_char) -> c_int {
    app(ud)
        .secrets
        .remove(CStr::from_ptr(account).to_str().unwrap());
    0
}

unsafe extern "C" fn http(
    ud: *mut c_void,
    request: *const SaveRelayHttpRequest,
    sink: *mut SaveRelayHttpSink,
) -> c_int {
    // Invalid callback answers must be refused, without populating the response sink.
    let invalid_headers = [0xffu8, 0];
    assert_eq!(
        save_relay_http_respond(
            sink,
            200,
            invalid_headers.as_ptr().cast(),
            std::ptr::null(),
            0
        ),
        1
    );
    assert_eq!(
        save_relay_http_respond(sink, 200, std::ptr::null(), std::ptr::null(), 1),
        1
    );
    assert_eq!(
        save_relay_http_respond(
            std::ptr::null_mut(),
            200,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ),
        1
    );
    let mut state = app(ud);
    let request = &*request;
    state.requests.push((
        CStr::from_ptr(request.method).to_str().unwrap().to_string(),
        CStr::from_ptr(request.url).to_str().unwrap().to_string(),
        CStr::from_ptr(request.headers)
            .to_str()
            .unwrap()
            .to_string(),
    ));
    match state.http_status {
        Some(status) => save_relay_http_respond(
            sink,
            status,
            c"Content-Type: text/plain\n".as_ptr(),
            std::ptr::null(),
            0,
        ),
        None => 7,
    }
}

/// One device: its folders and its app state. `state` is leaked on purpose (the callbacks hold
/// its address for the rest of the test process).
struct Device {
    root: PathBuf,
    state: &'static Mutex<App>,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Device {
    fn new(name: &str) -> Device {
        let root = std::env::temp_dir().join(format!("sr-ffi-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for sub in ["home", "data", "config", "saves"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        Device {
            root,
            state: Box::leak(Box::new(Mutex::new(App::default()))),
        }
    }

    fn saves(&self) -> PathBuf {
        self.root.join("saves")
    }

    /// Make this device the one the C functions act for.
    fn init(&self, remote: Option<Arc<MemoryRemote>>) -> Value {
        self.init_with(remote, None)
    }

    /// `init`, with the core's requests going through `transport` instead of the `http`
    /// callback (a fake service transport for the sign-in test).
    fn init_with(
        &self,
        remote: Option<Arc<MemoryRemote>>,
        transport: Option<Arc<dyn save_relay::http::Transport + Send + Sync>>,
    ) -> Value {
        let path = |sub: &str| CString::new(self.root.join(sub).to_str().unwrap()).unwrap();
        let (home, data, config) = (path("home"), path("data"), path("config"));
        let host = SaveRelayHost {
            user_data: self.state as *const Mutex<App> as *mut c_void,
            home: home.as_ptr(),
            data: data.as_ptr(),
            config: config.as_ptr(),
            documents: std::ptr::null(),
            cred_get: Some(cred_get),
            cred_set: Some(cred_set),
            cred_delete: Some(cred_delete),
            http: Some(http),
        };
        match (remote, transport) {
            (Some(remote), transport) => serde_json::from_str(&unsafe {
                init_with_net(&host, Some(remote), transport, ClientSet::shipped())
            })
            .unwrap(),
            // Never the real `save_relay_init` here: it installs one host for every thread, and
            // these tests run at once (`tests/ffi_reinit.rs` covers it).
            (None, transport) => serde_json::from_str(&unsafe {
                init_with_net(&host, None, transport, ClientSet::shipped())
            })
            .unwrap(),
        }
    }
}

impl Device {
    /// `init` with any remote (a slow one for the bounded push).
    fn init_remote(&self, remote: Arc<dyn save_relay::remote::Remote + Send + Sync>) -> Value {
        let path = |sub: &str| CString::new(self.root.join(sub).to_str().unwrap()).unwrap();
        let (home, data, config) = (path("home"), path("data"), path("config"));
        let host = SaveRelayHost {
            user_data: self.state as *const Mutex<App> as *mut c_void,
            home: home.as_ptr(),
            data: data.as_ptr(),
            config: config.as_ptr(),
            documents: std::ptr::null(),
            cred_get: Some(cred_get),
            cred_set: Some(cred_set),
            cred_delete: Some(cred_delete),
            http: Some(http),
        };
        serde_json::from_str(&unsafe {
            init_with_net(&host, Some(remote), None, ClientSet::shipped())
        })
        .unwrap()
    }
}

/// A `MemoryRemote` whose `put` blocks on a condvar while armed (until `release()` is called)
/// and can optionally fail with `AuthFailed`, for deterministic bounded-push tests.
struct BlockingRemote {
    inner: Arc<MemoryRemote>,
    gate: Mutex<Gate>,
    changed: std::sync::Condvar,
    fail_put: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Gate {
    armed: bool,
    blocked: bool,
    released: bool,
}

impl BlockingRemote {
    fn new(inner: Arc<MemoryRemote>) -> Self {
        Self {
            inner,
            gate: Mutex::new(Gate::default()),
            changed: std::sync::Condvar::new(),
            fail_put: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.armed = true;
        gate.blocked = false;
        gate.released = false;
        self.changed.notify_all();
    }

    fn wait_until_blocked(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !gate.blocked {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "worker never reached remote put");
            let (next, _) = self.changed.wait_timeout(gate, remaining).unwrap();
            gate = next;
        }
    }

    fn release(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        gate.armed = false;
        gate.released = true;
        self.changed.notify_all();
    }
}

/// Ensures a blocked worker thread is always released even if a test assertion panics.
struct ReleaseOnDrop(Arc<BlockingRemote>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl save_relay::remote::Remote for BlockingRemote {
    fn list(&self, dir: &str) -> save_relay::error::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::error::Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(
        &self,
        path: &str,
        bytes: &[u8],
        pre: &save_relay::remote::Precondition,
    ) -> save_relay::error::Result<String> {
        {
            let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
            if gate.armed && !gate.released {
                gate.blocked = true;
                self.changed.notify_all();
                while gate.armed && !gate.released {
                    gate = self.changed.wait(gate).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        if self.fail_put.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(save_relay::Error::AuthFailed);
        }
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::error::Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::error::Result<()> {
        self.inner.delete(path)
    }
}

/// Read, parse and free a returned string.
fn envelope(pointer: *mut c_char) -> Value {
    assert!(!pointer.is_null());
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { save_relay_free(pointer) };
    assert!(!text.contains('\n'), "one line only: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn setup(device: &str) -> Value {
    envelope(unsafe {
        save_relay_setup(
            c("https://nc.example.org").as_ptr(),
            c("me").as_ptr(),
            c(PASSWORD).as_ptr(),
            c(device).as_ptr(),
            std::ptr::null(),
        )
    })
}

type GameCall = unsafe extern "C" fn(*const c_char, *const c_char, *const c_char) -> *mut c_char;

fn call(f: GameCall, dir: &Path, resolve: Option<&str>) -> Value {
    let resolve = resolve.map(c);
    envelope(unsafe {
        f(
            c(MANIFEST).as_ptr(),
            c(dir.to_str().unwrap()).as_ptr(),
            resolve.as_ref().map_or(std::ptr::null(), |r| r.as_ptr()),
        )
    })
}

fn pull(dir: &Path, resolve: Option<&str>) -> Value {
    call(save_relay_pull, dir, resolve)
}

fn push(dir: &Path, resolve: Option<&str>) -> Value {
    call(save_relay_push, dir, resolve)
}

fn checkpoint(dir: &Path, resolve: Option<&str>) -> Value {
    call(save_relay_checkpoint, dir, resolve)
}

fn action(envelope: &Value) -> &str {
    assert_eq!(envelope["ok"], true, "{envelope}");
    envelope["data"]["action"].as_str().unwrap()
}

/// The C functions share one host, so the tests take turns.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn pulled_pushed_conflict_and_offline_envelopes() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let server = Arc::new(MemoryRemote::new());
    let phone = Device::new("phone");
    let tablet = Device::new("tablet");

    assert_eq!(phone.init(Some(server.clone()))["ok"], true);
    let done = setup("phone");
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["command"], "setup");
    assert_eq!(done["data"]["credential_store"], "host-app");
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter one").unwrap();
    let status = envelope(unsafe {
        save_relay_status(
            c(MANIFEST).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
        )
    });
    assert_eq!(status["command"], "status");
    assert_eq!(status["data"]["would"], "push");

    // pushed
    let pushed = push(&phone.saves(), None);
    assert_eq!(pushed["command"], "push");
    assert_eq!(action(&pushed), "pushed");
    assert_eq!(pushed["data"]["counts"]["uploaded"], 1);

    // pulled, on a second device
    tablet.init(Some(server.clone()));
    assert_eq!(setup("tablet")["ok"], true);
    let pulled = pull(&tablet.saves(), None);
    assert_eq!(pulled["command"], "pull");
    assert_eq!(action(&pulled), "pulled");
    assert_eq!(
        std::fs::read(tablet.saves().join("slot1.sav")).unwrap(),
        b"chapter one"
    );

    // both change: the second to push meets a conflict, then resolves it
    std::fs::write(tablet.saves().join("slot1.sav"), b"tablet edit").unwrap();
    assert_eq!(action(&push(&tablet.saves(), None)), "pushed");
    phone.init(Some(server.clone()));
    std::fs::write(phone.saves().join("slot1.sav"), b"phone edit").unwrap();
    let conflict = push(&phone.saves(), None);
    assert_eq!(action(&conflict), "conflict");
    assert_eq!(
        std::fs::read(phone.saves().join("slot1.sav")).unwrap(),
        b"phone edit"
    );
    let resolved = push(&phone.saves(), Some("keep-server"));
    assert_eq!(action(&resolved), "pulled");
    assert_eq!(
        std::fs::read(phone.saves().join("slot1.sav")).unwrap(),
        b"tablet edit"
    );

    // offline: a pull still answers ok so the game can start; a push is deferred
    server.set_reachable(false);
    let offline = pull(&phone.saves(), None);
    assert_eq!(action(&offline), "offline");
    std::fs::write(phone.saves().join("slot1.sav"), b"offline play").unwrap();
    assert_eq!(action(&push(&phone.saves(), None)), "deferred");
    server.set_reachable(true);

    // no password anywhere but the app's credential callback
    for device in [&phone, &tablet] {
        let state = device.state.lock().unwrap();
        assert!(!state.set_calls.is_empty());
        assert_eq!(state.secrets.len(), 1);
        assert_eq!(state.secrets.values().next().unwrap(), PASSWORD);
        let mut files = Vec::new();
        files_under(&device.root, &mut files);
        for file in files {
            let bytes = std::fs::read(&file).unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains(PASSWORD),
                "password found in {}",
                file.display()
            );
        }
    }
    for envelope in [&done, &pushed, &pulled, &conflict, &offline] {
        assert!(!envelope.to_string().contains(PASSWORD));
    }
}

#[test]
fn null_and_invalid_input_give_error_envelopes() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let device = Device::new("bad-input");
    device.init(Some(Arc::new(MemoryRemote::new())));
    let dir = c(device.saves().to_str().unwrap());
    let invalid = CString::new(vec![0xff, 0xfe]).unwrap();
    let null = std::ptr::null();

    let nulls = [
        envelope(unsafe { save_relay_pull(null, dir.as_ptr(), null) }),
        envelope(unsafe { save_relay_push(c(MANIFEST).as_ptr(), null, null) }),
        envelope(unsafe { save_relay_status(null, null) }),
        envelope(unsafe { save_relay_setup(null, null, null, null, null) }),
        envelope(unsafe { save_relay_init(std::ptr::null()) }),
    ];
    for result in &nulls {
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["error"]["code"], "usage", "{result}");
    }
    let bad_utf8 = envelope(unsafe { save_relay_pull(invalid.as_ptr(), dir.as_ptr(), null) });
    assert_eq!(bad_utf8["error"]["code"], "usage");
    let bad_dir =
        envelope(unsafe { save_relay_push(c(MANIFEST).as_ptr(), invalid.as_ptr(), null) });
    assert_eq!(bad_dir["error"]["code"], "usage");
    let bad_manifest = envelope(unsafe { save_relay_pull(c("{").as_ptr(), dir.as_ptr(), null) });
    assert_eq!(bad_manifest["error"]["code"], "manifest_invalid");
    let bad_resolve = pull(&device.saves(), Some("keep-both"));
    assert_eq!(bad_resolve["ok"], false);
    unsafe { save_relay_free(std::ptr::null_mut()) };
}

#[test]
fn the_network_goes_through_the_apps_http_callback() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let device = Device::new("http");
    assert_eq!(device.init(None)["ok"], true);

    // a refused login: the request reached the app with its method, URL and headers, and
    // nothing was stored
    device.state.lock().unwrap().http_status = Some(401);
    let refused = setup("phone");
    assert_eq!(refused["error"]["code"], "auth_failed", "{refused}");
    {
        let state = device.state.lock().unwrap();
        let (method, url, headers) = state.requests.first().expect("a request");
        assert_eq!(method, "PROPFIND");
        assert!(url.starts_with("https://nc.example.org/"), "{url}");
        assert!(headers.contains("Authorization: Basic "), "{headers}");
        assert!(state.set_calls.is_empty());
    }

    // a failed network call is an unreachable server
    device.state.lock().unwrap().http_status = None;
    let down = setup("phone");
    assert_eq!(down["error"]["code"], "server_unreachable", "{down}");
}

fn start_dropbox_sign_in() -> Value {
    envelope(unsafe {
        save_relay_sign_in_start(
            c("dropbox").as_ptr(),
            c("saverelay://oauth").as_ptr(),
            c("phone").as_ptr(),
            std::ptr::null(),
        )
    })
}

/// The `state` a sign-in URL carries.
fn state_of(url: &str) -> String {
    url.split("state=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("a state in the sign-in URL")
        .to_string()
}

#[test]
fn platform_sign_in_takes_the_apps_browser_session_and_stores_the_token_only_there() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Arc::new(FakeDropbox::new());
    let device = Device::new("platform-sign-in");
    assert_eq!(
        device.init_with(Some(Arc::new(MemoryRemote::new())), Some(fake.clone()))["ok"],
        true
    );

    // The app opens data.url in its browser session; it carries the same PKCE parts as the
    // desktop sign-in and the app's own redirect URI.
    let started = start_dropbox_sign_in();
    assert_eq!(started["ok"], true, "{started}");
    assert_eq!(started["command"], "setup");
    assert_eq!(started["data"]["service"], "dropbox");
    assert!(started["data"]["code"].is_null(), "{started}");
    let url = started["data"]["url"].as_str().unwrap();
    assert!(
        url.starts_with("https://www.dropbox.com/oauth2/authorize?"),
        "{url}"
    );
    assert!(url.contains("code_challenge_method=S256"), "{url}");
    assert!(
        url.contains("redirect_uri=saverelay%3A%2F%2Foauth"),
        "{url}"
    );
    assert!(url.contains("token_access_type=offline"), "{url}");

    // A redirect for another sign-in is refused before any network call, and uses it up.
    let wrong = envelope(unsafe {
        save_relay_sign_in_finish(
            c("saverelay://oauth?code=fake-sign-in-code&state=another-sign-in").as_ptr(),
        )
    });
    assert_eq!(wrong["ok"], false, "{wrong}");
    assert_eq!(wrong["error"]["code"], "sign_in_failed", "{wrong}");
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());

    // Start again; the app hands back the redirect it received.
    let started = start_dropbox_sign_in();
    let state = state_of(started["data"]["url"].as_str().unwrap());
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={state}");
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");
    assert_eq!(finished["command"], "setup");
    assert_eq!(finished["data"]["service"], "dropbox");
    assert_eq!(finished["data"]["user"], "fake@example.com");
    assert_eq!(finished["data"]["device"], "phone");

    // The refresh token is only in the app's credential callback, never in a file or envelope.
    {
        let state = device.state.lock().unwrap();
        assert_eq!(
            state
                .secrets
                .values()
                .filter(|value| value.as_str() == REFRESH_TOKEN)
                .count(),
            1,
            "{:?}",
            state.secrets.keys().collect::<Vec<_>>()
        );
        assert!(!state
            .secrets
            .values()
            .any(|value| value.contains(SIGN_IN_CODE)));
    }
    let mut files = Vec::new();
    files_under(&device.root, &mut files);
    for file in files {
        let bytes = std::fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(REFRESH_TOKEN) && !text.contains(SIGN_IN_CODE),
            "a sign-in secret is in {}",
            file.display()
        );
    }
    assert!(!started.to_string().contains(REFRESH_TOKEN));
    assert!(!finished.to_string().contains(REFRESH_TOKEN));

    // A second finish has no waiting sign-in.
    let again = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(again["error"]["code"], "sign_in_failed", "{again}");
}

struct FailThenDelegate {
    remaining_failures: std::sync::atomic::AtomicUsize,
    inner: Arc<FakeDropbox>,
}

impl save_relay::http::Transport for FailThenDelegate {
    fn send(
        &self,
        request: &save_relay::http::Request,
    ) -> save_relay::Result<save_relay::http::Response> {
        let prev = self
            .remaining_failures
            .load(std::sync::atomic::Ordering::SeqCst);
        if prev > 0 {
            self.remaining_failures
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(save_relay::Error::Unreachable(
                "the app's network call failed".into(),
            ));
        }
        self.inner.send(request)
    }
}

#[test]
fn platform_sign_in_finish_keeps_pending_state_on_unreachable_for_foreground_retry() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Arc::new(FakeDropbox::new());
    let transport = Arc::new(FailThenDelegate {
        remaining_failures: std::sync::atomic::AtomicUsize::new(1),
        inner: fake.clone(),
    });
    let device = Device::new("platform-sign-in-retry");
    assert_eq!(
        device.init_with(Some(Arc::new(MemoryRemote::new())), Some(transport))["ok"],
        true
    );

    let started = start_dropbox_sign_in();
    assert_eq!(started["ok"], true, "{started}");
    let state = state_of(started["data"]["url"].as_str().unwrap());
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={state}");

    // First attempt fails (e.g. Android 15 APP_BACKGROUND DNS block before returning to foreground).
    let blocked = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert_eq!(blocked["error"]["code"], "server_unreachable", "{blocked}");

    // Pending sign-in is preserved: retrying with the same redirect once back in the foreground succeeds.
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");
    assert_eq!(finished["data"]["service"], "dropbox");
    assert_eq!(finished["data"]["user"], "fake@example.com");
}

#[test]
fn slot_suffixed_manifests_keep_ffi_slots_separate() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let remote = Arc::new(MemoryRemote::new());
    let source = Device::new("ffi-slots-source");
    let target = Device::new("ffi-slots-target");
    assert_eq!(source.init(Some(remote.clone()))["ok"], true);
    assert_eq!(setup("source")["ok"], true);
    for slot in 1..=2 {
        let dir = source.root.join(format!("slot-{slot}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("progress.sav"), format!("progress {slot}")).unwrap();
        let manifest = c(&MANIFEST.replace("ffi-game", &format!("ffi-game-slot-{slot}")));
        let path = c(dir.to_str().unwrap());
        let status = envelope(unsafe { save_relay_status(manifest.as_ptr(), path.as_ptr()) });
        assert_eq!(status["ok"], true, "{status}");
        assert_eq!(status["data"]["game"], format!("ffi-game-slot-{slot}"));
        let pushed = envelope(unsafe {
            save_relay_push(manifest.as_ptr(), path.as_ptr(), std::ptr::null())
        });
        assert_eq!(pushed["ok"], true, "{pushed}");
        assert_eq!(pushed["data"]["game"], format!("ffi-game-slot-{slot}"));
        assert_eq!(pushed["data"]["action"], "pushed");
    }
    assert_eq!(target.init(Some(remote))["ok"], true);
    assert_eq!(setup("target")["ok"], true);
    for slot in 1..=2 {
        let dir = target.root.join(format!("slot-{slot}"));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = c(&MANIFEST.replace("ffi-game", &format!("ffi-game-slot-{slot}")));
        let path = c(dir.to_str().unwrap());
        let pulled = envelope(unsafe {
            save_relay_pull(manifest.as_ptr(), path.as_ptr(), std::ptr::null())
        });
        assert_eq!(pulled["ok"], true, "{pulled}");
        assert_eq!(pulled["data"]["game"], format!("ffi-game-slot-{slot}"));
        assert_eq!(pulled["data"]["action"], "pulled");
        assert_eq!(
            std::fs::read_to_string(dir.join("progress.sav")).unwrap(),
            format!("progress {slot}")
        );
    }
}

/// What a rotating service's refresh tokens start with; the `n`th one it hands out ends `-<n>`.
const ROTATED: &str = "fake-rotated-refresh-token";

/// `FakeDropbox`, except that every token refresh also rotates the refresh token, as a service
/// may, and a rotated token is accepted in place of `REFRESH_TOKEN`.
struct Rotating {
    fake: Arc<FakeDropbox>,
    issued: std::sync::atomic::AtomicUsize,
}

impl save_relay::http::Transport for Rotating {
    fn send(
        &self,
        request: &save_relay::http::Request,
    ) -> save_relay::Result<save_relay::http::Response> {
        let form = String::from_utf8_lossy(&request.body).into_owned();
        let refresh =
            request.url.ends_with("/oauth2/token") && form.contains("grant_type=refresh_token");
        if !refresh {
            return self.fake.send(request);
        }
        // The fake knows only REFRESH_TOKEN: hand it that for any token this service rotated.
        let mut accepted = request.clone();
        accepted.body = form
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some(("refresh_token", value)) if value.starts_with(ROTATED) => {
                    format!("refresh_token={REFRESH_TOKEN}")
                }
                _ => pair.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&")
            .into_bytes();
        let response = self.fake.send(&accepted)?;
        if response.status != 200 {
            return Ok(response);
        }
        let n = self
            .issued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let mut answer: Value = serde_json::from_slice(&response.body).unwrap();
        answer["refresh_token"] = Value::from(format!("{ROTATED}-{n}"));
        Ok(save_relay::http::Response::new(200, answer.to_string()))
    }
}

/// K8: a refresh token the service rotates goes to the app's `cred_set` when it is issued, and a
/// `cred_set` that fails reaches the app as error code `token_not_stored` (exit group 4, class
/// `fatal`) in the envelope, for sync and game files alike, with the token in neither.
#[test]
fn a_rotated_token_the_app_cannot_store_is_reported_as_token_not_stored() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let fake = Arc::new(FakeDropbox::new());
    let device = Device::new("rotation");
    let rotating = Arc::new(Rotating {
        fake: fake.clone(),
        issued: std::sync::atomic::AtomicUsize::new(0),
    });
    assert_eq!(
        device.init_with(Some(Arc::new(MemoryRemote::new())), Some(rotating.clone()))["ok"],
        true
    );
    let started = start_dropbox_sign_in();
    let state = state_of(started["data"]["url"].as_str().unwrap());
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={state}");
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");
    let account = "dropbox:fake@example.com";
    let held = |device: &Device| device.state.lock().unwrap().secrets.get(account).cloned();
    let issued = || rotating.issued.load(std::sync::atomic::Ordering::SeqCst);
    // The sign-in's own refresh may already have rotated it; that newest token is stored.
    let signed_in = held(&device).expect("the sign-in stored a refresh token");
    let latest = |n: usize| {
        if n == 0 {
            REFRESH_TOKEN.to_string()
        } else {
            format!("{ROTATED}-{n}")
        }
    };
    assert_eq!(signed_in, latest(issued()));

    // The app's store fails: the pull refreshes, the service rotates, and the call stops.
    device.state.lock().unwrap().refuse_sets = true;
    let before = issued();
    let refused = pull(&device.saves(), None);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "token_not_stored", "{refused}");
    assert!(issued() > before, "the service rotated the token");
    assert!(!refused.to_string().contains(ROTATED), "{refused}");
    assert_eq!(held(&device), Some(signed_in.clone()));

    // The game-file calls used to drop this failure silently.
    let dir = device.root.join("game-files");
    let (dest, state_dir) = (dir.join("dest"), dir.join("state"));
    let before = issued();
    let plan = envelope(unsafe {
        save_relay_game_files_plan(
            c("rotation-app").as_ptr(),
            c(dest.to_str().unwrap()).as_ptr(),
            c(state_dir.to_str().unwrap()).as_ptr(),
        )
    });
    assert_eq!(plan["ok"], false, "{plan}");
    assert_eq!(plan["error"]["code"], "token_not_stored", "{plan}");
    assert_eq!(plan["error"]["class"], "fatal", "{plan}");
    assert!(issued() > before, "the service rotated the token");
    assert!(!plan.to_string().contains(ROTATED), "{plan}");
    assert_eq!(held(&device), Some(signed_in.clone()));

    // The store works again: the next call stores the rotated token as soon as it is issued.
    device.state.lock().unwrap().refuse_sets = false;
    let pulled = pull(&device.saves(), None);
    assert_eq!(pulled["ok"], true, "{pulled}");
    assert_eq!(held(&device), Some(latest(issued())));
    assert_ne!(held(&device), Some(signed_in));
    assert!(!pulled.to_string().contains(ROTATED), "{pulled}");
}

/// Owner ruling 2026-12-05 (#364): the checkpoint of an app going to the background uploads but
/// keeps the open-elsewhere mark; the push of the real quit clears it.
#[test]
fn a_checkpoint_keeps_the_mark_and_the_push_clears_it() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let server = Arc::new(MemoryRemote::new());
    let phone = Device::new("phone-checkpoint");
    let playing = save_relay::layout::Layout::new("save-relay")
        .unwrap()
        .playing_path("ffi-game");

    assert_eq!(phone.init(Some(server.clone()))["ok"], true);
    assert_eq!(setup("phone")["ok"], true);
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter one").unwrap();
    assert_eq!(action(&pull(&phone.saves(), None)), "pushed");
    let mark = server.read(&playing);
    assert!(mark.is_some(), "the launch writes the mark");

    std::fs::write(phone.saves().join("slot1.sav"), b"chapter two").unwrap();
    let saved = checkpoint(&phone.saves(), None);
    assert_eq!(saved["command"], "push");
    assert_eq!(action(&saved), "pushed");
    assert_eq!(server.read(&playing), mark, "the checkpoint keeps the mark");

    assert_eq!(action(&push(&phone.saves(), None)), "noop");
    assert_eq!(server.read(&playing), None, "the quit clears it");

    let bad = checkpoint(&phone.saves(), Some("keep-both"));
    assert_eq!(bad["ok"], false, "{bad}");
}

/// A `MemoryRemote` that fails writes to a game's `playing.json` while `fail_marks` is set, as a
/// checkpoint's write-back may fail (#504).
struct FailMarkWrites {
    inner: Arc<MemoryRemote>,
    fail_marks: std::sync::atomic::AtomicBool,
}

impl FailMarkWrites {
    fn new(inner: Arc<MemoryRemote>) -> Self {
        Self {
            inner,
            fail_marks: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn set_failing(&self, failing: bool) {
        self.fail_marks
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }
}

impl save_relay::remote::Remote for FailMarkWrites {
    fn list(&self, dir: &str) -> save_relay::error::Result<Vec<save_relay::remote::RemoteEntry>> {
        self.inner.list(dir)
    }
    fn get(&self, path: &str) -> save_relay::error::Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(
        &self,
        path: &str,
        bytes: &[u8],
        pre: &save_relay::remote::Precondition,
    ) -> save_relay::error::Result<String> {
        if self.fail_marks.load(std::sync::atomic::Ordering::SeqCst)
            && path.ends_with("/playing.json")
        {
            return Err(save_relay::Error::Unreachable("mark write failed".into()));
        }
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::error::Result<()> {
        self.inner.mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::error::Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::error::Result<()> {
        self.inner.delete(path)
    }
}

/// #504: a checkpoint whose mark write-back fails sets `mark_waiting` in status; the app's
/// `save_relay_remark` on resume writes the mark and clears the flag, and answers `nothing_to_do`
/// when nothing waits.
#[test]
fn a_checkpoint_that_cannot_write_the_mark_is_remarked_and_cleared() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let memory = Arc::new(MemoryRemote::new());
    let server = Arc::new(FailMarkWrites::new(memory.clone()));
    let phone = Device::new("phone-remark");
    let playing = save_relay::layout::Layout::new("save-relay")
        .unwrap()
        .playing_path("ffi-game");

    assert_eq!(phone.init_remote(server.clone())["ok"], true);
    assert_eq!(setup("phone")["ok"], true);

    // A quit push of the first revision leaves no mark (only a launch writes one).
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter one").unwrap();
    assert_eq!(action(&push(&phone.saves(), None)), "pushed");
    assert!(
        memory.read(&playing).is_none(),
        "a quit push clears the mark"
    );

    // The checkpoint uploads but cannot write the mark back; status reports it as waiting.
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter two").unwrap();
    server.set_failing(true);
    let saved = checkpoint(&phone.saves(), None);
    assert_eq!(saved["command"], "push");
    assert_eq!(action(&saved), "pushed");
    assert!(
        memory.read(&playing).is_none(),
        "the failed write left no mark"
    );
    let status = envelope(unsafe {
        save_relay_status(
            c(MANIFEST).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
        )
    });
    assert_eq!(status["data"]["mark_waiting"], true, "{status}");

    // A remark while writes still fail reports the failure and keeps mark_waiting set.
    let failed = envelope(unsafe { save_relay_remark(c("ffi-game").as_ptr()) });
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["command"], "remark", "{failed}");
    assert_eq!(failed["error"]["code"], "server_unreachable", "{failed}");
    let still_waiting = envelope(unsafe {
        save_relay_status(
            c(MANIFEST).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
        )
    });
    assert_eq!(
        still_waiting["data"]["mark_waiting"], true,
        "{still_waiting}"
    );

    // On resume, remark writes the mark and clears the flag.
    server.set_failing(false);
    let remarked = envelope(unsafe { save_relay_remark(c("ffi-game").as_ptr()) });
    assert_eq!(remarked["ok"], true, "{remarked}");
    assert_eq!(remarked["command"], "remark", "{remarked}");
    assert_eq!(remarked["data"]["outcome"], "kept", "{remarked}");
    assert!(memory.read(&playing).is_some(), "remark writes the mark");
    let status = envelope(unsafe {
        save_relay_status(
            c(MANIFEST).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
        )
    });
    assert_eq!(status["data"]["mark_waiting"], false, "{status}");

    // Nothing waits now: nothing to do, and no server is touched.
    let again = envelope(unsafe { save_relay_remark(c("ffi-game").as_ptr()) });
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["command"], "remark", "{again}");
    assert_eq!(again["data"]["outcome"], "nothing_to_do", "{again}");
}

fn push_bounded(dir: &Path, timeout_ms: u32) -> Value {
    envelope(unsafe {
        save_relay_push_bounded(
            c(MANIFEST).as_ptr(),
            c(dir.to_str().unwrap()).as_ptr(),
            std::ptr::null(),
            timeout_ms,
        )
    })
}

fn push_waiting(dir: &Path) -> bool {
    let status = envelope(unsafe {
        save_relay_status(c(MANIFEST).as_ptr(), c(dir.to_str().unwrap()).as_ptr())
    });
    assert_eq!(status["ok"], true, "{status}");
    status["data"]["push_waiting"].as_bool().unwrap()
}

/// Wait until the late bounded-push worker has both lowered `push_waiting` and released
/// `FINAL_PUSH`, then return the follow-up `done` envelope.
fn wait_for_final_push_to_finish(dir: &Path) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if !push_waiting(dir) {
            let reply = push_bounded(dir, 10_000);
            if reply["ok"] == true && reply["data"]["state"] == "done" {
                return reply;
            }
            assert_eq!(
                reply["data"]["state"], "taken",
                "expected done or taken while waiting for FINAL_PUSH release: {reply}"
            );
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the late push never finished"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// #365: the bounded final push answers `done` (with the push's report) in time, `late` when it
/// is not done in time (leaving `push_waiting` up until it finishes), and `taken` when another
/// final push already owns `FINAL_PUSH`.
#[test]
fn the_bounded_final_push_answers_in_time_or_leaves_the_push_waiting() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let memory = Arc::new(MemoryRemote::new());
    let server = Arc::new(BlockingRemote::new(memory.clone()));
    let _release = ReleaseOnDrop(server.clone());
    let phone = Device::new("phone-bounded");
    assert_eq!(phone.init_remote(server.clone())["ok"], true);
    assert_eq!(setup("phone")["ok"], true);

    assert_eq!(push_bounded(&phone.saves(), 0)["error"]["code"], "usage");

    std::fs::write(phone.saves().join("slot1.sav"), b"chapter one").unwrap();
    let done = push_bounded(&phone.saves(), 10_000);
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["command"], "push");
    assert_eq!(done["data"]["state"], "done", "{done}");
    assert_eq!(action(&done), "pushed");
    assert!(!push_waiting(&phone.saves()));

    // Upload blocks until released: a 25 ms bound deterministically runs out.
    server.arm();
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter two").unwrap();
    let late = push_bounded(&phone.saves(), 25);
    assert_eq!(late["ok"], true, "{late}");
    assert_eq!(late["command"], "push");
    assert_eq!(late["data"]["state"], "late", "{late}");
    assert!(push_waiting(&phone.saves()), "the flag is up while it runs");
    server.wait_until_blocked();
    let second = push_bounded(&phone.saves(), 10_000);
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["command"], "push");
    assert_eq!(second["data"]["state"], "taken", "{second}");

    // The late push goes on and finishes; wait for both push_waiting and FINAL_PUSH to clear.
    server.release();
    let again = wait_for_final_push_to_finish(&phone.saves());
    assert_eq!(again["data"]["state"], "done", "{again}");
    assert_eq!(action(&again), "noop");
    assert!(!push_waiting(&phone.saves()));
}

/// Review fix (#365): the push-waiting flag is raised before the worker is spawned (so a 1 ms
/// timeout still leaves it on disk), a concurrent `taken` call never overwrites the staged
/// manifest, and an invalid `resolve` fails with `usage` without raising the flag.
#[test]
fn a_bounded_push_raises_waiting_before_timeout_and_concurrent_calls_do_not_clobber_manifest() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let memory = Arc::new(MemoryRemote::new());
    let server = Arc::new(BlockingRemote::new(memory.clone()));
    let _release = ReleaseOnDrop(server.clone());
    server.arm();
    let phone = Device::new("phone-bounded-race");
    assert_eq!(phone.init_remote(server.clone())["ok"], true);
    assert_eq!(setup("phone")["ok"], true);

    // Invalid `--resolve` is rejected before touching disk or raising push_waiting.
    let bad_resolve = envelope(unsafe {
        save_relay_push_bounded(
            c(MANIFEST).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
            c("keep-both").as_ptr(),
            10_000,
        )
    });
    assert_eq!(bad_resolve["error"]["code"], "usage", "{bad_resolve}");
    assert!(!push_waiting(&phone.saves()));

    // A 1 ms timeout returns before the worker can finish (or even start) its push, yet the
    // push-waiting flag is already durably on disk.
    std::fs::write(phone.saves().join("slot1.sav"), b"chapter one").unwrap();
    let late = push_bounded(&phone.saves(), 1);
    assert_eq!(late["ok"], true, "{late}");
    assert_eq!(late["data"]["state"], "late", "{late}");
    assert!(
        push_waiting(&phone.saves()),
        "push_waiting must already be written before a short timeout returns"
    );

    // A concurrent call with a different manifest for the same game id answers `taken` without
    // overwriting the staged manifest that the running worker reads.
    let staged = phone
        .root
        .join("data")
        .join("save-relay")
        .join("ffi")
        .join("ffi-game.manifest.json");
    let modified = r#"{"format":1,"id":"ffi-game","name":"Modified Name","saves":{},"saves_from":"launcher","include":["**/*"]}"#;
    let concurrent = envelope(unsafe {
        save_relay_push_bounded(
            c(modified).as_ptr(),
            c(phone.saves().to_str().unwrap()).as_ptr(),
            std::ptr::null(),
            50,
        )
    });
    assert_eq!(concurrent["ok"], true, "{concurrent}");
    assert_eq!(concurrent["data"]["state"], "taken", "{concurrent}");
    assert_eq!(std::fs::read_to_string(&staged).unwrap(), MANIFEST);

    // Let the running worker finish cleanly before releasing `ONE_AT_A_TIME`.
    server.release();
    let done = wait_for_final_push_to_finish(&phone.saves());
    assert_eq!(done["data"]["state"], "done", "{done}");
    assert_eq!(action(&done), "noop");
}

/// #365 ruling: deterministic coverage of `done` (full SyncReport + state), `late` (upload
/// blocked until released), `taken` (immediate answer while FINAL_PUSH is held), and inner push
/// failures within the bound keeping the normal `push` error envelope (without `error.class`).
#[test]
fn bounded_push_reports_done_late_taken_and_inner_push_errors() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let memory = Arc::new(MemoryRemote::new());
    let server = Arc::new(BlockingRemote::new(memory.clone()));
    let _release = ReleaseOnDrop(server.clone());

    // Inner push failure before setup keeps the normal push error envelope (no error.class) and
    // releases FINAL_PUSH.
    let unconfigured = Device::new("phone-bounded-unconfigured");
    assert_eq!(unconfigured.init_remote(server.clone())["ok"], true);
    let not_set_up = push_bounded(&unconfigured.saves(), 10_000);
    assert_eq!(not_set_up["ok"], false, "{not_set_up}");
    assert_eq!(not_set_up["command"], "push");
    assert_eq!(not_set_up["error"]["code"], "not_set_up");
    assert!(
        not_set_up["error"].get("class").is_none(),
        "push errors must not emit error.class: {not_set_up}"
    );

    // Configured device: `done` carries every SyncReport field plus `state: "done"`.
    let phone = Device::new("phone-bounded-states");
    assert_eq!(phone.init_remote(server.clone())["ok"], true);
    assert_eq!(setup("phone")["ok"], true);
    std::fs::write(phone.saves().join("slot1.sav"), b"first").unwrap();
    let done = push_bounded(&phone.saves(), 10_000);
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["command"], "push");
    assert_eq!(done["data"]["state"], "done");
    assert_eq!(done["data"]["game"], "ffi-game");
    assert_eq!(done["data"]["action"], "pushed");
    assert_eq!(done["data"]["revision"], 1);
    assert_eq!(done["data"]["counts"]["uploaded"], 1);
    assert!(done["data"]["message"].is_string());
    for field in [
        "server",
        "local",
        "backup",
        "held",
        "server_card",
        "local_card",
    ] {
        assert!(
            done["data"].as_object().unwrap().contains_key(field),
            "SyncReport field {field} missing from bounded push done data: {done}"
        );
    }

    // Inner push failure from the remote within the bound keeps the normal push error envelope
    // and releases FINAL_PUSH so a later push can run.
    server
        .fail_put
        .store(true, std::sync::atomic::Ordering::SeqCst);
    std::fs::write(phone.saves().join("slot1.sav"), b"auth-fail").unwrap();
    let failed = push_bounded(&phone.saves(), 10_000);
    assert_eq!(failed["ok"], false, "{failed}");
    assert_eq!(failed["command"], "push");
    assert_eq!(failed["error"]["code"], "auth_failed");
    assert!(
        failed["error"].get("class").is_none(),
        "push errors must not emit error.class: {failed}"
    );
    assert!(
        push_waiting(&phone.saves()),
        "push_waiting remains up after a failed push"
    );
    server
        .fail_put
        .store(false, std::sync::atomic::Ordering::SeqCst);

    // Deterministic `late` and `taken`: block upload in put(), wait until the worker is blocked,
    // verify `taken` answers immediately, then release and confirm the upload finishes on the
    // server and unlocks a subsequent final push.
    server.arm();
    std::fs::write(phone.saves().join("slot1.sav"), b"second").unwrap();
    let late = push_bounded(&phone.saves(), 25);
    assert_eq!(late["ok"], true, "{late}");
    assert_eq!(late["command"], "push");
    assert_eq!(late["data"]["state"], "late");
    assert!(push_waiting(&phone.saves()));

    server.wait_until_blocked();
    let taken_start = std::time::Instant::now();
    let taken = push_bounded(&phone.saves(), 10_000);
    assert!(
        taken_start.elapsed() < std::time::Duration::from_secs(2),
        "taken must return immediately without waiting for timeout_ms"
    );
    assert_eq!(taken["ok"], true, "{taken}");
    assert_eq!(taken["command"], "push");
    assert_eq!(taken["data"]["state"], "taken");

    server.release();
    let after = wait_for_final_push_to_finish(&phone.saves());
    assert_eq!(after["data"]["state"], "done");
    assert_eq!(action(&after), "noop");
    assert!(!push_waiting(&phone.saves()));

    // Confirm the backgrounded `late` push actually uploaded `"second"` to the server.
    let reader = Device::new("tablet-bounded-states");
    assert_eq!(reader.init(Some(memory))["ok"], true);
    assert_eq!(setup("tablet")["ok"], true);
    assert_eq!(action(&pull(&reader.saves(), None)), "pulled");
    assert_eq!(
        std::fs::read(reader.saves().join("slot1.sav")).unwrap(),
        b"second"
    );
}

// ---- #373: the rest of the launcher's commands, envelope for envelope with the CLI ----------

/// The app's credential map as the CLI sees it, so both doors read and write the same store.
struct AppCreds(&'static Mutex<App>);

impl save_relay::creds::CredentialStore for AppCreds {
    fn get(&self, account: &str) -> save_relay::error::Result<Option<save_relay::creds::Secret>> {
        let state = self.0.lock().unwrap();
        Ok(state
            .secrets
            .get(account)
            .map(|value| save_relay::creds::Secret::new(value.clone())))
    }
    fn set(
        &self,
        account: &str,
        secret: &save_relay::creds::Secret,
    ) -> save_relay::error::Result<()> {
        let mut state = self.0.lock().unwrap();
        state
            .secrets
            .insert(account.to_string(), secret.expose().to_string());
        Ok(())
    }
    fn delete(&self, account: &str) -> save_relay::error::Result<()> {
        self.0.lock().unwrap().secrets.remove(account);
        Ok(())
    }
    fn kind(&self) -> &'static str {
        "host-app"
    }
}

/// A fixed clock for building a world, so two builds of it are the same byte for byte.
const T0: u64 = 1_793_476_260;

impl Device {
    fn vars(&self) -> save_relay::platform::PathVars {
        save_relay::platform::PathVars {
            home: self.root.join("home"),
            data: self.root.join("data"),
            config: self.root.join("config"),
            documents: None,
        }
    }

    /// Where the C functions stage the manifest the CLI then reads (`--manifest`).
    fn staged_manifest(&self) -> PathBuf {
        save_relay::platform::AppDirs::from_vars(&self.vars())
            .data
            .join("ffi")
            .join("ffi-game.manifest.json")
    }

    /// One `save-relay ... --json` run on this device's folders and credential map at `now`:
    /// its envelope line.
    fn cli(&self, remote: &MemoryRemote, args: &[&str], now: u64, stdin: &str) -> String {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let vars = self.vars();
        let store =
            save_relay::local::LocalStore::new(save_relay::platform::AppDirs::from_vars(&vars));
        let mut input = std::io::Cursor::new(stdin.to_string());
        let mut out = Vec::new();
        save_relay::cli::run_with(
            &args,
            &mut input,
            &mut out,
            remote,
            &AppCreds(self.state),
            &store,
            &vars,
            now,
        );
        String::from_utf8(out).unwrap().trim_end().to_string()
    }

    /// The `pull`/`restore` arguments the C functions build for this device.
    fn game_args(&self, command: &str) -> Vec<String> {
        vec![
            command.to_string(),
            "ffi-game".into(),
            "--manifest".into(),
            self.staged_manifest().to_str().unwrap().into(),
            "--saves-dir".into(),
            self.saves().to_str().unwrap().into(),
        ]
    }
}

/// Write `bytes` to `path` with a fixed modification time.
fn write_at(path: &Path, bytes: &[u8], time: u64) {
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(time))
        .unwrap();
}

fn ok(line: &str) -> Value {
    let value: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    assert_eq!(value["ok"], true, "{line}");
    value
}

/// The same world every time, on a fixed clock: a tablet set up, its saves pushed in two
/// revisions, and the game open there (its mark is up: it went to the background with a
/// checkpoint); a phone set up on the same account with no saves yet. The phone's folders are
/// `phone` (wiped first); the C functions are not initialised.
fn world(phone: &str) -> (Device, Arc<MemoryRemote>) {
    let remote = Arc::new(MemoryRemote::new());
    let tablet = Device::new(&format!("{phone}-tablet"));
    let manifest = tablet.root.join("ffi-game.json");
    std::fs::write(&manifest, MANIFEST).unwrap();
    let (manifest, saves) = (
        manifest.to_str().unwrap().to_string(),
        tablet.saves().to_str().unwrap().to_string(),
    );
    let setup = [
        "setup",
        "--server",
        "https://nc.example.org",
        "--user",
        "me",
        "--root",
        "save-relay",
    ];
    let game = ["ffi-game", "--manifest", &manifest, "--saves-dir", &saves];
    let with = |head: &[&str], tail: &[&str]| -> Vec<String> {
        head.iter()
            .chain(game.iter())
            .chain(tail.iter())
            .map(|arg| arg.to_string())
            .collect()
    };
    let run = |device: &Device, args: Vec<String>, now: u64, stdin: &str| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(&device.cli(&remote, &args, now, stdin))
    };
    let mut tablet_setup: Vec<String> = setup.iter().map(|arg| arg.to_string()).collect();
    tablet_setup.extend(["--device".into(), "tablet".into(), "--json".into()]);
    run(&tablet, tablet_setup, T0, &format!("{PASSWORD}\n"));
    write_at(&tablet.saves().join("slot1.sav"), b"chapter one", T0 + 30);
    let pulled = run(&tablet, with(&["pull"], &["--json"]), T0 + 60, "");
    assert_eq!(pulled["data"]["action"], "pushed", "{pulled}");
    write_at(&tablet.saves().join("slot1.sav"), b"chapter two", T0 + 90);
    let saved = run(
        &tablet,
        with(&["push"], &["--checkpoint", "--json"]),
        T0 + 120,
        "",
    );
    assert_eq!(saved["data"]["action"], "pushed", "{saved}");

    let phone = Device::new(phone);
    let mut phone_setup: Vec<String> = setup.iter().map(|arg| arg.to_string()).collect();
    phone_setup.extend(["--device".into(), "phone".into(), "--json".into()]);
    run(&phone, phone_setup, T0 + 200, &format!("{PASSWORD}\n"));
    std::fs::create_dir_all(phone.staged_manifest().parent().unwrap()).unwrap();
    std::fs::write(phone.staged_manifest(), MANIFEST).unwrap();
    (phone, remote)
}

/// Read and free a returned string, unparsed.
fn line(pointer: *mut c_char) -> String {
    assert!(!pointer.is_null());
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { save_relay_free(pointer) };
    text
}

/// One row of the table: what is done to the world first (through the CLI, on the fixed clock),
/// the C call, the CLI arguments that must answer the same line, and what that line must say.
struct Row {
    name: &'static str,
    before: fn(&Device, &MemoryRemote),
    call: fn(&Device) -> String,
    args: fn(&Device) -> Vec<String>,
    check: fn(&Device, &Value),
}

fn game_call(f: GameCall, device: &Device, third: Option<&str>) -> String {
    let third = third.map(c);
    line(unsafe {
        f(
            c(MANIFEST).as_ptr(),
            c(device.saves().to_str().unwrap()).as_ptr(),
            third.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
        )
    })
}

/// The oldest history entry of the fixed world (the first revision, "chapter one").
fn first_entry(device: &Device, remote: &MemoryRemote) -> String {
    let history = ok(&device.cli(remote, &["history", "ffi-game", "--json"], T0 + 250, ""));
    let entries = history["data"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{history}");
    entries.last().unwrap()["entry"]
        .as_str()
        .unwrap()
        .to_string()
}

static FIRST_ENTRY: Mutex<String> = Mutex::new(String::new());

fn nothing(_: &Device, _: &MemoryRemote) {}

/// The phone plays anyway on the fixed clock, so it remembers the game and holds its mark.
fn played_anyway(device: &Device, remote: &MemoryRemote) {
    let mut args = device.game_args("pull");
    args.extend(["--anyway".into(), "--json".into()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    ok(&device.cli(remote, &args, T0 + 300, ""));
}

fn with_json(mut args: Vec<String>) -> Vec<String> {
    args.push("--json".into());
    args
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            name: "pull while the tablet has the game open: held",
            before: nothing,
            call: |d| game_call(save_relay_pull, d, None),
            args: |d| with_json(d.game_args("pull")),
            check: |d, v| {
                assert_eq!(v["data"]["action"], "held", "{v}");
                assert_eq!(v["data"]["held"]["device"], "tablet", "{v}");
                assert!(
                    !d.saves().join("slot1.sav").exists(),
                    "held touches nothing"
                );
            },
        },
        Row {
            name: "play anyway",
            before: nothing,
            call: |d| game_call(save_relay_pull_anyway, d, None),
            args: |d| {
                let mut args = d.game_args("pull");
                args.push("--anyway".into());
                with_json(args)
            },
            check: |d, v| {
                assert_eq!(v["command"], "pull", "{v}");
                assert_eq!(v["data"]["action"], "pulled", "{v}");
                assert_eq!(
                    std::fs::read(d.saves().join("slot1.sav")).unwrap(),
                    b"chapter two"
                );
            },
        },
        Row {
            name: "play anyway offline",
            before: |_, remote| remote.set_reachable(false),
            call: |d| game_call(save_relay_pull_anyway, d, None),
            args: |d| {
                let mut args = d.game_args("pull");
                args.push("--anyway".into());
                with_json(args)
            },
            check: |_, v| assert_eq!(v["data"]["action"], "offline", "{v}"),
        },
        Row {
            name: "play anyway with a bad resolve",
            before: nothing,
            call: |d| game_call(save_relay_pull_anyway, d, Some("keep-both")),
            args: |d| {
                let mut args = d.game_args("pull");
                args.extend(["--resolve".into(), "keep-both".into(), "--anyway".into()]);
                with_json(args)
            },
            check: |_, v| assert_eq!(v["ok"], false, "{v}"),
        },
        Row {
            name: "history",
            before: nothing,
            call: |_| line(unsafe { save_relay_history(c("ffi-game").as_ptr()) }),
            args: |_| vec!["history".into(), "ffi-game".into(), "--json".into()],
            check: |_, v| {
                assert_eq!(v["command"], "history", "{v}");
                assert_eq!(v["data"]["entries"].as_array().unwrap().len(), 2, "{v}");
            },
        },
        Row {
            name: "history of an invalid id",
            before: nothing,
            call: |_| line(unsafe { save_relay_history(c("Not A Game").as_ptr()) }),
            args: |_| vec!["history".into(), "Not A Game".into(), "--json".into()],
            check: |_, v| assert_eq!(v["error"]["code"], "usage", "{v}"),
        },
        Row {
            name: "history of a game the server never had",
            before: nothing,
            call: |_| line(unsafe { save_relay_history(c("other-game").as_ptr()) }),
            args: |_| vec!["history".into(), "other-game".into(), "--json".into()],
            check: |_, _| {},
        },
        Row {
            name: "restore the first revision",
            before: |d, remote| {
                *FIRST_ENTRY.lock().unwrap() = first_entry(d, remote);
            },
            call: |d| {
                let entry = FIRST_ENTRY.lock().unwrap().clone();
                game_call(save_relay_restore, d, Some(&entry))
            },
            args: |d| {
                let mut args = d.game_args("restore");
                args.insert(2, FIRST_ENTRY.lock().unwrap().clone());
                with_json(args)
            },
            check: |d, v| {
                assert_eq!(v["command"], "restore", "{v}");
                assert_eq!(v["data"]["revision"], 3, "{v}");
                assert_eq!(
                    std::fs::read(d.saves().join("slot1.sav")).unwrap(),
                    b"chapter one"
                );
            },
        },
        Row {
            name: "restore an entry that is not there",
            before: nothing,
            call: |d| game_call(save_relay_restore, d, Some("no-such-entry")),
            args: |d| {
                let mut args = d.game_args("restore");
                args.insert(2, "no-such-entry".into());
                with_json(args)
            },
            check: |_, v| assert_eq!(v["ok"], false, "{v}"),
        },
        Row {
            name: "where, after playing anyway",
            before: played_anyway,
            call: |_| line(save_relay_where_open()),
            args: |_| vec!["where".into(), "--json".into()],
            check: |_, v| {
                assert_eq!(v["command"], "where", "{v}");
                assert_eq!(v["data"]["games"][0]["game"], "ffi-game", "{v}");
                assert_eq!(v["data"]["games"][0]["held"]["device"], "phone", "{v}");
            },
        },
        Row {
            name: "where, offline",
            before: |d, remote| {
                played_anyway(d, remote);
                remote.set_reachable(false);
            },
            call: |_| line(save_relay_where_open()),
            args: |_| vec!["where".into(), "--json".into()],
            check: |_, v| assert_eq!(v["ok"], false, "{v}"),
        },
        Row {
            name: "account status",
            before: nothing,
            call: |_| line(save_relay_account_status()),
            args: |_| vec!["status".into(), "--json".into()],
            check: |_, v| {
                assert_eq!(v["command"], "status", "{v}");
                assert_eq!(v["data"]["configured"], true, "{v}");
                assert_eq!(v["data"]["service"], "nextcloud", "{v}");
                assert_eq!(v["data"]["account"], "me", "{v}");
            },
        },
        Row {
            name: "sign-out",
            before: nothing,
            call: |_| line(save_relay_sign_out()),
            args: |_| vec!["sign-out".into(), "--json".into()],
            check: |d, v| {
                assert_eq!(v["command"], "sign-out", "{v}");
                assert!(
                    d.state.lock().unwrap().secrets.is_empty(),
                    "cred_delete ran"
                );
                let after = envelope(save_relay_account_status());
                assert_eq!(after["data"]["configured"], false, "{after}");
            },
        },
        Row {
            name: "sync-off",
            before: nothing,
            call: |_| line(save_relay_sync_off()),
            args: |_| vec!["sync-off".into(), "--json".into()],
            check: |_, v| {
                assert_eq!(v["command"], "sync-off", "{v}");
                assert!(v["data"].as_object().unwrap().is_empty(), "{v}");
                let after = envelope(save_relay_account_status());
                assert_eq!(after["data"]["configured"], false, "{after}");
            },
        },
        Row {
            name: "account status after sign-out",
            before: |d, remote| {
                ok(&d.cli(remote, &["sign-out", "--json"], T0 + 300, ""));
            },
            call: |_| line(save_relay_account_status()),
            args: |_| vec!["status".into(), "--json".into()],
            check: |_, v| assert_eq!(v["data"]["configured"], false, "{v}"),
        },
        Row {
            name: "where after sign-out",
            before: |d, remote| {
                ok(&d.cli(remote, &["sign-out", "--json"], T0 + 300, ""));
            },
            call: |_| line(save_relay_where_open()),
            args: |_| vec!["where".into(), "--json".into()],
            check: |_, v| assert_eq!(v["error"]["code"], "not_set_up", "{v}"),
        },
    ]
}

/// #373: each new C call answers, byte for byte, the envelope the CLI prints with `--json` for
/// the same state (the same world built twice on a fixed clock, the same folders and the same
/// second), `held` and play-anyway included.
#[test]
fn each_new_call_answers_the_clis_json_envelope() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for row in rows() {
        let mut compared = false;
        // A row whose C call straddles a second boundary is run again: the CLI gets the second
        // the C call ran in, and a restore names its new entry by it.
        for _ in 0..5 {
            let (phone, remote) = world("table-phone");
            (row.before)(&phone, &remote);
            assert_eq!(phone.init(Some(remote.clone()))["ok"], true);
            let second = save_relay::stamp::now();
            let from_c = (row.call)(&phone);
            if save_relay::stamp::now() != second {
                continue;
            }
            let value: Value = serde_json::from_str(&from_c)
                .unwrap_or_else(|e| panic!("{}: not JSON ({e}): {from_c}", row.name));
            (row.check)(&phone, &value);

            let (phone, remote) = world("table-phone");
            (row.before)(&phone, &remote);
            let args = (row.args)(&phone);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let from_cli = phone.cli(&remote, &args, second, "");
            assert_eq!(from_c, from_cli, "{}", row.name);
            compared = true;
            break;
        }
        assert!(compared, "{}: never ran within one second", row.name);
    }
}

#[test]
fn the_new_calls_refuse_null_arguments_with_their_own_command() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let device = Device::new("bad-input-373");
    device.init(Some(Arc::new(MemoryRemote::new())));
    let null = std::ptr::null();
    let dir = c(device.saves().to_str().unwrap());
    for (result, command) in [
        (
            envelope(unsafe { save_relay_pull_anyway(null, dir.as_ptr(), null) }),
            "pull",
        ),
        (envelope(unsafe { save_relay_history(null) }), "history"),
        (envelope(unsafe { save_relay_remark(null) }), "remark"),
        (
            envelope(unsafe { save_relay_restore(c(MANIFEST).as_ptr(), dir.as_ptr(), null) }),
            "restore",
        ),
        (
            envelope(unsafe { save_relay_restore(null, dir.as_ptr(), c("e").as_ptr()) }),
            "restore",
        ),
    ] {
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["command"], command, "{result}");
        assert_eq!(result["error"]["code"], "usage", "{result}");
    }
    // Not set up: the CLI's own answers.
    assert_eq!(
        envelope(save_relay_account_status())["data"]["configured"],
        false
    );
    let nowhere = envelope(save_relay_where_open());
    assert_eq!(nowhere["error"]["code"], "not_set_up", "{nowhere}");
    let signed_out = envelope(save_relay_sign_out());
    assert_eq!(signed_out["ok"], true, "{signed_out}");
    assert_eq!(signed_out["command"], "sign-out");
}

#[test]
fn the_new_calls_refuse_flag_shaped_arguments_as_usage() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let (phone, remote) = world("flag-input-373");
    assert_eq!(phone.init(Some(remote))["ok"], true);
    let dir = c(phone.saves().to_str().unwrap());

    for entry in [
        "--manifest",
        "--saves-dir",
        "--slot",
        "--json",
        "--password",
        "-x",
    ] {
        let result = envelope(unsafe {
            save_relay_restore(c(MANIFEST).as_ptr(), dir.as_ptr(), c(entry).as_ptr())
        });
        assert_eq!(result["ok"], false, "{entry}: {result}");
        assert_eq!(result["command"], "restore", "{entry}: {result}");
        assert_eq!(result["error"]["code"], "usage", "{entry}: {result}");
    }

    for resolve in ["--json", "--password"] {
        let result = envelope(unsafe {
            save_relay_pull_anyway(c(MANIFEST).as_ptr(), dir.as_ptr(), c(resolve).as_ptr())
        });
        assert_eq!(result["ok"], false, "{resolve}: {result}");
        assert_eq!(result["command"], "pull", "{resolve}: {result}");
        assert_eq!(result["error"]["code"], "usage", "{resolve}: {result}");
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(resolve),
            "{resolve}: {result}"
        );
    }

    for game in ["--json", "--slot", "-h"] {
        let result = envelope(unsafe { save_relay_history(c(game).as_ptr()) });
        assert_eq!(result["ok"], false, "{game}: {result}");
        assert_eq!(result["command"], "history", "{game}: {result}");
        assert_eq!(result["error"]["code"], "usage", "{game}: {result}");
    }

    for game in ["--json", "--slot", "-h", "Not A Game"] {
        let result = envelope(unsafe { save_relay_remark(c(game).as_ptr()) });
        assert_eq!(result["ok"], false, "{game}: {result}");
        assert_eq!(result["command"], "remark", "{game}: {result}");
        assert_eq!(result["error"]["code"], "usage", "{game}: {result}");
    }
}

/// #506: "turn sync off" over the C interface keeps a game-files sign-in, so installs still work,
/// while save sync answers `not_set_up`; `sign-out` ends both.
#[cfg(feature = "http")]
#[test]
fn sync_off_keeps_game_file_installs_and_sign_out_ends_both() {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let server = RangeServer::start();
    server.put_game("sync-off-app", &[("a.bin", b"abc")]);
    let device = Device::new("sync-off");
    assert_eq!(
        device.init_with(
            Some(Arc::new(MemoryRemote::new())),
            Some(server.transport())
        )["ok"],
        true
    );

    // Sign in to Dropbox through the app's browser session over the fake's transport.
    let started = start_dropbox_sign_in();
    let state = state_of(started["data"]["url"].as_str().unwrap());
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={state}");
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");

    let dir = device.root.join("game-files");
    let (dest, game_state) = (dir.join("dest"), dir.join("state"));
    let plan = || {
        envelope(unsafe {
            save_relay_game_files_plan(
                c("sync-off-app").as_ptr(),
                c(dest.to_str().unwrap()).as_ptr(),
                c(game_state.to_str().unwrap()).as_ptr(),
            )
        })
    };

    // A game-file install works from the sync sign-in.
    let before = plan();
    assert_eq!(before["ok"], true, "{before}");
    assert_eq!(before["command"], "game-files-plan", "{before}");

    // Turn save sync off: the record and account it keeps still let installs work.
    let off = envelope(save_relay_sync_off());
    assert_eq!(off["command"], "sync-off", "{off}");
    assert!(off["data"].as_object().unwrap().is_empty(), "{off}");
    assert_eq!(
        envelope(save_relay_account_status())["data"]["configured"],
        false
    );
    let kept = plan();
    assert_eq!(kept["ok"], true, "{kept}");

    // A save-sync call is not set up.
    let pulled = envelope(unsafe {
        save_relay_pull(
            c(MANIFEST).as_ptr(),
            c(device.saves().to_str().unwrap()).as_ptr(),
            std::ptr::null(),
        )
    });
    assert_eq!(pulled["ok"], false, "{pulled}");
    assert_eq!(pulled["error"]["code"], "not_set_up", "{pulled}");

    // Sign-out ends both: the kept record and account go, and an install stops.
    let out = envelope(save_relay_sign_out());
    assert_eq!(out["ok"], true, "{out}");
    let after = plan();
    assert_eq!(after["ok"], false, "{after}");
    assert_eq!(after["error"]["code"], "not_set_up", "{after}");
}

/// One side of a report, as the engine writes it.
fn side(revision: Option<u64>, time: &str) -> Side {
    Side {
        revision,
        device: "invented".into(),
        time: time.into(),
    }
}

/// The `data` of a `pull` report as the library prints it, extra fields and all.
fn report(action: Action, local: Option<Side>, server: Option<Side>) -> String {
    serde_json::to_string(&SyncReport {
        sync: SyncData {
            game: "3ds-00040000e00abc00".into(),
            action,
            revision: None,
            server,
            local,
            backup: None,
            counts: Default::default(),
            message: "Both changed.".into(),
        },
        held: None,
        server_card: None,
        local_card: None,
        safety_copy: None,
    })
    .unwrap()
}

fn resolve_conflict(report: &str) -> Value {
    envelope(unsafe { save_relay_resolve_conflict(c(report).as_ptr()) })
}

#[test]
fn a_conflict_report_resolves_by_the_shared_rule() {
    const OLD: &str = "2026-01-01T10:00:00Z";
    const NEW: &str = "2026-01-02T10:00:00Z";
    let both = |local: Option<u64>, local_time: &str, server_time: &str| {
        report(
            Action::Conflict,
            Some(side(local, local_time)),
            Some(side(Some(7), server_time)),
        )
    };
    let cases = [
        ("local newer", both(Some(6), NEW, OLD), "keep-local"),
        ("local older", both(Some(6), OLD, NEW), "keep-server"),
        ("tie", both(Some(6), OLD, OLD), "keep-server"),
        ("first sync", both(None, NEW, OLD), "keep-server"),
    ];
    for (name, input, expected) in cases {
        let out = resolve_conflict(&input);
        assert_eq!(out["ok"], true, "{name}: {out}");
        assert_eq!(out["command"], "resolve-conflict", "{name}: {out}");
        assert_eq!(out["data"], expected, "{name}: {out}");
    }

    let local = || Some(side(Some(6), NEW));
    let server = || Some(side(Some(7), OLD));
    let ask = [
        ("not a conflict", report(Action::Pulled, local(), server())),
        ("no local side", report(Action::Conflict, None, server())),
        ("no server side", report(Action::Conflict, local(), None)),
        ("local time", both(Some(6), "yesterday", OLD)),
        ("server time", both(Some(6), NEW, "")),
    ];
    for (name, input) in ask {
        let out = resolve_conflict(&input);
        assert_eq!(out["ok"], true, "{name}: {out}");
        assert_eq!(out.get("data"), Some(&Value::Null), "{name}: {out}");
    }
}

#[test]
fn resolve_conflict_refuses_a_null_pointer_and_bad_json() {
    let invalid = CString::new(vec![0xff, 0xfe]).unwrap();
    let results = [
        envelope(unsafe { save_relay_resolve_conflict(std::ptr::null()) }),
        envelope(unsafe { save_relay_resolve_conflict(invalid.as_ptr()) }),
        resolve_conflict("{"),
        resolve_conflict("null"),
        resolve_conflict(r#"{"action":"conflict"}"#),
    ];
    for out in &results {
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(out["command"], "resolve-conflict", "{out}");
        assert_eq!(out["error"]["code"], "usage", "{out}");
    }
}
