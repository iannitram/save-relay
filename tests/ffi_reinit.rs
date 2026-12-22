//! A second `save_relay_init` replaces the host on every thread (#866). In its own test binary:
//! it installs the process-wide host, as an app does.
#![cfg(feature = "ffi")]

use save_relay::ffi::*;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};

unsafe extern "C" fn cred_get(
    _: *mut c_void,
    _: *const c_char,
    _: *mut u8,
    _: usize,
    _: *mut usize,
) -> c_int {
    1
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
    static FIRST: AtomicUsize = AtomicUsize::new(0);
    static SECOND: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!("sr-ffi-reinit-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let folder = CString::new(root.to_str().unwrap()).unwrap();

    init(&folder, &FIRST);
    reach_for_the_server();
    let before = FIRST.load(Ordering::SeqCst);
    assert!(before > 0);

    std::thread::scope(|scope| {
        scope.spawn(|| init(&folder, &SECOND));
    });
    reach_for_the_server();
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(
        FIRST.load(Ordering::SeqCst),
        before,
        "the replaced host was called"
    );
    assert!(SECOND.load(Ordering::SeqCst) > 0);
}
