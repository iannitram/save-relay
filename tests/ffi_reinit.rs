//! A second `save_relay_init` replaces the host on every thread (#866). In its own test binary:
//! it installs the process-wide host, as an app does.
#![cfg(feature = "ffi")]

use save_relay::ffi::*;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Both tests install the process-wide host.
static SERIAL: Mutex<()> = Mutex::new(());

unsafe extern "C" fn cred_get(
    _: *mut c_void,
    _: *const c_char,
    _: *mut u8,
    _: usize,
    _: *mut usize,
) -> c_int {
    1
}

extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

/// A scratch folder, removed when the test ends or panics.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The player closes the first-start sign-in: the game starts with sync off.
unsafe extern "C" fn ask_cancel(_: *mut c_void, _: *const c_char) -> *mut c_char {
    let bytes = br#"{"answer":"cancel"}"#;
    let ptr = malloc(bytes.len() + 1).cast::<u8>();
    assert!(!ptr.is_null(), "malloc failed");
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    *ptr.add(bytes.len()) = 0;
    ptr.cast::<c_char>()
}

unsafe extern "C" fn cred_set(_: *mut c_void, _: *const c_char, _: *const c_char) -> c_int {
    0
}

unsafe extern "C" fn cred_delete(_: *mut c_void, _: *const c_char) -> c_int {
    0
}

/// `user_data` is the host's request counter; there is no network.
unsafe extern "C" fn http(
    user_data: *mut c_void,
    _: *const SaveRelayHttpRequest,
    _: *mut SaveRelayHttpSink,
) -> c_int {
    (*(user_data as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst);
    7
}

fn envelope(raw: *mut c_char) -> serde_json::Value {
    let text = unsafe { CStr::from_ptr(raw).to_str().unwrap().to_owned() };
    unsafe { save_relay_free(raw) };
    serde_json::from_str(&text).unwrap()
}

fn init(folder: &CStr, requests: &'static AtomicUsize) {
    let host = SaveRelayHost {
        user_data: requests as *const AtomicUsize as *mut c_void,
        home: folder.as_ptr(),
        data: folder.as_ptr(),
        config: folder.as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(cred_get),
        cred_set: Some(cred_set),
        cred_delete: Some(cred_delete),
        http: Some(http),
    };
    assert_eq!(envelope(unsafe { save_relay_init(&host) })["ok"], true);
}

/// Sign in to a server nobody answers: one request through the current host's callback.
fn reach_for_the_server() {
    let text = |t: &str| CString::new(t).unwrap();
    let (server, user, password) = (
        text("https://cloud.example.test"),
        text("player"),
        text("app-password"),
    );
    let answer = envelope(unsafe {
        save_relay_setup(
            server.as_ptr(),
            user.as_ptr(),
            password.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
        )
    });
    assert_eq!(answer["ok"], false, "{answer}");
}

#[test]
fn a_thread_that_called_init_uses_the_host_another_thread_installed_later() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    static FIRST: AtomicUsize = AtomicUsize::new(0);
    static SECOND: AtomicUsize = AtomicUsize::new(0);
    let scratch =
        Scratch(std::env::temp_dir().join(format!("sr-ffi-reinit-{}", std::process::id())));
    let root = &scratch.0;
    std::fs::create_dir_all(root).unwrap();
    let folder = CString::new(root.to_str().unwrap()).unwrap();

    init(&folder, &FIRST);
    reach_for_the_server();
    let before = FIRST.load(Ordering::SeqCst);
    assert!(before > 0);

    std::thread::scope(|scope| {
        scope.spawn(|| init(&folder, &SECOND));
    });
    reach_for_the_server();

    assert_eq!(
        FIRST.load(Ordering::SeqCst),
        before,
        "the replaced host was called"
    );
    assert!(SECOND.load(Ordering::SeqCst) > 0);
}

/// A second init while a game runs must not lose its play session: the final push at quit would
/// answer "not_booted" and leave the mark up.
#[test]
fn a_running_game_keeps_its_play_session_when_init_is_called_again() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    static REQUESTS: AtomicUsize = AtomicUsize::new(0);
    let scratch =
        Scratch(std::env::temp_dir().join(format!("sr-ffi-reinit-play-{}", std::process::id())));
    let root = &scratch.0;
    let folder = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        CString::new(path.to_str().unwrap()).unwrap()
    };
    let (app, other, saves) = (folder("app"), folder("other"), folder("saves"));
    let manifest = c"{\"format\":1,\"id\":\"reinit-game\",\"name\":\"Reinit\",\"saves\":{},\"saves_from\":\"launcher\",\"include\":[\"*.sav\"]}";
    let booted = || {
        let status =
            envelope(unsafe { save_relay_session_status(manifest.as_ptr(), saves.as_ptr()) });
        status["data"]["booted"].as_bool().unwrap()
    };

    init(&app, &REQUESTS);
    let started = envelope(unsafe {
        save_relay_session_before_game(
            manifest.as_ptr(),
            saves.as_ptr(),
            Some(ask_cancel),
            std::ptr::null_mut(),
        )
    });
    assert_eq!(started["data"]["start"], "sync_off", "{started}");

    // Other folders are another setup: the game did not start there.
    init(&other, &REQUESTS);
    assert!(!booted());

    init(&app, &REQUESTS);
    assert!(!booted(), "forgotten with the folders");
    let started = envelope(unsafe {
        save_relay_session_before_game(
            manifest.as_ptr(),
            saves.as_ptr(),
            Some(ask_cancel),
            std::ptr::null_mut(),
        )
    });
    assert_eq!(started["ok"], true, "{started}");
    std::thread::scope(|scope| {
        scope.spawn(|| init(&app, &REQUESTS));
    });
    assert!(booted());
    let ended =
        envelope(unsafe { save_relay_session_after_game(manifest.as_ptr(), saves.as_ptr(), 0) });
    assert_eq!(ended["data"]["state"], "sync_off", "{ended}");
    assert!(!booted());
}
