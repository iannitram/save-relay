// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a (MIT): crates/runtime/tests/android_relay.rs
// (`FakeJava` JSON prompt bridge tests and phone session lifecycle checks). See NOTICE.
//! Integration tests for the phone save-sync session controller C interface (#514):
//! `save_relay_session_before_game`, `save_relay_session_after_game`,
//! `save_relay_session_background`, `save_relay_session_resume`,
//! `save_relay_session_sync_now`, and `save_relay_session_status`.
#![cfg(feature = "ffi")]

use save_relay::clients::ClientSet;
use save_relay::ffi::*;
use save_relay::layout::Layout;
use save_relay::lock;
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::{Error, Result};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

const MANIFEST: &str = r#"{"format":1,"id":"session-game","name":"Session Game","saves":{},"saves_from":"launcher","include":["**/*.sav"]}"#;
const SERVER: &str = "https://cloud.example.test";
const USER: &str = "player";
const PASSWORD: &str = "session-app-password";

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
/// Serializes tests that exercise the process-wide `FINAL_PUSH` or `SYNC_NOW` slots.
static GLOBAL_SLOT_LOCK: Mutex<()> = Mutex::new(());

fn serial_slots() -> std::sync::MutexGuard<'static, ()> {
    GLOBAL_SLOT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct AppState {
    secrets: HashMap<String, String>,
    http_status: Option<u16>,
}

unsafe fn app<'a>(user_data: *mut c_void) -> std::sync::MutexGuard<'a, AppState> {
    (*(user_data as *const Mutex<AppState>))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    let account = CStr::from_ptr(account).to_str().unwrap().to_string();
    let secret = CStr::from_ptr(secret).to_str().unwrap().to_string();
    state.secrets.insert(account, secret);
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
    _request: *const SaveRelayHttpRequest,
    sink: *mut SaveRelayHttpSink,
) -> c_int {
    let state = app(ud);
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

/// Allocate a C string with `libc`/`extern "C" malloc` (never `CString::into_raw`), because
/// `save_relay_session_before_game` wipes and frees the reply with C `free`.
unsafe fn malloc_cstr(text: &str) -> *mut c_char {
    let bytes = text.as_bytes();
    let ptr = malloc(bytes.len() + 1).cast::<u8>();
    assert!(!ptr.is_null(), "malloc failed in test ask callback");
    if !bytes.is_empty() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    }
    *ptr.add(bytes.len()) = 0;
    ptr.cast::<c_char>()
}

type AskCallback = Box<dyn FnOnce(&Value) -> Option<String> + Send>;

enum AskReply {
    Null,
    Raw(String),
    Answer(&'static str),
    Callback(AskCallback),
}

struct FakeAsk {
    requests: Mutex<Vec<Value>>,
    replies: Mutex<VecDeque<AskReply>>,
    unexpected: AtomicBool,
}

impl FakeAsk {
    fn new(replies: Vec<AskReply>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            replies: Mutex::new(replies.into()),
            unexpected: AtomicBool::new(false),
        }
    }

    fn answer(choice: &'static str) -> AskReply {
        AskReply::Answer(choice)
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn kinds(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|r| r["kind"].as_str().unwrap().to_string())
            .collect()
    }
}

unsafe extern "C" fn fake_ask_cb(
    user_data: *mut c_void,
    request_json: *const c_char,
) -> *mut c_char {
    let fake = &*(user_data as *const FakeAsk);
    let raw_req = CStr::from_ptr(request_json).to_str().unwrap();
    let parsed: Value = serde_json::from_str(raw_req).expect("request_json must be valid JSON");
    fake.requests.lock().unwrap().push(parsed.clone());
    let next = fake.replies.lock().unwrap().pop_front();
    match next {
        None => {
            eprintln!("unexpected ask prompt with empty reply queue: {parsed}");
            let fallback = match parsed["kind"].as_str().unwrap_or("") {
                "conflict" => "local",
                "held" => "play_anyway",
                "blocked" => "turn_off",
                _ => "cancel",
            };
            fake.unexpected.store(true, Ordering::SeqCst);
            malloc_cstr(&serde_json::json!({ "answer": fallback }).to_string())
        }
        Some(AskReply::Null) => std::ptr::null_mut(),
        Some(AskReply::Raw(raw)) => malloc_cstr(&raw),
        Some(AskReply::Answer(ans)) => {
            malloc_cstr(&serde_json::json!({ "answer": ans }).to_string())
        }
        Some(AskReply::Callback(cb)) => match cb(&parsed) {
            Some(reply) => malloc_cstr(&reply),
            None => std::ptr::null_mut(),
        },
    }
}

/// controllable `Remote` wrapping `MemoryRemote` to simulate offline, auth failures, server
/// errors, failing `playing.json` remark writes, and gated uploads.
struct ControllableRemote {
    inner: std::sync::Arc<MemoryRemote>,
    offline: AtomicBool,
    auth_failed: AtomicBool,
    server_error: AtomicBool,
    fail_playing_put: AtomicBool,
    gate: Mutex<PutGate>,
    cond: Condvar,
}

#[derive(Default)]
struct PutGate {
    armed: bool,
    blocked: bool,
    released: bool,
}

impl ControllableRemote {
    fn new(inner: std::sync::Arc<MemoryRemote>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inner,
            offline: AtomicBool::new(false),
            auth_failed: AtomicBool::new(false),
            server_error: AtomicBool::new(false),
            fail_playing_put: AtomicBool::new(false),
            gate: Mutex::new(PutGate::default()),
            cond: Condvar::new(),
        })
    }

    fn arm_put_gate(&self) {
        let mut g = self.gate.lock().unwrap();
        g.armed = true;
        g.blocked = false;
        g.released = false;
    }

    fn wait_until_put_blocked(&self) {
        let mut g = self.gate.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !g.blocked {
            let now = Instant::now();
            assert!(now < deadline, "timed out waiting for remote put to block");
            let (next, _) = self.cond.wait_timeout(g, deadline - now).unwrap();
            g = next;
        }
    }

    fn release_put_gate(&self) {
        let mut g = self.gate.lock().unwrap();
        g.armed = false;
        g.released = true;
        self.cond.notify_all();
    }

    fn check(&self) -> Result<()> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(Error::Unreachable("network unreachable".into()));
        }
        if self.auth_failed.load(Ordering::SeqCst) {
            return Err(Error::AuthFailed);
        }
        if self.server_error.load(Ordering::SeqCst) {
            return Err(Error::Server("HTTP 503".into()));
        }
        Ok(())
    }
}

impl Remote for ControllableRemote {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.check()?;
        self.inner.list(dir)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.check()?;
        self.inner.get(path)
    }

    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        self.check()?;
        if path.ends_with("/playing.json") && self.fail_playing_put.load(Ordering::SeqCst) {
            return Err(Error::Server("playing.json write refused".into()));
        }
        {
            let mut g = self.gate.lock().unwrap();
            if g.armed {
                g.blocked = true;
                self.cond.notify_all();
                while !g.released {
                    g = self.cond.wait(g).unwrap();
                }
            }
        }
        self.inner.put(path, bytes, pre)
    }

    fn mkcol(&self, dir: &str) -> Result<()> {
        self.check()?;
        self.inner.mkcol(dir)
    }

    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.check()?;
        self.inner.copy(from, to)
    }

    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.check()?;
        self.inner.move_to(from, to)
    }

    fn delete(&self, path: &str) -> Result<()> {
        self.check()?;
        self.inner.delete(path)
    }
}

struct Device {
    root: PathBuf,
    state: &'static Mutex<AppState>,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn envelope(raw: *mut c_char) -> Value {
    assert!(!raw.is_null(), "FFI returned null envelope");
    let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_owned() };
    unsafe { save_relay_free(raw) };
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid envelope JSON `{text}`: {e}"))
}

impl Device {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "sr-ffi-session-{}-{id}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for sub in ["home", "data", "config", "saves"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        Self {
            root,
            state: Box::leak(Box::new(Mutex::new(AppState::default()))),
        }
    }

    fn saves(&self) -> PathBuf {
        self.root.join("saves")
    }

    fn saves_c(&self) -> CString {
        c(self.saves().to_str().unwrap())
    }

    fn write_save(&self, content: &str) {
        std::fs::create_dir_all(self.saves()).unwrap();
        std::fs::write(self.saves().join("island.sav"), content).unwrap();
    }

    fn read_save(&self) -> String {
        std::fs::read_to_string(self.saves().join("island.sav")).unwrap()
    }

    fn init(&self, remote: std::sync::Arc<dyn Remote + Send + Sync>) -> Value {
        let path = |sub: &str| c(self.root.join(sub).to_str().unwrap());
        let (home, data, config) = (path("home"), path("data"), path("config"));
        let host = SaveRelayHost {
            user_data: self.state as *const Mutex<AppState> as *mut c_void,
            home: home.as_ptr(),
            data: data.as_ptr(),
            config: config.as_ptr(),
            documents: std::ptr::null(),
            cred_get: Some(cred_get),
            cred_set: Some(cred_set),
            cred_delete: Some(cred_delete),
            http: Some(http),
        };
        let line = unsafe { init_with_net(&host, Some(remote), None, ClientSet::shipped()) };
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["ok"], true, "init failed: {v}");
        v
    }

    fn setup(&self, device_name: &str) {
        let v = envelope(unsafe {
            save_relay_setup(
                c(SERVER).as_ptr(),
                c(USER).as_ptr(),
                c(PASSWORD).as_ptr(),
                c(device_name).as_ptr(),
                std::ptr::null(),
            )
        });
        assert_eq!(v["ok"], true, "setup failed: {v}");
    }

    fn before_game(&self, ask: &FakeAsk) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        let out = envelope(unsafe {
            save_relay_session_before_game(
                m.as_ptr(),
                s.as_ptr(),
                Some(fake_ask_cb),
                (ask as *const FakeAsk).cast_mut().cast::<c_void>(),
            )
        });
        assert!(
            !ask.unexpected.load(Ordering::SeqCst),
            "before_game triggered unexpected prompt(s): {:?}",
            ask.requests()
        );
        out
    }

    fn after_game(&self, timeout_ms: u32) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        envelope(unsafe { save_relay_session_after_game(m.as_ptr(), s.as_ptr(), timeout_ms) })
    }

    fn background(&self) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        envelope(unsafe { save_relay_session_background(m.as_ptr(), s.as_ptr()) })
    }

    fn resume(&self) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        envelope(unsafe { save_relay_session_resume(m.as_ptr(), s.as_ptr()) })
    }

    fn sync_now(&self) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        envelope(unsafe { save_relay_session_sync_now(m.as_ptr(), s.as_ptr()) })
    }

    fn session_status(&self) -> Value {
        let m = c(MANIFEST);
        let s = self.saves_c();
        envelope(unsafe { save_relay_session_status(m.as_ptr(), s.as_ptr()) })
    }
}

fn wait_for_final_push_free(dev: &Device) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = dev.session_status();
        if st["data"]["ready"] != "busy" && st["data"]["final_push_running"] == false {
            return;
        }
        assert!(Instant::now() < deadline, "final push stayed busy: {st}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn interface_version_stays_one_under_adr_0007() {
    assert_eq!(save_relay_interface_version(), 1);
}

#[test]
fn first_start_sign_in_cancel_and_not_now_and_signed_in_follow_protocol() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    // Desktop pushes initial save so server has revision 1.
    let desktop = Device::new("desktop-seed");
    desktop.init(remote.clone());
    desktop.setup("steam-deck");
    desktop.write_save("chapter-1-from-deck");
    let pushed = envelope(unsafe {
        save_relay_push(
            c(MANIFEST).as_ptr(),
            desktop.saves_c().as_ptr(),
            std::ptr::null(),
        )
    });
    assert_eq!(pushed["ok"], true);

    // Phone starts unconfigured:
    let phone = Device::new("phone-first-start");
    phone.init(remote.clone());

    let pre = phone.session_status();
    assert_eq!(pre["ok"], true);
    assert_eq!(pre["data"]["booted"], false);
    assert_eq!(pre["data"]["restored_ready"], false);
    assert_eq!(pre["data"]["ready"], "not_booted");
    assert_eq!(pre["data"]["ready_code"], 5);

    // 1) A NULL reply is not a choice, so it is asked again (#865). Cancel: sync stays off this
    // start, asks again next start.
    let ask_null = FakeAsk::new(vec![AskReply::Null, FakeAsk::answer("cancel")]);
    let res = phone.before_game(&ask_null);
    assert_eq!(res["ok"], true);
    assert_eq!(res["data"]["start"], "sync_off");
    assert_eq!(res["data"]["synced"], false);
    assert_eq!(ask_null.kinds(), ["sign_in", "sign_in"]);
    let req = &ask_null.requests()[0];
    assert_eq!(req["kind"], "sign_in");
    assert_eq!(req["again"], false);
    assert_eq!(req["allow_not_now"], true);
    assert!(req["message"].is_null());

    // Simulate a fresh process (new Host over same folders): Cancel was NOT remembered, so
    // restored_ready is still false and before_game asks again.
    phone.init(remote.clone());
    assert_eq!(phone.session_status()["data"]["restored_ready"], false);

    // 2) Choosing "not_now" remembers opt-out: next process is restored_ready and does not prompt.
    let ask_not_now = FakeAsk::new(vec![FakeAsk::answer("not_now")]);
    let res = phone.before_game(&ask_not_now);
    assert_eq!(res["data"]["start"], "sync_off");
    assert_eq!(ask_not_now.kinds(), ["sign_in"]);

    phone.init(remote.clone());
    assert_eq!(phone.session_status()["data"]["restored_ready"], true);
    let ask_skipped = FakeAsk::new(vec![]);
    let res = phone.before_game(&ask_skipped);
    assert_eq!(res["data"]["start"], "sync_off");
    assert!(ask_skipped.kinds().is_empty());

    // 3) Fresh phone signs in during the sign_in prompt callback and pulls the desktop save.
    let phone2 = Device::new("phone-signs-in");
    phone2.init(remote.clone());
    let ask_sign_in = FakeAsk::new(vec![AskReply::Callback(Box::new(|req| {
        assert_eq!(req["kind"], "sign_in");
        assert_eq!(req["again"], false);
        assert_eq!(req["allow_not_now"], true);
        let setup = envelope(unsafe {
            save_relay_setup(
                c(SERVER).as_ptr(),
                c(USER).as_ptr(),
                c(PASSWORD).as_ptr(),
                c("android-phone").as_ptr(),
                std::ptr::null(),
            )
        });
        assert_eq!(setup["ok"], true);
        Some(r#"{"answer":"signed_in"}"#.to_string())
    }))]);
    let res = phone2.before_game(&ask_sign_in);
    assert_eq!(res["ok"], true);
    assert_eq!(res["data"]["start"], "synced");
    assert_eq!(res["data"]["synced"], true);
    assert_eq!(phone2.read_save(), "chapter-1-from-deck");

    let st = phone2.session_status();
    assert_eq!(st["data"]["booted"], true);
    assert_eq!(st["data"]["pulled"], true);
    assert_eq!(st["data"]["ready"], "ready");
    assert_eq!(st["data"]["ready_code"], 0);
    assert_eq!(st["data"]["service"], "nextcloud");
    assert_eq!(st["data"]["service_label"], "Nextcloud");
    assert!(st["data"]["last_synced"].as_u64().unwrap() > 0);
}

#[test]
fn conflict_reasks_on_null_empty_or_invalid_json_until_side_is_picked() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    let deck = Device::new("conflict-deck");
    deck.init(remote.clone());
    deck.setup("steam-deck");
    deck.write_save("deck-v1");
    assert_eq!(
        envelope(unsafe {
            save_relay_push(
                c(MANIFEST).as_ptr(),
                deck.saves_c().as_ptr(),
                std::ptr::null(),
            )
        })["ok"],
        true
    );

    let phone = Device::new("conflict-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("phone-divergent-local");

    // Bad answers (NULL, empty, invalid JSON, bogus choice) must re-ask safely until "server".
    let ask = FakeAsk::new(vec![
        AskReply::Null,
        AskReply::Raw(String::new()),
        AskReply::Raw("{bad json".into()),
        AskReply::Answer("neither"),
        FakeAsk::answer("server"),
    ]);
    let res = phone.before_game(&ask);
    assert_eq!(res["ok"], true);
    assert_eq!(res["data"]["start"], "synced");
    assert_eq!(phone.read_save(), "deck-v1");

    let reqs = ask.requests();
    assert_eq!(reqs.len(), 5);
    for req in &reqs {
        assert_eq!(req["kind"], "conflict");
        assert_eq!(req.as_object().unwrap().len(), 3);
        let server_desc = req["server"].as_str().expect("server summary string");
        let local_desc = req["local"].as_str().expect("local summary string");
        assert!(
            server_desc.starts_with("steam-deck, saved ") && server_desc.contains("UTC, "),
            "unexpected server conflict summary: {server_desc}"
        );
        assert!(
            local_desc.contains("saved ") && local_desc.contains("UTC, "),
            "unexpected local conflict summary: {local_desc}"
        );
    }
}

#[test]
fn held_game_supports_check_again_and_play_anyway() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    // Deck pulls so its open-elsewhere mark (`playing.json`) is on the server.
    let deck = Device::new("held-deck");
    deck.init(remote.clone());
    deck.setup("steam-deck");
    deck.write_save("deck-open-save");
    let deck_ask = FakeAsk::new(vec![]);
    assert_eq!(deck.before_game(&deck_ask)["data"]["start"], "synced");

    // Phone meets held mark: first unparseable reply defaults to CheckAgain, second chooses PlayAnyway.
    let phone = Device::new("held-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    let phone_ask = FakeAsk::new(vec![
        AskReply::Raw("garbage".into()),
        FakeAsk::answer("play_anyway"),
    ]);
    let res = phone.before_game(&phone_ask);
    assert_eq!(res["ok"], true);
    assert_eq!(res["data"]["start"], "synced");
    assert_eq!(phone.read_save(), "deck-open-save");

    let reqs = phone_ask.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0]["kind"], "held");
    assert_eq!(reqs[0]["device"], "steam-deck");
    assert!(!reqs[0]["since"].as_str().unwrap().is_empty());
}

#[test]
fn offline_refuses_turn_off_and_recovers_on_retry_while_sign_in_cancelled_allows_turn_off() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    let phone = Device::new("offline-and-auth-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("initial");

    // 1) Offline: `can_turn_off` is false, and even a `"turn_off"` reply is treated as Retry.
    remote.offline.store(true, Ordering::SeqCst);
    let r_toggle = remote.clone();
    let offline_ask = FakeAsk::new(vec![
        FakeAsk::answer("turn_off"),
        AskReply::Callback(Box::new(move |req| {
            assert_eq!(req["kind"], "blocked");
            assert_eq!(req["why"], "offline");
            assert_eq!(req["can_turn_off"], false);
            assert!(req["message"].is_null());
            r_toggle.offline.store(false, Ordering::SeqCst);
            Some(r#"{"answer":"retry"}"#.to_string())
        })),
    ]);
    let res = phone.before_game(&offline_ask);
    assert_eq!(res["data"]["start"], "synced");
    assert_eq!(offline_ask.kinds(), ["blocked", "blocked"]);

    // 2) Auth refused in a fresh session -> sign_in (again: true) -> cancel ->
    //    blocked (sign_in_cancelled, can_turn_off: true) -> sign_in_again -> cancel -> turn_off.
    phone.init(remote.clone());
    remote.auth_failed.store(true, Ordering::SeqCst);
    let auth_ask = FakeAsk::new(vec![
        FakeAsk::answer("cancel"),
        FakeAsk::answer("sign_in_again"),
        FakeAsk::answer("cancel"),
        FakeAsk::answer("turn_off"),
    ]);
    let res = phone.before_game(&auth_ask);
    assert_eq!(res["data"]["start"], "sync_off");
    let reqs = auth_ask.requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0]["kind"], "sign_in");
    assert_eq!(reqs[0]["again"], true);
    assert_eq!(reqs[0]["allow_not_now"], false);
    assert_eq!(reqs[0].as_object().unwrap().len(), 4);
    assert!(reqs[0]["message"].is_string());
    for req in &reqs {
        let raw = req.to_string();
        assert!(
            !raw.contains(USER) && !raw.contains(PASSWORD) && !raw.contains(SERVER),
            "prompt JSON must never carry account user, password or server URL: {raw}"
        );
    }
    assert_eq!(reqs[1]["kind"], "blocked");
    assert_eq!(reqs[1]["why"], "sign_in_cancelled");
    assert_eq!(reqs[1]["can_turn_off"], true);
    assert_eq!(reqs[2]["kind"], "sign_in");
    assert_eq!(reqs[3]["kind"], "blocked");

    // Game-files credential was preserved when save sync was turned off (#493).
    let secrets = phone.state.lock().unwrap().secrets.clone();
    assert!(
        secrets.contains_key(&format!("game-files:nextcloud:{USER}")),
        "turn_off must preserve game-files credential, got keys: {:?}",
        secrets.keys().collect::<Vec<_>>()
    );
}

#[test]
fn background_keeps_mark_resume_retries_mark_sync_now_polls_and_after_game_clears_mark() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());
    let playing_path = Layout::new("save-relay")
        .unwrap()
        .playing_path("session-game");

    let phone = Device::new("lifecycle-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("v1");

    // Before `before_game`, background and after_game do not push.
    assert_eq!(phone.background()["data"]["outcome"], "off");
    assert_eq!(phone.after_game(3000)["data"]["state"], "not_booted");

    let ask = FakeAsk::new(vec![]);
    assert_eq!(phone.before_game(&ask)["data"]["start"], "synced");
    assert!(
        mem.get(&playing_path).is_ok(),
        "before_game must write open-elsewhere mark"
    );

    // Background checkpoint uploads v2, keeps `playing.json`, and sets `mark_waiting` when
    // writing `playing.json` back fails.
    phone.write_save("v2-on-pause");
    remote.fail_playing_put.store(true, Ordering::SeqCst);
    let _ = mem.delete(&playing_path);
    let bg = phone.background();
    assert_eq!(bg["ok"], true);
    assert_eq!(bg["data"]["outcome"], "synced");
    assert_eq!(bg["data"]["code"], 1);
    assert_eq!(phone.session_status()["data"]["mark_waiting"], true);

    // Resume writes the open-elsewhere mark back once the server accepts it, clearing mark_waiting.
    remote.fail_playing_put.store(false, Ordering::SeqCst);
    let resumed = phone.resume();
    assert_eq!(resumed["ok"], true);
    assert_eq!(resumed["data"]["attempted"], true);
    assert_eq!(resumed["data"]["mark_waiting"], false);
    assert!(
        mem.get(&playing_path).is_ok(),
        "resume must restore open-elsewhere mark"
    );

    // A second resume with mark_waiting == false touches no network even if remote is offline.
    remote.offline.store(true, Ordering::SeqCst);
    let idle_resume = phone.resume();
    assert_eq!(idle_resume["data"]["attempted"], false);
    remote.offline.store(false, Ordering::SeqCst);

    // Sync now runs on `SyncNowSlot`'s background thread, refuses a concurrent start, and
    // updates `session_status`.
    phone.write_save("v3-sync-now");
    remote.arm_put_gate();
    let started = phone.sync_now();
    assert_eq!(started["ok"], true);
    assert_eq!(started["data"]["started"], true);
    remote.wait_until_put_blocked();

    let busy_status = phone.session_status();
    assert_eq!(busy_status["data"]["ready"], "busy");
    assert_eq!(busy_status["data"]["ready_code"], 3);
    assert_eq!(busy_status["data"]["outcome"], "running");
    assert_eq!(busy_status["data"]["outcome_code"], -1);

    let second = phone.sync_now();
    assert_eq!(second["data"]["started"], false);

    remote.release_put_gate();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = phone.session_status();
        if st["data"]["outcome_code"] != -1 {
            assert_eq!(st["data"]["outcome"], "synced");
            assert_eq!(st["data"]["outcome_code"], 1);
            assert_eq!(st["data"]["ready"], "ready");
            break;
        }
        assert!(Instant::now() < deadline, "sync_now did not finish");
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        mem.get(&playing_path).is_ok(),
        "sync_now is a checkpoint and must keep open-elsewhere mark"
    );

    // `after_game` (3000 ms bound) uploads v4, clears the open-elsewhere mark, and resets play
    // state so a subsequent `onDestroy` (`after_game`) does not push a second time.
    phone.write_save("v4-on-destroy");
    let ended = phone.after_game(3000);
    assert_eq!(ended["ok"], true);
    assert_eq!(ended["command"], "session-after-game");
    assert_eq!(ended["data"]["state"], "done");
    assert_eq!(ended["data"]["action"], "pushed");
    assert!(
        mem.get(&playing_path).is_err(),
        "after_game must clear open-elsewhere mark"
    );
    assert_eq!(phone.after_game(3000)["data"]["state"], "not_booted");

    // Verify another device pulls v4 cleanly with no held prompt.
    let deck = Device::new("verify-deck");
    deck.init(remote.clone());
    deck.setup("steam-deck");
    let deck_ask = FakeAsk::new(vec![]);
    assert_eq!(deck.before_game(&deck_ask)["data"]["start"], "synced");
    assert!(deck_ask.kinds().is_empty());
    assert_eq!(deck.read_save(), "v4-on-destroy");
}

#[test]
fn after_game_reuses_bounded_slot_reports_late_and_taken_and_preserves_push_waiting() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    let phone = Device::new("bounded-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("v1");
    let ask = FakeAsk::new(vec![]);
    assert_eq!(phone.before_game(&ask)["data"]["start"], "synced");

    phone.write_save("v2-slow-final");
    remote.arm_put_gate();
    let late = phone.after_game(80);
    assert_eq!(late["ok"], true);
    assert_eq!(late["data"]["state"], "late");
    assert_eq!(
        phone.session_status()["data"]["push_waiting"],
        true,
        "push_waiting must be durably raised before after_game returns late"
    );

    // While the late final push still holds `session::run_bounded`, a second `after_game` AND
    // `save_relay_push_bounded` see the same slot as `"taken"`.
    let taken_session = phone.after_game(500);
    assert_eq!(taken_session["data"]["state"], "taken");
    let taken_raw = envelope(unsafe {
        save_relay_push_bounded(
            c(MANIFEST).as_ptr(),
            phone.saves_c().as_ptr(),
            std::ptr::null(),
            500,
        )
    });
    assert_eq!(taken_raw["data"]["state"], "taken");

    remote.release_put_gate();
    wait_for_final_push_free(&phone);
    assert_eq!(phone.session_status()["data"]["push_waiting"], false);
}

#[test]
fn final_push_meeting_busy_behind_checkpoint_leaves_push_waiting_for_next_before_game() {
    let _serial = serial_slots();
    lock::set_wait_for_tests(Some(Duration::from_millis(50)));
    struct ResetWait;
    impl Drop for ResetWait {
        fn drop(&mut self) {
            lock::set_wait_for_tests(None);
        }
    }
    let _reset = ResetWait;

    let mem = std::sync::Arc::new(MemoryRemote::new());
    let remote = ControllableRemote::new(mem.clone());

    let phone = Device::new("busy-final-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("v1");
    assert_eq!(
        phone.before_game(&FakeAsk::new(vec![]))["data"]["start"],
        "synced"
    );

    // Start a checkpoint via `sync_now` that blocks mid-upload while holding the per-game OS lock.
    phone.write_save("v2-checkpoint");
    remote.arm_put_gate();
    assert_eq!(phone.sync_now()["data"]["started"], true);
    remote.wait_until_put_blocked();

    // Newer save written right before `after_game`; `after_game` marks push_waiting and hits Busy.
    phone.write_save("v3-quit-save");
    let busy = phone.after_game(2000);
    assert_eq!(busy["ok"], false);
    assert_eq!(busy["error"]["code"], "busy");
    assert_eq!(phone.session_status()["data"]["push_waiting"], true);

    // Let the older checkpoint finish; next `before_game` must still upload `v3-quit-save`.
    remote.release_put_gate();
    let deadline = Instant::now() + Duration::from_secs(5);
    while phone.session_status()["data"]["outcome_code"] == -1 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(15));
    }

    assert_eq!(
        phone.before_game(&FakeAsk::new(vec![]))["data"]["start"],
        "synced"
    );
    assert_eq!(phone.session_status()["data"]["push_waiting"], false);
    assert_eq!(phone.after_game(3000)["data"]["state"], "done");

    let deck = Device::new("busy-verify-deck");
    deck.init(remote.clone());
    deck.setup("steam-deck");
    assert_eq!(
        deck.before_game(&FakeAsk::new(vec![]))["data"]["start"],
        "synced"
    );
    assert_eq!(deck.read_save(), "v3-quit-save");
}

#[test]
fn null_and_invalid_arguments_return_usage_envelopes_without_panicking() {
    let _serial = serial_slots();
    let mem = std::sync::Arc::new(MemoryRemote::new());
    let dev = Device::new("null-checks");
    dev.init(mem);
    let m = c(MANIFEST);
    let s = dev.saves_c();
    let null = std::ptr::null();

    for (env, cmd) in [
        (
            envelope(unsafe {
                save_relay_session_before_game(
                    null,
                    s.as_ptr(),
                    Some(fake_ask_cb),
                    std::ptr::null_mut(),
                )
            }),
            "session-before-game",
        ),
        (
            envelope(unsafe {
                save_relay_session_before_game(
                    m.as_ptr(),
                    null,
                    Some(fake_ask_cb),
                    std::ptr::null_mut(),
                )
            }),
            "session-before-game",
        ),
        (
            envelope(unsafe {
                save_relay_session_before_game(m.as_ptr(), s.as_ptr(), None, std::ptr::null_mut())
            }),
            "session-before-game",
        ),
        (
            envelope(unsafe { save_relay_session_after_game(null, s.as_ptr(), 3000) }),
            "session-after-game",
        ),
        (
            envelope(unsafe { save_relay_session_background(null, s.as_ptr()) }),
            "session-background",
        ),
        (
            envelope(unsafe { save_relay_session_resume(m.as_ptr(), null) }),
            "session-resume",
        ),
        (
            envelope(unsafe { save_relay_session_sync_now(null, s.as_ptr()) }),
            "session-sync-now",
        ),
        (
            envelope(unsafe { save_relay_session_status(m.as_ptr(), null) }),
            "session-status",
        ),
    ] {
        assert_eq!(env["ok"], false, "expected failure for {cmd}: {env}");
        assert_eq!(env["command"], cmd);
        assert_eq!(env["error"]["code"], "usage");
    }
}

/// A deck with the game open (its mark is up) and a phone that is held by it.
fn held_pair(label: &str) -> (std::sync::Arc<ControllableRemote>, Device, Device) {
    let remote = ControllableRemote::new(std::sync::Arc::new(MemoryRemote::new()));
    let deck = Device::new(&format!("{label}-deck"));
    deck.init(remote.clone());
    deck.setup("steam-deck");
    deck.write_save("deck-open-save");
    let ask = FakeAsk::new(vec![]);
    assert_eq!(deck.before_game(&ask)["data"]["start"], "synced");
    let phone = Device::new(&format!("{label}-phone"));
    phone.init(remote.clone());
    phone.setup("android-phone");
    (remote, deck, phone)
}

/// The launch ended without a sync: an error envelope, no play session, nothing pulled.
fn assert_cancelled(phone: &Device, res: &Value) {
    assert_eq!(res["ok"], false, "{res}");
    assert_eq!(res["error"]["code"], "cancelled", "{res}");
    assert!(!phone.saves().join("island.sav").exists(), "pulled");
    assert_eq!(phone.session_status()["data"]["booted"], false);
    assert_eq!(phone.after_game(0)["data"]["state"], "not_booted");
}

/// The open-elsewhere mark still names the deck: the phone never marked the game as open.
fn assert_mark_is_the_decks(remote: &ControllableRemote) {
    let layout = Layout::new("save-relay").unwrap();
    let dir = layout.game_dir("session-game");
    let (mark, _) = remote.inner.get(&format!("{dir}/playing.json")).unwrap();
    let mark = String::from_utf8(mark).unwrap();
    assert!(mark.contains("steam-deck"), "{mark}");
    assert!(!mark.contains("android-phone"), "{mark}");
}

#[test]
fn quit_reply_ends_before_game_without_a_sync_or_a_mark() {
    let _serial = serial_slots();
    let (remote, _deck, phone) = held_pair("quit");
    let ask = FakeAsk::new(vec![FakeAsk::answer("quit")]);
    let res = phone.before_game(&ask);
    assert_cancelled(&phone, &res);
    assert_eq!(ask.kinds(), ["held"]);
    assert_mark_is_the_decks(&remote);

    // Offline, then the network is back by the time the screen is torn down.
    remote.offline.store(true, Ordering::SeqCst);
    let back = remote.clone();
    let ask = FakeAsk::new(vec![AskReply::Callback(Box::new(move |_| {
        back.offline.store(false, Ordering::SeqCst);
        Some(r#"{"answer":"quit"}"#.to_string())
    }))]);
    let res = phone.before_game(&ask);
    assert_cancelled(&phone, &res);
    assert_eq!(ask.kinds(), ["blocked"]);
    assert_mark_is_the_decks(&remote);
}

#[test]
fn ten_null_replies_in_a_row_end_before_game() {
    let _serial = serial_slots();
    let (remote, _deck, phone) = held_pair("nulls");
    let mut replies: Vec<AskReply> = (0..10).map(|_| AskReply::Null).collect();
    // Only reached if the nulls did not end the launch.
    replies.push(FakeAsk::answer("play_anyway"));
    let ask = FakeAsk::new(replies);
    let res = phone.before_game(&ask);
    assert_cancelled(&phone, &res);
    assert_eq!(ask.kinds().len(), 10);
    assert_mark_is_the_decks(&remote);
}

#[test]
fn ten_null_replies_to_the_first_sign_in_do_not_start_the_game() {
    let _serial = serial_slots();
    let phone = Device::new("nulls-sign-in");
    phone.init(ControllableRemote::new(std::sync::Arc::new(
        MemoryRemote::new(),
    )));
    let ask = FakeAsk::new((0..10).map(|_| AskReply::Null).collect());
    assert_cancelled(&phone, &phone.before_game(&ask));
    assert_eq!(ask.kinds(), ["sign_in"; 10]);
}

/// The header's rule for an app that closes while a sync runs with no prompt up: `after_game`
/// at once is too early, and a second one after `before_game` returned clears mark and session.
#[test]
fn after_game_once_before_game_returned_clears_a_launch_the_app_closed_on() {
    let _serial = serial_slots();
    let (remote, _deck, phone) = held_pair("closed-mid-sync");
    let gated = remote.clone();
    let ask = FakeAsk::new(vec![AskReply::Callback(Box::new(move |_| {
        gated.arm_put_gate();
        Some(r#"{"answer":"play_anyway"}"#.to_string())
    }))]);
    let started = std::thread::scope(|scope| {
        let closing = scope.spawn(|| {
            remote.wait_until_put_blocked();
            let state = phone.after_game(3000)["data"]["state"].clone();
            remote.release_put_gate();
            state
        });
        let started = phone.before_game(&ask);
        assert_eq!(closing.join().unwrap(), "not_booted");
        started
    });
    assert_eq!(started["data"]["start"], "synced", "{started}");
    let mark = format!(
        "{}/playing.json",
        Layout::new("save-relay").unwrap().game_dir("session-game")
    );
    let (up, _) = remote.inner.get(&mark).unwrap();
    assert!(String::from_utf8(up).unwrap().contains("android-phone"));

    assert_eq!(phone.after_game(0)["ok"], true);
    assert!(remote.inner.get(&mark).is_err(), "the mark is still up");
    let status = phone.session_status();
    assert_eq!(status["data"]["booted"], false, "{status}");
    assert_eq!(status["data"]["push_waiting"], false, "{status}");

    // Only now the player presses Play again: that launch has its own play session and mark.
    assert_eq!(phone.before_game(&FakeAsk::new(vec![]))["ok"], true);
    assert_eq!(phone.session_status()["data"]["pulled"], true);
    let (up, _) = remote.inner.get(&mark).unwrap();
    assert!(String::from_utf8(up).unwrap().contains("android-phone"));
}

#[test]
fn fewer_null_replies_keep_the_players_choice_and_a_reply_restarts_the_count() {
    let _serial = serial_slots();
    let (_remote, _deck, phone) = held_pair("transient");
    let mut replies: Vec<AskReply> = (0..9).map(|_| AskReply::Null).collect();
    replies.push(FakeAsk::answer("check_again"));
    replies.extend((0..9).map(|_| AskReply::Null));
    replies.push(FakeAsk::answer("play_anyway"));
    let ask = FakeAsk::new(replies);
    let res = phone.before_game(&ask);
    assert_eq!(res["ok"], true, "{res}");
    assert_eq!(res["data"]["start"], "synced");
    assert_eq!(phone.read_save(), "deck-open-save");
    assert_eq!(ask.kinds().len(), 20);
}

#[test]
fn a_conflict_left_unanswered_ends_and_keeps_the_local_save() {
    let _serial = serial_slots();
    let remote = ControllableRemote::new(std::sync::Arc::new(MemoryRemote::new()));
    let deck = Device::new("gone-conflict-deck");
    deck.init(remote.clone());
    deck.setup("steam-deck");
    deck.write_save("deck-v1");
    // A plain push: no mark, so the phone meets the conflict and not a held game.
    let (m, saves) = (c(MANIFEST), deck.saves_c());
    let pushed = envelope(unsafe { save_relay_push(m.as_ptr(), saves.as_ptr(), std::ptr::null()) });
    assert_eq!(pushed["ok"], true);
    let phone = Device::new("gone-conflict-phone");
    phone.init(remote.clone());
    phone.setup("android-phone");
    phone.write_save("phone-local");

    for reply in [Some("quit"), None] {
        let count = if reply.is_some() { 1 } else { 10 };
        let mut replies: Vec<AskReply> = (0..count)
            .map(|_| reply.map_or(AskReply::Null, FakeAsk::answer))
            .collect();
        replies.push(FakeAsk::answer("server"));
        let ask = FakeAsk::new(replies);
        let res = phone.before_game(&ask);
        assert_eq!(res["error"]["code"], "cancelled", "{res}");
        assert_eq!(ask.kinds().len(), count);
        assert_eq!(phone.read_save(), "phone-local");
    }
}

#[test]
fn quit_on_a_sign_in_screen_does_not_start_the_game() {
    let _serial = serial_slots();
    let remote = ControllableRemote::new(std::sync::Arc::new(MemoryRemote::new()));
    let phone = Device::new("quit-sign-in");
    phone.init(remote.clone());
    let ask = FakeAsk::new(vec![FakeAsk::answer("quit")]);
    assert_cancelled(&phone, &phone.before_game(&ask));

    phone.setup("android-phone");
    remote.auth_failed.store(true, Ordering::SeqCst);
    let ask = FakeAsk::new(vec![FakeAsk::answer("quit")]);
    assert_cancelled(&phone, &phone.before_game(&ask));
    assert_eq!(ask.kinds(), ["sign_in"]);
}
