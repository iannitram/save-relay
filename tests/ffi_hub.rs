// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT; see
// NOTICE): crates/runtime/src/hub_android.rs.
//! Integration tests for the phone home-network hub C interface (`#532`, `#534`), exercised both
//! with `--features ffi` (without `hub`) and `--features ffi,hub` (with or without default `http`
//! and `keyring` features).
#![cfg(feature = "ffi")]

use save_relay::ffi::*;
use serde_json::Value;
#[cfg(feature = "hub")]
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Mutex, Once};

/// Process-wide FFI tests serialize through `SERIAL` because `HOST`, `PENDING_HUB_PAIR`,
/// `DOWNLOAD`, and `GAME_FILES_PROGRESS` are process-global slots.
static SERIAL: Mutex<()> = Mutex::new(());

/// Install a once-per-process panic hook that logs only the integer source line in `tests/ffi_hub.rs`
/// (never paths, hostnames, addresses, or values) as a CI annotation if an assertion ever panics.
fn install_line_panic_marker() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(loc) = info.location() {
                let tag = if loc.file().ends_with("ffi_hub.rs") {
                    "tests/ffi_hub.rs"
                } else {
                    "external"
                };
                println!(
                    "::error file=tests/ffi_hub.rs,line={}::ffi_hub panic at {}:{}",
                    loc.line(),
                    tag,
                    loc.line()
                );
            }
            previous(info);
        }));
    });
}

/// Per-host in-memory credential map passed via `SaveRelayHost.user_data`.
#[cfg(feature = "hub")]
#[derive(Default)]
struct MapCreds(Mutex<HashMap<String, String>>);

/// `SaveRelayHost.cred_get` backed by [`MapCreds`] (or returning not-found when `user_data` is null).
unsafe extern "C" fn test_cred_get(
    user_data: *mut c_void,
    account: *const c_char,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    if user_data.is_null() {
        return 1;
    }
    #[cfg(feature = "hub")]
    {
        let store = &*(user_data as *const MapCreds);
        let key = CStr::from_ptr(account).to_str().unwrap();
        let map = store.0.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(key) {
            Some(secret) if secret.len() <= cap => {
                std::ptr::copy_nonoverlapping(secret.as_ptr(), buf, secret.len());
                *len = secret.len();
                0
            }
            Some(_) => 2,
            None => 1,
        }
    }
    #[cfg(not(feature = "hub"))]
    {
        let _ = (account, buf, cap, len);
        1
    }
}

/// `SaveRelayHost.cred_set` backed by [`MapCreds`].
unsafe extern "C" fn test_cred_set(
    user_data: *mut c_void,
    account: *const c_char,
    secret: *const c_char,
) -> c_int {
    if user_data.is_null() {
        return 0;
    }
    #[cfg(feature = "hub")]
    {
        let store = &*(user_data as *const MapCreds);
        let key = CStr::from_ptr(account).to_str().unwrap().to_owned();
        let val = CStr::from_ptr(secret).to_str().unwrap().to_owned();
        store
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, val);
    }
    #[cfg(not(feature = "hub"))]
    {
        let _ = (account, secret);
    }
    0
}

/// `SaveRelayHost.cred_delete` backed by [`MapCreds`].
unsafe extern "C" fn test_cred_delete(user_data: *mut c_void, account: *const c_char) -> c_int {
    if user_data.is_null() {
        return 0;
    }
    #[cfg(feature = "hub")]
    {
        let store = &*(user_data as *const MapCreds);
        let key = CStr::from_ptr(account).to_str().unwrap();
        store
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
    #[cfg(not(feature = "hub"))]
    {
        let _ = account;
    }
    0
}

/// Unused `SaveRelayHost.http` callback for hub tests (hub transport runs over home-network TCP, never `http`).
unsafe extern "C" fn unused_http(
    _: *mut c_void,
    _: *const SaveRelayHttpRequest,
    _: *mut SaveRelayHttpSink,
) -> c_int {
    9
}

/// Build a `CString` from a NUL-free Rust `&str`.
fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

/// Consume a `*mut c_char` returned by `save_relay_*`, free it with `save_relay_free`, and parse JSON.
fn envelope(pointer: *mut c_char) -> Value {
    assert!(!pointer.is_null(), "save_relay_* returned a null pointer");
    let line = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .expect("envelope must be valid UTF-8")
        .to_owned();
    unsafe { save_relay_free(pointer) };
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON `{line}`: {e}"))
}

/// Verify `save_relay_hub_version()` is callable before `save_relay_init` and matches `HUB_ABI_VERSION`,
/// while `save_relay_interface_version()` remains `1` (ADR 0007).
#[test]
fn hub_version_is_callable_before_init_and_matches_feature_gate() {
    install_line_panic_marker();
    assert_eq!(save_relay_interface_version(), 1);
    let expected = if cfg!(feature = "hub") { 1 } else { 0 };
    assert_eq!(HUB_ABI_VERSION, expected);
    assert_eq!(save_relay_hub_version(), expected);
}

static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Self-cleaning temporary test directory (#768).
struct TempDir(std::path::PathBuf);

impl TempDir {
    /// Create a fresh unique directory under `std::env::temp_dir()`.
    fn new(tag: &str) -> Self {
        let n = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "save-relay-ffi-hub-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// Join a relative path under this temporary root.
    #[cfg(feature = "hub")]
    fn join(&self, rel: impl AsRef<std::path::Path>) -> std::path::PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempDir {
    /// Remove the temporary test folder on scope exit or panic unwind.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Verify that when built without `hub`, every `save_relay_hub_*` JSON function still links and
/// returns `{"ok":false,"error":{"code":"hub","message":"built without the hub feature"}}` (#532).
#[cfg(not(feature = "hub"))]
#[test]
fn without_hub_feature_every_hub_call_links_and_answers_code_hub() {
    install_line_panic_marker();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new("no-hub");
    let p_str = c(tmp.0.to_str().unwrap());
    let native = SaveRelayHost {
        user_data: std::ptr::null_mut(),
        home: p_str.as_ptr(),
        data: p_str.as_ptr(),
        config: p_str.as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(test_cred_get),
        cred_set: Some(test_cred_set),
        cred_delete: Some(test_cred_delete),
        http: Some(unused_http),
    };
    assert_eq!(envelope(unsafe { save_relay_init(&native) })["ok"], true);

    let app = c("demo-game");
    let addr = c("127.0.0.1:4123");
    let hub = c("desk");
    let dest = c("/tmp/dest");
    let state = c("/tmp/state");

    let cases = [
        (
            "hub-find",
            envelope(unsafe { save_relay_hub_discover(app.as_ptr(), 0) }),
        ),
        (
            "hub-paired",
            envelope(unsafe { save_relay_hub_paired(app.as_ptr()) }),
        ),
        (
            "hub-pair",
            envelope(unsafe {
                save_relay_hub_pair_start(app.as_ptr(), addr.as_ptr(), hub.as_ptr())
            }),
        ),
        ("hub-pair", envelope(save_relay_hub_pair_finish(1))),
        (
            "hub-pull",
            envelope(unsafe {
                save_relay_hub_pull(app.as_ptr(), addr.as_ptr(), dest.as_ptr(), state.as_ptr())
            }),
        ),
    ];

    for (expected_cmd, ans) in cases {
        assert_eq!(ans["ok"], false, "{ans}");
        assert_eq!(ans["command"], expected_cmd, "{ans}");
        assert_eq!(ans["error"]["code"], "hub", "{ans}");
        assert_eq!(
            ans["error"]["message"], "built without the hub feature",
            "{ans}"
        );
    }
}

#[cfg(feature = "hub")]
mod with_hub {
    use super::*;
    use save_relay::creds::{hub_account, MemoryStore};
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::{
        publish, serve_files, FilesWire, HostConfig, HubHost, Peer, Stream, CHUNK_SIZE, HUB_FILE,
        PEERS_FILE,
    };
    use save_relay::local::{GameRecord, LocalStore};
    use save_relay::manifest::Manifest;
    use save_relay::platform::{AppDirs, PathVars};
    use std::fs;
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar};
    use std::time::{Duration, Instant};

    /// Initialized FFI host fixture holding its folder `CString`s and `'static` `MapCreds`
    /// (`creds` is leaked on purpose like `tests/ffi.rs` because `HOST` and `THREAD_HOST` keep
    /// `user_data` across tests for the lifetime of the test process).
    struct HostFixture {
        root: TempDir,
        creds: &'static MapCreds,
        _c_paths: [CString; 3],
    }

    impl HostFixture {
        /// Create `home`, `data`, `config` folders under a fresh `TempDir` and call `save_relay_init`.
        fn init(tag: &str) -> Self {
            install_line_panic_marker();
            let root = TempDir::new(tag);
            let home = root.join("home");
            let data = root.join("data");
            let config = root.join("config");
            for dir in [&home, &data, &config] {
                fs::create_dir_all(dir).unwrap();
            }
            let c_paths = [
                c(home.to_str().unwrap()),
                c(data.to_str().unwrap()),
                c(config.to_str().unwrap()),
            ];
            let creds: &'static MapCreds = Box::leak(Box::new(MapCreds::default()));
            let native = SaveRelayHost {
                user_data: (creds as *const MapCreds as *mut MapCreds).cast::<c_void>(),
                home: c_paths[0].as_ptr(),
                data: c_paths[1].as_ptr(),
                config: c_paths[2].as_ptr(),
                documents: std::ptr::null(),
                cred_get: Some(test_cred_get),
                cred_set: Some(test_cred_set),
                cred_delete: Some(test_cred_delete),
                http: Some(unused_http),
            };
            set_hub_wait_ms_for_tests(Some(0));
            let ans = envelope(unsafe { save_relay_init(&native) });
            assert_eq!(ans["ok"], true, "save_relay_init failed: {ans}");
            Self {
                root,
                creds,
                _c_paths: c_paths,
            }
        }

        /// Build a raw `SaveRelayHost` struct pointing at this fixture's paths and credentials.
        fn raw_host(&self) -> SaveRelayHost {
            SaveRelayHost {
                user_data: (self.creds as *const MapCreds as *mut MapCreds).cast::<c_void>(),
                home: self._c_paths[0].as_ptr(),
                data: self._c_paths[1].as_ptr(),
                config: self._c_paths[2].as_ptr(),
                documents: std::ptr::null(),
                cred_get: Some(test_cred_get),
                cred_set: Some(test_cred_set),
                cred_delete: Some(test_cred_delete),
                http: Some(unused_http),
            }
        }

        /// Return `<data>/save-relay/hub/<app_id>` inside this fixture.
        fn app_hub_dir(&self, app_id: &str) -> PathBuf {
            self.root
                .join("data")
                .join("save-relay")
                .join("hub")
                .join(app_id)
        }

        /// Read a stored secret from this fixture's credential callback map.
        fn secret(&self, account: &str) -> Option<String> {
            self.creds
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(account)
                .cloned()
        }
    }

    /// Generate deterministic payload bytes of `len` starting from `seed`.
    fn payload(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    /// Verify zero-timeout discovery, unpaired `save_relay_hub_paired`, and argument validation (#532).
    #[test]
    fn discover_zero_timeout_unpaired_state_and_argument_validation_work_offline() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let fx = HostFixture::init("validation");
        let app = c("demo-game");

        // Zero-timeout discover validates app_id and returns an empty list without starting mDNS.
        let found = envelope(unsafe { save_relay_hub_discover(app.as_ptr(), 0) });
        assert_eq!(found["ok"], true, "{found}");
        assert_eq!(found["command"], "hub-find");
        assert_eq!(found["data"]["hubs"], serde_json::json!([]));

        // Offline paired query when unpaired returns empty hub_name/hub_address and no peers.
        let paired = envelope(unsafe { save_relay_hub_paired(app.as_ptr()) });
        assert_eq!(paired["ok"], true, "{paired}");
        assert_eq!(paired["command"], "hub-paired");
        assert_eq!(paired["data"]["app_id"], "demo-game");
        assert_eq!(paired["data"]["hub_name"], "");
        assert_eq!(paired["data"]["hub_address"], "");
        assert_eq!(paired["data"]["peers"], serde_json::json!([]));

        // Null and malformed app_ids are rejected with `usage`.
        let null_disc = envelope(unsafe { save_relay_hub_discover(std::ptr::null(), 0) });
        assert_eq!(null_disc["ok"], false);
        assert_eq!(null_disc["error"]["code"], "usage");

        for bad_app in ["", "UpperCase", "../escape", "-leading"] {
            let bad_c = c(bad_app);
            let res = envelope(unsafe { save_relay_hub_discover(bad_c.as_ptr(), 0) });
            assert_eq!(res["ok"], false, "{bad_app}: {res}");
            assert_eq!(res["error"]["code"], "usage", "{bad_app}: {res}");

            let res_paired = envelope(unsafe { save_relay_hub_paired(bad_c.as_ptr()) });
            assert_eq!(res_paired["ok"], false, "{bad_app}: {res_paired}");
            assert_eq!(
                res_paired["error"]["code"], "usage",
                "{bad_app}: {res_paired}"
            );
        }

        // Public / port-0 / non-socket addresses and bad hub names are rejected before opening TCP.
        for (addr, hub_name) in [
            ("8.8.8.8:4123", "desk"),
            ("1.1.1.1:9000", "desk"),
            ("[::ffff:192.168.1.10]:4123", "desk"),
            ("127.0.0.1:0", "desk"),
            ("0.0.0.0:4123", "desk"),
            ("not-an-addr", "desk"),
            ("127.0.0.1:4123", ""),
            ("127.0.0.1:4123", "bad/hub"),
            ("127.0.0.1:4123", "bad..hub"),
        ] {
            let addr_c = c(addr);
            let hub_c = c(hub_name);
            let res = envelope(unsafe {
                save_relay_hub_pair_start(app.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
            });
            assert_eq!(res["ok"], false, "{addr} / {hub_name}: {res}");
            assert_eq!(res["command"], "hub-pair");
            assert_eq!(res["error"]["code"], "usage", "{addr} / {hub_name}: {res}");
        }
        assert!(!fx.app_hub_dir("demo-game").exists());

        // Finishing with no pending pairing fails with `hub`.
        let no_pending = envelope(save_relay_hub_pair_finish(1));
        assert_eq!(no_pending["ok"], false, "{no_pending}");
        assert_eq!(no_pending["command"], "hub-pair");
        assert_eq!(no_pending["error"]["code"], "hub");
    }

    /// Verify two-step `pair_start` / `pair_finish`: replacing an unanswered first attempt with a
    /// second `pair_start`, declining via `pair_finish(0)`, and confirming via `pair_finish(1)` (#532).
    #[test]
    fn two_step_pair_start_replaces_unanswered_declines_cleanly_and_accepts() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let fx = HostFixture::init("pair");
        let hub_root = TempDir::new("hub-server");
        let hub_store = Arc::new(MemoryStore::new());
        let target = HostOs::current().expect("supported test HostOs");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: "demo-game".into(),
                name: "studio-pc".into(),
                targets: vec![target],
                hub_dir: hub_root.join("hub"),
                store: hub_store,
                files: None,
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        let addr_str = hub.address().to_string();
        let app_c = c("demo-game");
        let addr_c = c(&addr_str);
        let hub_c = c("studio-pc");

        // 1. Start pairing attempt #1 and verify 6-digit challenge matches the hub's screen.
        let started1 = envelope(unsafe {
            save_relay_hub_pair_start(app_c.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
        });
        assert_eq!(started1["ok"], true, "{started1}");
        assert_eq!(started1["command"], "hub-pair");
        let digits1 = started1["data"]["digits"].as_str().unwrap();
        assert_eq!(digits1.len(), 6);
        assert!(digits1.chars().all(|ch| ch.is_ascii_digit()));
        let waiting1 = hub
            .wait_for_pairing(Duration::from_secs(10))
            .expect("hub should show waiting device #1");
        assert_eq!(waiting1.digits, digits1);

        // 2. A second `pair_start` without answering #1 ends #1 as Back first, so the hub releases
        //    waiting1 and accepts attempt #2 without answering Busy!
        let started2 = envelope(unsafe {
            save_relay_hub_pair_start(app_c.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
        });
        assert_eq!(started2["ok"], true, "second pair_start failed: {started2}");
        let digits2 = started2["data"]["digits"].as_str().unwrap();
        assert_eq!(digits2.len(), 6);
        let waiting2 = hub
            .wait_for_pairing(Duration::from_secs(10))
            .expect("hub should show waiting device #2");
        assert_eq!(waiting2.digits, digits2);

        // 3. Decline attempt #2 as Back (`accept = 0`): writes nothing to creds, peers.json, or hub.json.
        let declined = envelope(save_relay_hub_pair_finish(0));
        assert_eq!(declined["ok"], false, "{declined}");
        assert_eq!(declined["command"], "hub-pair");
        assert_eq!(declined["error"]["code"], "hub");
        assert!(fx.secret(&hub_account("demo-game", "studio-pc")).is_none());
        assert!(!fx.app_hub_dir("demo-game").join(PEERS_FILE).exists());
        assert!(!fx.app_hub_dir("demo-game").join(HUB_FILE).exists());

        let clear_deadline = Instant::now() + Duration::from_secs(5);
        while hub.status().waiting.is_some() && Instant::now() < clear_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(hub.status().waiting.is_none());

        // 4. Start attempt #3 and confirm on both hub and phone (`accept = 1`).
        let started3 = envelope(unsafe {
            save_relay_hub_pair_start(app_c.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
        });
        assert_eq!(started3["ok"], true, "third pair_start failed: {started3}");
        let digits3 = started3["data"]["digits"].as_str().unwrap();
        let waiting3 = hub
            .wait_for_pairing(Duration::from_secs(10))
            .expect("hub should show waiting device #3");
        assert_eq!(waiting3.digits, digits3);
        assert!(hub.answer_pairing(waiting3.id, true));

        let finished = envelope(save_relay_hub_pair_finish(1));
        assert_eq!(finished["ok"], true, "pair_finish(1) failed: {finished}");
        assert_eq!(finished["command"], "hub-pair");
        assert_eq!(finished["data"]["app_id"], "demo-game");
        assert_eq!(finished["data"]["hub"], "studio-pc");
        assert_eq!(finished["data"]["address"], addr_str);

        // Key is in HostCreds only (64 lowercase hex chars), never in peers.json!
        let stored_key = fx
            .secret(&hub_account("demo-game", "studio-pc"))
            .expect("pairing key stored in HostCreds");
        assert_eq!(stored_key.len(), 64);
        assert!(stored_key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        let peers_raw = fs::read_to_string(fx.app_hub_dir("demo-game").join(PEERS_FILE)).unwrap();
        assert_eq!(peers_raw, r#"["studio-pc"]"#);
        assert!(!peers_raw.contains(&stored_key));

        // Offline `save_relay_hub_paired` now reports the paired hub and peer list.
        let paired = envelope(unsafe { save_relay_hub_paired(app_c.as_ptr()) });
        assert_eq!(paired["ok"], true, "{paired}");
        assert_eq!(paired["data"]["hub_name"], "studio-pc");
        assert_eq!(paired["data"]["hub_address"], addr_str);
        assert_eq!(paired["data"]["peers"], serde_json::json!(["studio-pc"]));

        hub.stop();
    }

    /// Verify `save_relay_hub_pull` installs arbitrary manifest files, reuses matching files in
    /// `dest_dir`, protects remembered save folders and save-relay's own folders, and resolves a
    /// null `address` from `hub.json` (#534).
    #[test]
    fn hub_pull_installs_manifest_reuses_existing_files_protects_saves_and_resolves_null_address() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let fx = HostFixture::init("pull-basic");
        let hub_root = TempDir::new("pull-hub");
        let hub_dir = hub_root.join("hub");
        let src_dir = hub_root.join("prepared");
        fs::create_dir_all(src_dir.join("nested/dir")).unwrap();

        let romfs = payload(0x11, 90_000);
        let shader = payload(0x22, 12_345);
        let custom = b"arbitrary-manifest-driven-asset\n".to_vec();
        fs::write(src_dir.join("romfs.pak"), &romfs).unwrap();
        fs::write(src_dir.join("nested/dir/shader.bin"), &shader).unwrap();
        fs::write(src_dir.join("custom_mod.txt"), &custom).unwrap();

        let target = HostOs::current().expect("supported test HostOs");
        publish::publish(
            &hub_dir,
            "demo-game",
            target,
            &src_dir,
            Some("build-20261214"),
        )
        .unwrap();

        let hub_store = Arc::new(MemoryStore::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: "demo-game".into(),
                name: "build-box".into(),
                targets: vec![target],
                hub_dir: hub_dir.clone(),
                store: hub_store,
                files: Some(HostConfig::published_files(hub_dir, "demo-game")),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        let addr_str = hub.address().to_string();
        let app_c = c("demo-game");
        let addr_c = c(&addr_str);
        let hub_c = c("build-box");

        // Pair the phone with the hub.
        let started = envelope(unsafe {
            save_relay_hub_pair_start(app_c.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
        });
        assert_eq!(started["ok"], true, "{started}");
        let waiting = hub.wait_for_pairing(Duration::from_secs(10)).unwrap();
        assert!(hub.answer_pairing(waiting.id, true));
        assert_eq!(envelope(save_relay_hub_pair_finish(1))["ok"], true);

        // Register a remembered save-sync game folder so `protected_saves` guards it.
        let saves_dir = fx.root.join("saves-demo");
        fs::create_dir_all(&saves_dir).unwrap();
        fs::write(saves_dir.join("island.sav"), b"precious-save").unwrap();
        let vars = PathVars {
            home: fx.root.join("home"),
            data: fx.root.join("data"),
            config: fx.root.join("config"),
            documents: None,
        };
        let local_store = LocalStore::new(AppDirs::from_vars(&vars));
        let manifest = Manifest::from_json(
            r#"{"format":1,"id":"demo-saves","name":"Demo","saves":{},"saves_from":"launcher","include":["*.sav"]}"#,
        )
        .unwrap();
        local_store
            .save_game(&GameRecord {
                manifest,
                saves_dir: Some(saves_dir.clone()),
            })
            .unwrap();

        let dest_dir = fx.root.join("installed-game");
        let state_dir = fx.root.join("pull-state");
        let dest_c = c(dest_dir.to_str().unwrap());
        let state_c = c(state_dir.to_str().unwrap());
        let saves_c = c(saves_dir.to_str().unwrap());

        // Refuses writing into the remembered saves folder or save-relay's own data folder.
        let bad_dest = envelope(unsafe {
            save_relay_hub_pull(
                app_c.as_ptr(),
                addr_c.as_ptr(),
                saves_c.as_ptr(),
                state_c.as_ptr(),
            )
        });
        assert_eq!(bad_dest["ok"], false, "{bad_dest}");
        assert_eq!(
            bad_dest["error"]["code"], "destination_conflict",
            "{bad_dest}"
        );
        assert_eq!(
            fs::read(saves_dir.join("island.sav")).unwrap(),
            b"precious-save"
        );

        let own_data_c = c(fx.root.join("data/save-relay").to_str().unwrap());
        let bad_own = envelope(unsafe {
            save_relay_hub_pull(
                app_c.as_ptr(),
                addr_c.as_ptr(),
                own_data_c.as_ptr(),
                state_c.as_ptr(),
            )
        });
        assert_eq!(bad_own["ok"], false, "{bad_own}");
        assert_eq!(
            bad_own["error"]["code"], "destination_conflict",
            "{bad_own}"
        );

        // Pre-install one matching file in `dest_dir` to exercise #525 have-list reuse.
        fs::create_dir_all(dest_dir.join("nested/dir")).unwrap();
        fs::write(dest_dir.join("nested/dir/shader.bin"), &shader).unwrap();

        // Pull with NULL `address` (resolving `build-box` from remembered `hub.json`).
        let pulled = envelope(unsafe {
            save_relay_hub_pull(
                app_c.as_ptr(),
                std::ptr::null(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
            )
        });
        assert_eq!(pulled["ok"], true, "{pulled}");
        assert_eq!(pulled["command"], "hub-pull");
        assert_eq!(pulled["data"]["state"], "complete");
        assert_eq!(pulled["data"]["hub"], "build-box");
        assert_eq!(pulled["data"]["build_id"], "build-20261214");
        assert_eq!(pulled["data"]["files_total"], 3);
        assert_eq!(pulled["data"]["files_done"], 3);
        assert_eq!(pulled["data"]["skipped_files"], 1);
        assert_eq!(pulled["data"]["downloaded_files"], 2);
        assert_eq!(
            pulled["data"]["bytes_total"],
            (romfs.len() + shader.len() + custom.len()) as u64
        );

        assert_eq!(fs::read(dest_dir.join("romfs.pak")).unwrap(), romfs);
        assert_eq!(
            fs::read(dest_dir.join("nested/dir/shader.bin")).unwrap(),
            shader
        );
        assert_eq!(fs::read(dest_dir.join("custom_mod.txt")).unwrap(), custom);

        let installed = envelope(unsafe {
            save_relay_game_files_installed(app_c.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
        });
        assert_eq!(installed["ok"], true, "{installed}");
        assert_eq!(installed["data"]["ready"], true);

        let prog = envelope(save_relay_game_files_progress());
        assert_eq!(prog["ok"], true);
        assert_eq!(prog["data"]["state"], "complete");
        assert_eq!(prog["data"]["app_id"], "demo-game");
        assert_eq!(prog["data"]["bytes_done"], pulled["data"]["bytes_total"]);

        hub.stop();
    }

    /// Gate coordinating mid-transfer progress inspection, `busy` slot checks, and cancellation.
    struct StreamGate {
        writes: AtomicUsize,
        pause_at_write: usize,
        paused: Mutex<bool>,
        released: Mutex<bool>,
        cv: Condvar,
    }

    impl StreamGate {
        /// Create a gate that parks the hub's file sender once `writes` reaches `pause_at_write`.
        fn new(pause_at_write: usize) -> Self {
            Self {
                writes: AtomicUsize::new(0),
                pause_at_write,
                paused: Mutex::new(false),
                released: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        /// Wait on the test thread until the server stream reaches the pause point.
        fn wait_until_paused(&self) {
            let mut paused = self.paused.lock().unwrap();
            while !*paused {
                let (next, timeout) = self
                    .cv
                    .wait_timeout(paused, Duration::from_secs(20))
                    .unwrap();
                paused = next;
                assert!(
                    !timeout.timed_out(),
                    "timed out waiting for hub stream to pause"
                );
            }
        }

        /// Release the parked server stream.
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.cv.notify_all();
        }
    }

    /// RAII guard ensuring `StreamGate::release` runs even if an assertion unwinds.
    struct ReleaseGateOnDrop(Arc<StreamGate>);

    impl Drop for ReleaseGateOnDrop {
        /// Unpark any server thread waiting on the gate when leaving the test scope.
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// `Stream` wrapper that parks once at a chosen full-chunk frame count so a test can
    /// deterministically inspect mid-pull progress, concurrent `busy` rejection, and
    /// `save_relay_game_files_cancel`.
    struct GatedStream<'a> {
        inner: &'a mut dyn Stream,
        gate: Option<&'a StreamGate>,
    }

    impl Read for GatedStream<'_> {
        /// Forward reads directly to the wrapped hub stream.
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for GatedStream<'_> {
        /// Write the full buffer to the wrapped stream so partial OS socket writes on macOS never
        /// split or double-count a `CHUNK_SIZE` frame before parking at `gate.pause_at_write`.
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write_all(buf)?;
            if let Some(gate) = self.gate {
                // Only count full-sized chunk frames (>= CHUNK_SIZE) so handshake and manifest frames pass freely.
                if buf.len() >= CHUNK_SIZE {
                    let count = gate.writes.fetch_add(1, Ordering::SeqCst) + 1;
                    if count == gate.pause_at_write {
                        let _ = self.inner.flush();
                        *gate.paused.lock().unwrap() = true;
                        gate.cv.notify_all();
                        let mut rel = gate.released.lock().unwrap();
                        while !*rel {
                            let (next, timeout) =
                                gate.cv.wait_timeout(rel, Duration::from_secs(20)).unwrap();
                            rel = next;
                            if timeout.timed_out() {
                                break;
                            }
                        }
                    }
                }
            }
            Ok(buf.len())
        }

        /// Flush the wrapped hub stream.
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Stream for GatedStream<'_> {
        /// Forward read timeout configuration to the wrapped stream.
        fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
            self.inner.set_read_timeout(timeout)
        }

        /// Forward write timeout configuration to the wrapped stream.
        fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
            self.inner.set_write_timeout(timeout)
        }

        /// Query the wrapped stream's read timeout.
        fn read_timeout(&self) -> io::Result<Option<Duration>> {
            self.inner.read_timeout()
        }

        /// Query the wrapped stream's write timeout.
        fn write_timeout(&self) -> io::Result<Option<Duration>> {
            self.inner.write_timeout()
        }

        /// Switch the wrapped stream to transfer I/O timeouts.
        fn configure_transfer(&mut self) -> io::Result<()> {
            self.inner.configure_transfer()
        }
    }

    /// Return whether `parts_dir` already holds at least one durable `.json` file checkpoint.
    fn has_verified_part_checkpoint(parts_dir: &std::path::Path) -> bool {
        fs::read_dir(parts_dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "json")
            })
        })
    }

    /// Verify `save_relay_hub_pull` shares the game-files download slot (`busy` against concurrent
    /// downloads/cleanup/init), updates `save_relay_game_files_progress` while streaming, honours
    /// `save_relay_game_files_cancel` mid-pull, and resumes from `state_dir` on the next call (#534).
    #[test]
    fn hub_pull_shares_slot_streams_progress_cancels_cleanly_and_resumes() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let fx = HostFixture::init("pull-cancel-resume");
        let hub_root = TempDir::new("cancel-hub");
        let hub_dir = hub_root.join("hub");
        let src_dir = hub_root.join("prepared");
        fs::create_dir_all(&src_dir).unwrap();

        // Two multi-chunk files: file_a (3 * 64 KiB) completes before pause_at_write = 4 (first chunk of file_b).
        let file_a = payload(0x31, CHUNK_SIZE * 3);
        let file_b = payload(0x57, CHUNK_SIZE * 6);
        let total_expected = (file_a.len() + file_b.len()) as u64;
        fs::write(src_dir.join("a_first.pak"), &file_a).unwrap();
        fs::write(src_dir.join("b_second.pak"), &file_b).unwrap();

        let target = HostOs::current().expect("supported test HostOs");
        publish::publish(&hub_dir, "demo-game", target, &src_dir, Some("v1")).unwrap();

        let gate = Arc::new(StreamGate::new(4));
        let _release_guard = ReleaseGateOnDrop(gate.clone());
        let gate_active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let handler_hub_dir = hub_dir.clone();
        let handler_gate = gate.clone();
        let handler_active = gate_active.clone();
        let files_handler: save_relay::hub::FilesHandler =
            Arc::new(move |stream: &mut dyn Stream, peer: &Peer, os: HostOs| {
                let wire = FilesWire::for_app("demo-game");
                let active_gate = handler_active
                    .load(Ordering::SeqCst)
                    .then_some(handler_gate.as_ref());
                let mut gated = GatedStream {
                    inner: stream,
                    gate: active_gate,
                };
                serve_files(&mut gated, &wire, peer, &handler_hub_dir, "demo-game", os)
            });

        let hub_store = Arc::new(MemoryStore::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: "demo-game".into(),
                name: "lan-hub".into(),
                targets: vec![target],
                hub_dir,
                store: hub_store,
                files: Some(files_handler),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        let addr_str = hub.address().to_string();
        let app_c = c("demo-game");
        let addr_c = c(&addr_str);
        let hub_c = c("lan-hub");

        let started = envelope(unsafe {
            save_relay_hub_pair_start(app_c.as_ptr(), addr_c.as_ptr(), hub_c.as_ptr())
        });
        assert_eq!(started["ok"], true, "{started}");
        let waiting = hub.wait_for_pairing(Duration::from_secs(10)).unwrap();
        assert!(hub.answer_pairing(waiting.id, true));
        assert_eq!(envelope(save_relay_hub_pair_finish(1))["ok"], true);

        let dest_dir = fx.root.join("game-out");
        let state_dir = fx.root.join("game-state");
        let dest_s = dest_dir.to_str().unwrap().to_owned();
        let state_s = state_dir.to_str().unwrap().to_owned();
        let addr_owned = addr_str.clone();

        // Spawn pull #1 on a background worker thread; wait until file_a is complete and file_b chunk 1 was sent.
        let pull_worker = std::thread::spawn(move || {
            let app = c("demo-game");
            let addr = c(&addr_owned);
            let dest = c(&dest_s);
            let state = c(&state_s);
            envelope(unsafe {
                save_relay_hub_pull(app.as_ptr(), addr.as_ptr(), dest.as_ptr(), state.as_ptr())
            })
        });

        gate.wait_until_paused();

        // Wait for the client to durable-sync file_a (`F_FULLFSYNC` on macOS), write its verified
        // `.json` checkpoint under `state_dir/parts`, and record mid-transfer progress.
        let parts_dir = state_dir.join("parts");
        let mut running_prog = Value::Null;
        let poll_deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < poll_deadline {
            let p = envelope(save_relay_game_files_progress());
            if p["data"]["bytes_done"].as_u64().unwrap_or(0) >= (CHUNK_SIZE * 3) as u64
                && has_verified_part_checkpoint(&parts_dir)
            {
                running_prog = p;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(running_prog["ok"], true, "{running_prog}");
        assert_eq!(running_prog["data"]["state"], "running", "{running_prog}");
        assert_eq!(running_prog["data"]["app_id"], "demo-game");
        assert_eq!(running_prog["data"]["bytes_total"], total_expected);
        let mid_done = running_prog["data"]["bytes_done"].as_u64().unwrap();
        assert!(
            mid_done >= (CHUNK_SIZE * 3) as u64 && mid_done < total_expected,
            "expected mid-pull progress in [{}, {}), got {mid_done}",
            CHUNK_SIZE * 3,
            total_expected
        );

        // While the hub pull holds the shared slot, another hub pull, a cloud game-files download,
        // cleanup, and re-init must all immediately answer `busy`!
        let other_dest = c(fx.root.join("other-dest").to_str().unwrap());
        let other_state = c(fx.root.join("other-state").to_str().unwrap());
        let second_hub = envelope(unsafe {
            save_relay_hub_pull(
                app_c.as_ptr(),
                addr_c.as_ptr(),
                other_dest.as_ptr(),
                other_state.as_ptr(),
            )
        });
        assert_eq!(second_hub["ok"], false, "{second_hub}");
        assert_eq!(second_hub["error"]["code"], "busy");

        let cloud_dl = envelope(unsafe {
            save_relay_game_files_download(
                app_c.as_ptr(),
                other_dest.as_ptr(),
                other_state.as_ptr(),
            )
        });
        assert_eq!(cloud_dl["ok"], false, "{cloud_dl}");
        assert_eq!(cloud_dl["error"]["code"], "busy");

        let cleanup_busy = envelope(unsafe { save_relay_game_files_cleanup(other_state.as_ptr()) });
        assert_eq!(cleanup_busy["ok"], false, "{cleanup_busy}");
        assert_eq!(cleanup_busy["error"]["code"], "busy");

        let raw_host = fx.raw_host();
        let init_busy = envelope(unsafe { save_relay_init(&raw_host) });
        assert_eq!(init_busy["ok"], false, "{init_busy}");
        assert_eq!(init_busy["error"]["code"], "busy");

        // Cancel the running hub pull via `save_relay_game_files_cancel`.
        let cancel_ans = envelope(save_relay_game_files_cancel());
        assert_eq!(cancel_ans["ok"], true, "{cancel_ans}");
        assert_eq!(cancel_ans["data"]["running"], true);

        gate.release();
        let pull1 = pull_worker.join().unwrap();
        assert_eq!(
            pull1["ok"], true,
            "cancelled pull should return ok envelope: {pull1}"
        );
        assert_eq!(pull1["command"], "hub-pull");
        assert_eq!(pull1["data"]["state"], "cancelled");

        let cancelled_prog = envelope(save_relay_game_files_progress());
        assert_eq!(
            cancelled_prog["data"]["state"], "cancelled",
            "{cancelled_prog}"
        );
        assert!(
            !dest_dir.join("a_first.pak").exists(),
            "cancelled pull must not publish early"
        );
        assert!(
            state_dir.join("parts").is_dir(),
            "resumable staged parts must remain in state_dir"
        );

        // Resume pull #2 (using `""` empty address -> resolves paired hub) without gating: file_a is
        // already verified in `state_dir/parts`, so `skipped_files == 1` and only `b_second.pak` is fetched!
        gate_active.store(false, Ordering::SeqCst);
        let empty_addr = c("");
        let dest_c = c(dest_dir.to_str().unwrap());
        let state_c = c(state_dir.to_str().unwrap());
        let pull2 = envelope(unsafe {
            save_relay_hub_pull(
                app_c.as_ptr(),
                empty_addr.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
            )
        });
        assert_eq!(pull2["ok"], true, "resumed pull failed: {pull2}");
        assert_eq!(pull2["data"]["state"], "complete");
        assert_eq!(pull2["data"]["skipped_files"], 1, "{pull2}");
        assert_eq!(pull2["data"]["downloaded_files"], 1, "{pull2}");
        assert_eq!(pull2["data"]["bytes_done"], total_expected);
        assert_eq!(pull2["data"]["bytes_total"], total_expected);

        assert_eq!(fs::read(dest_dir.join("a_first.pak")).unwrap(), file_a);
        assert_eq!(fs::read(dest_dir.join("b_second.pak")).unwrap(), file_b);

        let final_prog = envelope(save_relay_game_files_progress());
        assert_eq!(final_prog["data"]["state"], "complete");
        assert_eq!(final_prog["data"]["bytes_done"], total_expected);

        hub.stop();
    }
}
