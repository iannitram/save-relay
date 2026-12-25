//! The game-files C functions driven from the host side: sign in to Dropbox through the app's
//! browser session, then plan, download (with a cancel and a resume), poll progress and clean
//! up, over a local server that serves Dropbox-shaped ranged downloads.
#![cfg(all(feature = "ffi", feature = "http"))]

mod support_gamefiles;

use save_relay::clients::ClientSet;
use save_relay::fake::SIGN_IN_CODE;
use save_relay::ffi::*;
use save_relay::gamefiles::engine::{self, Boundary, Options};
use save_relay::Error;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Condvar, Mutex};
use support_gamefiles::*;

/// The C functions keep process-wide state (host, download slot, progress): one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

static SECRETS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

unsafe extern "C" fn cred_get(
    _: *mut c_void,
    account: *const c_char,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    let account = CStr::from_ptr(account).to_str().unwrap();
    match SECRETS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .get(account)
    {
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
    _: *mut c_void,
    account: *const c_char,
    secret: *const c_char,
) -> c_int {
    SECRETS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(
            CStr::from_ptr(account).to_str().unwrap().into(),
            CStr::from_ptr(secret).to_str().unwrap().into(),
        );
    0
}

unsafe extern "C" fn cred_delete(_: *mut c_void, account: *const c_char) -> c_int {
    SECRETS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .remove(CStr::from_ptr(account).to_str().unwrap());
    0
}

/// The test's transport answers everything; the app's own callback is never asked.
unsafe extern "C" fn http(
    _: *mut c_void,
    _: *const SaveRelayHttpRequest,
    _: *mut SaveRelayHttpSink,
) -> c_int {
    9
}

fn c(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn envelope(pointer: *mut c_char) -> Value {
    assert!(!pointer.is_null());
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { save_relay_free(pointer) };
    serde_json::from_str(&text).unwrap()
}

#[test]
fn plan_download_cancel_resume_progress_and_cleanup_through_the_c_functions() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = folder("ffi");
    let (home, data, config) = (root.join("h"), root.join("d"), root.join("c"));
    for dir in [&home, &data, &config] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let (dest, state) = (root.join("game"), root.join("state"));
    let big = body(4, 700_000);
    let small = body(5, 1234);
    let server = RangeServer::start();
    server.put_game("ios-two", &[("big.bin", &big), ("sub/small.bin", &small)]);

    let paths = [&home, &data, &config].map(|p| c(p.to_str().unwrap()));
    let host = SaveRelayHost {
        user_data: std::ptr::null_mut(),
        home: paths[0].as_ptr(),
        data: paths[1].as_ptr(),
        config: paths[2].as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(cred_get),
        cred_set: Some(cred_set),
        cred_delete: Some(cred_delete),
        http: Some(http),
    };
    let init: Value = serde_json::from_str(&unsafe {
        init_with_net(&host, None, Some(server.transport()), ClientSet::shipped())
    })
    .unwrap();
    assert_eq!(init["ok"], true, "{init}");

    let app = c("ios-two");
    let (dest_c, state_c) = (c(dest.to_str().unwrap()), c(state.to_str().unwrap()));

    // Before sign-in there is nothing to download with.
    let early = envelope(unsafe {
        save_relay_game_files_plan(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(early["ok"], false);
    assert_eq!(early["error"]["code"], "not_set_up", "{early}");
    assert_eq!(early["error"]["class"], "reauth_needed");

    let started = envelope(unsafe {
        save_relay_sign_in_start(
            c("dropbox").as_ptr(),
            c("saverelay://oauth").as_ptr(),
            c("phone").as_ptr(),
            std::ptr::null(),
        )
    });
    let url = started["data"]["url"].as_str().unwrap();
    let sign_state = url
        .split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={sign_state}");
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");

    // Plan: nothing on disk yet.
    let plan = envelope(unsafe {
        save_relay_game_files_plan(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["command"], "game-files-plan");
    assert_eq!(plan["data"]["files_total"], 2);
    assert_eq!(plan["data"]["bytes_to_fetch"], 701_234);

    // Progress before any download is null (cleanup forgets an earlier test's download).
    assert_eq!(
        envelope(unsafe { save_relay_game_files_cleanup(state_c.as_ptr()) })["ok"],
        true
    );
    let idle = envelope(save_relay_game_files_progress());
    assert!(idle["data"].is_null(), "{idle}");

    // Cancel when nothing runs says so.
    assert_eq!(
        envelope(save_relay_game_files_cancel())["data"]["running"],
        false
    );

    // Download on a thread; cancel from here after it makes some progress.
    let (a, d, s) = (app.clone(), dest_c.clone(), state_c.clone());
    let worker = std::thread::spawn(move || {
        envelope(unsafe { save_relay_game_files_download(a.as_ptr(), d.as_ptr(), s.as_ptr()) })
    });
    let mut cancelled = false;
    for _ in 0..4000 {
        let progress = envelope(save_relay_game_files_progress());
        if progress["data"]["bytes_done"].as_u64().unwrap_or(0) > 0 && !cancelled {
            let reply = envelope(save_relay_game_files_cancel());
            cancelled = reply["data"]["running"] == true;
        }
        if worker.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let first = worker.join().unwrap();
    // On a fast machine the whole thing can finish before the cancel lands; both are valid ends.
    assert_eq!(first["ok"], true, "{first}");
    let state_of_first = first["data"]["state"].as_str().unwrap().to_string();
    assert!(
        ["cancelled", "complete"].contains(&state_of_first.as_str()),
        "{first}"
    );

    // Run again to completion (a no-op when the first already finished).
    let second = envelope(unsafe {
        save_relay_game_files_download(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["command"], "game-files-download");
    assert_eq!(second["data"]["state"], "complete");
    assert_eq!(second["data"]["files_done"], 2);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(dest.join("sub/small.bin")).unwrap(), small);
    let last = envelope(save_relay_game_files_progress());
    assert_eq!(last["data"]["state"], "complete");
    assert_eq!(last["data"]["bytes_done"], 701_234);

    // The sign-in's secrets never appear in any game-files answer.
    assert!(!second.to_string().contains("refresh"));

    // Cleanup removes staging only.
    let cleaned = envelope(unsafe { save_relay_game_files_cleanup(state_c.as_ptr()) });
    assert_eq!(cleaned["ok"], true, "{cleaned}");
    assert_eq!(cleaned["data"]["cleaned"], true, "{cleaned}");
    assert!(!state.join("parts").exists());
    assert!(dest.join("big.bin").exists());

    // Errors are envelopes with a class: a missing game is "not yet uploaded".
    let ghost = envelope(unsafe {
        save_relay_game_files_plan(c("ghost").as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(ghost["error"]["code"], "not_yet_uploaded", "{ghost}");
    assert_eq!(ghost["error"]["class"], "not_yet_uploaded");

    // Null and invalid arguments are error envelopes, never crashes.
    let null = envelope(unsafe {
        save_relay_game_files_download(std::ptr::null(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(null["error"]["code"], "usage");
    let bad_id = envelope(unsafe {
        save_relay_game_files_plan(c("Bad/Id").as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(bad_id["error"]["code"], "usage", "{bad_id}");

    // The two #324 functions still answer, as wrappers over the same engine: the files sit
    // directly under game-files/<game_id>/, and the checkpoints live inside the game folder.
    let payload = body(6, 150_000);
    server.put("game-files/compat-game/data/p.bin", payload.clone());
    let compat_dest = root.join("compat");
    let compat_dest_c = c(compat_dest.to_str().unwrap());
    let manifest = c(&format!(
        r#"{{"game_id":"compat-game","files":[{{"path":"data/p.bin","size":{},"sha256":"{}"}}]}}"#,
        payload.len(),
        sha(&payload)
    ));
    let before = envelope(unsafe {
        save_relay_game_files_status(manifest.as_ptr(), compat_dest_c.as_ptr())
    });
    assert_eq!(before["command"], "game-files-status", "{before}");
    assert_eq!(before["data"]["completed_files"], 0);
    assert_eq!(before["data"]["complete"], false);
    let got = envelope(unsafe {
        save_relay_download_game_files(manifest.as_ptr(), compat_dest_c.as_ptr())
    });
    assert_eq!(got["ok"], true, "{got}");
    assert_eq!(got["command"], "game-files");
    assert_eq!(got["data"]["downloaded_files"], 1);
    assert_eq!(got["data"]["bytes_downloaded"], 150_000);
    assert_eq!(
        std::fs::read(compat_dest.join("data/p.bin")).unwrap(),
        payload
    );
    assert!(compat_dest.join(".save-relay-game-files").is_dir());
    let after = envelope(unsafe {
        save_relay_game_files_status(manifest.as_ptr(), compat_dest_c.as_ptr())
    });
    assert_eq!(after["data"]["complete"], true, "{after}");
    // A file that does not match is a conflict, never replaced.
    std::fs::write(compat_dest.join("data/p.bin"), b"mine").unwrap();
    let clash = envelope(unsafe {
        save_relay_download_game_files(manifest.as_ptr(), compat_dest_c.as_ptr())
    });
    assert_eq!(clash["error"]["code"], "destination_conflict", "{clash}");
    assert_eq!(
        std::fs::read(compat_dest.join("data/p.bin")).unwrap(),
        b"mine"
    );
}

// ---------------------------------------------------------------------------------------------
// Control: cancel mid-file, one download at a time, progress per run, init while running.
// ---------------------------------------------------------------------------------------------

use save_relay::http::{Request, Response, Transport};

const CHUNK: u64 = 200_000;

#[derive(Default)]
struct GateState {
    armed: bool,
    /// Hold the next request of any kind (the manifest's, before any file chunk).
    armed_first: bool,
    /// Panic in the next request instead of answering it.
    panic_next: bool,
    reached: u32,
    released: bool,
}

/// Holds the first download request that starts at or after `CHUNK` (a mid-file chunk) of an
/// armed gate until the test releases it.
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
    /// Drop every request to the content host, as a network that blocks it does (#420).
    block_content: std::sync::atomic::AtomicBool,
}

impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            state: Mutex::new(GateState::default()),
            changed: Condvar::new(),
            block_content: Default::default(),
        })
    }
    fn arm(&self) {
        *self.state.lock().unwrap() = GateState {
            armed: true,
            ..GateState::default()
        };
    }
    fn arm_first_request(&self) {
        *self.state.lock().unwrap() = GateState {
            armed_first: true,
            ..GateState::default()
        };
    }
    fn arm_panic(&self) {
        *self.state.lock().unwrap() = GateState {
            panic_next: true,
            ..GateState::default()
        };
    }
    fn wait_reached(&self) {
        let mut state = self.state.lock().unwrap();
        while state.reached == 0 {
            let (next, timeout) = self
                .changed
                .wait_timeout(state, std::time::Duration::from_secs(30))
                .unwrap();
            assert!(!timeout.timed_out(), "the download never reached the gate");
            state = next;
        }
    }
    fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.changed.notify_all();
    }
}

struct GatedTransport {
    inner: Arc<LocalTransport>,
    gate: Arc<Gate>,
}

impl Transport for GatedTransport {
    fn send(&self, request: &Request) -> save_relay::Result<Response> {
        use std::sync::atomic::Ordering::SeqCst;
        let content = request.url.contains("content.dropboxapi.com");
        if content && self.gate.block_content.load(SeqCst) {
            return Err(save_relay::Error::Unreachable("dropped".into()));
        }
        {
            let mut state = self.gate.state.lock().unwrap();
            if state.panic_next {
                state.panic_next = false;
                drop(state);
                panic!("test transport panic");
            }
            if state.armed_first {
                state.armed_first = false;
                state.reached += 1;
                self.gate.changed.notify_all();
                while !state.released {
                    state = self.gate.changed.wait(state).unwrap();
                }
            }
        }
        let start = request
            .header_value("range")
            .and_then(|r| r.strip_prefix("bytes="))
            .and_then(|r| r.split('-').next())
            .and_then(|a| a.parse::<u64>().ok());
        if start.is_some_and(|a| a >= CHUNK) {
            let mut state = self.gate.state.lock().unwrap();
            if state.armed {
                state.armed = false;
                state.reached += 1;
                self.gate.changed.notify_all();
                while !state.released {
                    state = self.gate.changed.wait(state).unwrap();
                }
            }
        }
        self.inner.send(request)
    }
}

struct Rig {
    root: std::path::PathBuf,
    server: RangeServer,
    gate: Arc<Gate>,
    big: Vec<u8>,
    small: Vec<u8>,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        set_game_files_chunk_for_tests(0);
    }
}

fn native_host(dir: &CString) -> SaveRelayHost {
    SaveRelayHost {
        user_data: std::ptr::null_mut(),
        home: dir.as_ptr(),
        data: dir.as_ptr(),
        config: dir.as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(cred_get),
        cred_set: Some(cred_set),
        cred_delete: Some(cred_delete),
        http: Some(http),
    }
}

/// Init with a gated local transport, sign in to Dropbox, and publish the game `ios-two`
/// (a 700 kB file that spans four 200 kB chunks, and a small one) and `ios-three`.
fn rig(name: &str) -> Rig {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    set_game_files_chunk_for_tests(CHUNK);
    let root = folder(name);
    let (home, data, config) = (root.join("h"), root.join("d"), root.join("c"));
    for dir in [&home, &data, &config] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let big = body(4, 700_000);
    let small = body(5, 1234);
    let server = RangeServer::start();
    server.put_game("ios-two", &[("big.bin", &big), ("sub/small.bin", &small)]);
    server.put_game("ios-three", &[("one.bin", &small)]);
    let gate = Gate::new();
    let transport = Arc::new(GatedTransport {
        inner: server.transport(),
        gate: gate.clone(),
    });
    let paths = [&home, &data, &config].map(|p| c(p.to_str().unwrap()));
    let host = SaveRelayHost {
        home: paths[0].as_ptr(),
        data: paths[1].as_ptr(),
        config: paths[2].as_ptr(),
        ..native_host(&paths[0])
    };
    let init: Value = serde_json::from_str(&unsafe {
        init_with_net(&host, None, Some(transport), ClientSet::shipped())
    })
    .unwrap();
    assert_eq!(init["ok"], true, "{init}");
    let started = envelope(unsafe {
        save_relay_sign_in_start(
            c("dropbox").as_ptr(),
            c("saverelay://oauth").as_ptr(),
            c("phone").as_ptr(),
            std::ptr::null(),
        )
    });
    let url = started["data"]["url"].as_str().unwrap();
    let sign_state = url
        .split("state=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={sign_state}");
    let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
    assert_eq!(finished["ok"], true, "{finished}");
    Rig {
        root,
        server,
        gate,
        big,
        small,
        _serial: serial,
    }
}

impl Rig {
    /// `ios-two` uses `game` and `state`; any other app has folders of its own (a state folder
    /// belongs to one game).
    fn folders(&self, app: &str) -> (CString, CString) {
        let (game, state) = match app {
            "ios-two" => ("game".to_string(), "state".to_string()),
            other => (format!("game-{other}"), format!("state-{other}")),
        };
        (
            c(self.root.join(game).to_str().unwrap()),
            c(self.root.join(state).to_str().unwrap()),
        )
    }
    fn download_on_thread(&self, app: &str) -> std::thread::JoinHandle<Value> {
        let (d, s) = self.folders(app);
        let a = c(app);
        std::thread::spawn(move || {
            envelope(unsafe { save_relay_game_files_download(a.as_ptr(), d.as_ptr(), s.as_ptr()) })
        })
    }
    fn progress(&self) -> Value {
        envelope(save_relay_game_files_progress())
    }
    fn download(&self, app: &str) -> Value {
        let (d, s) = self.folders(app);
        let a = c(app);
        envelope(unsafe { save_relay_game_files_download(a.as_ptr(), d.as_ptr(), s.as_ptr()) })
    }
}

#[test]
fn ffi_cancel_mid_file_then_download_resumes_from_the_part() {
    let rig = rig("ffi-cancel-mid-file");
    rig.gate.arm();
    let worker = rig.download_on_thread("ios-two");
    // The download is now inside big.bin: chunk one is durable, chunk two is in flight.
    rig.gate.wait_reached();
    let reply = envelope(save_relay_game_files_cancel());
    assert_eq!(reply["data"]["running"], true, "{reply}");
    rig.gate.release();
    let first = worker.join().unwrap();
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["data"]["state"], "cancelled", "{first}");
    assert_eq!(first["data"]["files_done"], 0, "{first}");

    // A real partial exists: strictly between nothing and the whole file.
    let part_lens: Vec<u64> = std::fs::read_dir(rig.root.join("state/parts"))
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().extension().is_some_and(|x| x == "part"))
        .map(|e| e.metadata().unwrap().len())
        .collect();
    assert_eq!(part_lens.len(), 1, "{part_lens:?}");
    assert!(
        part_lens[0] >= CHUNK && part_lens[0] < rig.big.len() as u64,
        "{part_lens:?}"
    );
    assert!(!rig.root.join("game/big.bin").exists());
    let after = envelope(save_relay_game_files_progress());
    assert_eq!(after["data"]["state"], "cancelled", "{after}");
    assert!(after["data"]["bytes_done"].as_u64().unwrap() >= CHUNK);

    // The second download continues from the durable offset, not from byte 0.
    rig.server.clear_log();
    let second = rig.download("ios-two");
    assert_eq!(second["data"]["state"], "complete", "{second}");
    let starts: Vec<u64> = rig
        .server
        .log()
        .iter()
        .filter(|(path, _)| path.ends_with("big.bin"))
        .filter_map(|(_, range)| {
            range
                .as_deref()?
                .strip_prefix("bytes=")?
                .split('-')
                .next()?
                .parse()
                .ok()
        })
        .collect();
    assert!(!starts.is_empty(), "{starts:?}");
    assert!(starts[0] >= CHUNK, "resumed from {starts:?}");
    assert_eq!(
        std::fs::read(rig.root.join("game/big.bin")).unwrap(),
        rig.big
    );
    assert_eq!(
        std::fs::read(rig.root.join("game/sub/small.bin")).unwrap(),
        rig.small
    );
}

#[test]
fn concurrent_download_calls_never_drop_or_inherit_a_cancel() {
    let rig = rig("ffi-concurrent");
    // A cancel with nothing running is answered as such and does not linger for the next run.
    assert_eq!(
        envelope(save_relay_game_files_cancel())["data"]["running"],
        false
    );

    rig.gate.arm();
    let winner = rig.download_on_thread("ios-two");
    rig.gate.wait_reached();
    // Five more callers race for the slot while the winner is mid-file; all are refused and
    // none of them may touch the winner's stop flag.
    let barrier = Arc::new(std::sync::Barrier::new(5));
    let losers: Vec<_> = (0..5)
        .map(|_| {
            let (d, s) = rig.folders("ios-two");
            let (a, barrier) = (c("ios-two"), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                envelope(unsafe {
                    save_relay_game_files_download(a.as_ptr(), d.as_ptr(), s.as_ptr())
                })
            })
        })
        .collect();
    for loser in losers {
        let refused = loser.join().unwrap();
        assert_eq!(refused["error"]["code"], "busy", "{refused}");
        assert_eq!(refused["error"]["class"], "retryable");
    }
    // Cleanup and a second init are refused while it runs; the host it uses stays in place.
    let (_, state_two) = rig.folders("ios-two");
    let cleanup = envelope(unsafe { save_relay_game_files_cleanup(state_two.as_ptr()) });
    assert_eq!(cleanup["error"]["code"], "busy", "{cleanup}");
    let other = rig.root.join("again");
    std::fs::create_dir_all(&other).unwrap();
    let other_c = c(other.to_str().unwrap());
    let host = native_host(&other_c);
    let reinit: Value =
        serde_json::from_str(&unsafe { init_with_net(&host, None, None, ClientSet::shipped()) })
            .unwrap();
    assert_eq!(reinit["ok"], false, "{reinit}");
    assert_eq!(reinit["error"]["code"], "busy", "{reinit}");

    // The cancel reaches the winner, which is the only run there is.
    let reply = envelope(save_relay_game_files_cancel());
    assert_eq!(reply["data"]["running"], true, "{reply}");
    rig.gate.release();
    let first = winner.join().unwrap();
    assert_eq!(first["data"]["state"], "cancelled", "{first}");

    // The next run does not inherit the cancel: it completes.
    let next = rig.download("ios-two");
    assert_eq!(next["data"]["state"], "complete", "{next}");
    // With nothing active, a cancel is "not running" and is not kept for the next run.
    assert_eq!(
        envelope(save_relay_game_files_cancel())["data"]["running"],
        false
    );
    let after_idle_cancel = rig.download("ios-three");
    assert_eq!(
        after_idle_cancel["data"]["state"], "complete",
        "{after_idle_cancel}"
    );
    assert_eq!(after_idle_cancel["data"]["files_done"], 1);
    // The library accepts a new init once nothing runs.
    let ok_init: Value =
        serde_json::from_str(&unsafe { init_with_net(&host, None, None, ClientSet::shipped()) })
            .unwrap();
    assert_eq!(ok_init["ok"], true, "{ok_init}");
}

#[test]
fn progress_belongs_to_the_run_and_ends_terminal_after_an_early_failure() {
    let rig = rig("ffi-progress");
    let done = rig.download("ios-three");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let finished = envelope(save_relay_game_files_progress());
    assert_eq!(finished["data"]["state"], "complete");

    // A new run starts with its own progress at once, never the previous run's `complete`.
    rig.gate.arm();
    let worker = rig.download_on_thread("ios-two");
    rig.gate.wait_reached();
    let live = envelope(save_relay_game_files_progress());
    assert_eq!(live["data"]["app_id"], "ios-two", "{live}");
    assert_eq!(live["data"]["state"], "running", "{live}");
    rig.gate.release();
    assert_eq!(worker.join().unwrap()["data"]["state"], "complete");

    // A failure before the engine reports anything (here: the game is not uploaded) leaves
    // the progress of that run in `error`, not the earlier run's `complete` or a stuck `running`.
    let ghost = rig.download("ghost");
    assert_eq!(ghost["error"]["code"], "not_yet_uploaded", "{ghost}");
    let failed = envelope(save_relay_game_files_progress());
    assert_eq!(failed["data"]["app_id"], "ghost", "{failed}");
    assert_eq!(failed["data"]["state"], "error", "{failed}");

    // The version of the game-files interface is exported.
    assert_eq!(save_relay_game_files_version(), 7);
}

#[test]
fn progress_shows_the_new_run_from_the_claim_and_ends_in_error_for_failures_the_engine_never_saw() {
    let rig = rig("ffi-progress-early");
    let done = rig.download("ios-three");
    assert_eq!(done["data"]["state"], "complete", "{done}");

    // The run is held at its first request (the manifest's): it already shows as the new
    // app's `running`, not the finished run's `complete`.
    rig.gate.arm_first_request();
    let worker = rig.download_on_thread("ios-two");
    rig.gate.wait_reached();
    let live = envelope(save_relay_game_files_progress());
    assert_eq!(live["data"]["app_id"], "ios-two", "{live}");
    assert_eq!(live["data"]["state"], "running", "{live}");
    rig.gate.release();
    assert_eq!(worker.join().unwrap()["data"]["state"], "complete");

    // A failure before the engine observes anything: both folders are the same, which is
    // rejected while the folders are prepared. The progress is the new app's `error`, not the
    // earlier run's `complete`; and the slot is free again.
    let same = rig.root.join("same-folder");
    let same_c = c(same.to_str().unwrap());
    let rejected = envelope(unsafe {
        save_relay_game_files_download(c("ios-three").as_ptr(), same_c.as_ptr(), same_c.as_ptr())
    });
    assert_eq!(rejected["ok"], false, "{rejected}");
    let after = envelope(save_relay_game_files_progress());
    assert_eq!(after["data"]["app_id"], "ios-three", "{after}");
    assert_eq!(after["data"]["state"], "error", "{after}");
    let again = rig.download("ios-three");
    assert_eq!(again["data"]["state"], "complete", "{again}");

    // A usage error after the claim (an app id that is not valid) does the same.
    let (d, s) = rig.folders("ios-three");
    let invalid = envelope(unsafe {
        save_relay_game_files_download(c("../x").as_ptr(), d.as_ptr(), s.as_ptr())
    });
    assert_eq!(invalid["error"]["code"], "usage", "{invalid}");
    let after = envelope(save_relay_game_files_progress());
    assert_eq!(after["data"]["app_id"], "../x", "{after}");
    assert_eq!(after["data"]["state"], "error", "{after}");
}

#[test]
fn a_panic_in_a_download_ends_in_error_and_frees_the_slot() {
    let rig = rig("ffi-progress-panic");
    rig.gate.arm_panic();
    let crashed = rig.download("ios-two");
    assert_eq!(crashed["ok"], false, "{crashed}");
    assert_eq!(crashed["error"]["code"], "io", "{crashed}");
    let progress = envelope(save_relay_game_files_progress());
    assert_eq!(progress["data"]["app_id"], "ios-two", "{progress}");
    assert_eq!(progress["data"]["state"], "error", "{progress}");
    // Not busy: the next run goes through.
    let next = rig.download("ios-two");
    assert_eq!(next["data"]["state"], "complete", "{next}");
}

/// The C functions fill the engine's protected folders from the library's remembered games
/// (`gamefiles::saves_folders`): a game folder or state folder in a saves folder is refused for
/// plan, download and the compatibility download, before any request; an unreadable record
/// refuses every call (fail closed).
#[test]
fn the_c_functions_refuse_a_folder_in_a_remembered_saves_folder() {
    // Signed in, so a refusal here is the saves-folder check and not a missing sign-in.
    let rig = rig("ffi-protected");
    let root = rig.root.clone();
    let (home, data, config) = (root.join("h"), root.join("d"), root.join("c"));
    let saves = root.join("saves");
    std::fs::create_dir_all(&saves).unwrap();
    let store = save_relay::local::LocalStore::new(save_relay::platform::AppDirs::from_vars(
        &save_relay::platform::PathVars {
            home: home.clone(),
            data: data.clone(),
            config: config.clone(),
            documents: None,
        },
    ));
    store
        .save_game(&save_relay::local::GameRecord {
            manifest: save_relay::manifest::Manifest::from_json(
                r#"{"format":1,"id":"demo-game","name":"Demo Game","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#,
            )
            .unwrap(),
            saves_dir: Some(saves.clone()),
        })
        .unwrap();

    let app = c("ios-two");
    let elsewhere = root.join("elsewhere");
    let cases = [
        (saves.join("game"), elsewhere.join("state")),
        (saves.clone(), elsewhere.join("state")),
        (elsewhere.join("game"), saves.join("state")),
        (root.clone(), elsewhere.join("state")),
    ];
    for (dest, state) in &cases {
        let (dest_c, state_c) = (c(dest.to_str().unwrap()), c(state.to_str().unwrap()));
        for answer in [
            envelope(unsafe {
                save_relay_game_files_plan(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
            }),
            envelope(unsafe {
                save_relay_game_files_download(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
            }),
        ] {
            assert_eq!(answer["ok"], false, "{dest:?} {state:?}: {answer}");
            assert_eq!(
                answer["error"]["code"], "destination_conflict",
                "{dest:?} {state:?}: {answer}"
            );
        }
    }
    let manifest = c(
        r#"{"game_id":"compat-game","files":[{"path":"data/p.bin","size":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}]}"#,
    );
    for dest in [saves.join("compat"), saves.clone()] {
        let dest_c = c(dest.to_str().unwrap());
        let got =
            envelope(unsafe { save_relay_download_game_files(manifest.as_ptr(), dest_c.as_ptr()) });
        assert_eq!(got["ok"], false, "{got}");
        assert_eq!(got["error"]["code"], "destination_conflict", "{got}");
    }
    assert_eq!(
        std::fs::read_dir(&saves).unwrap().count(),
        0,
        "nothing written"
    );
    assert!(!elsewhere.exists(), "nothing created");

    // A record that cannot be read refuses the call: the check never passes by not looking.
    let games = data.join("save-relay").join("games");
    std::fs::write(games.join("broken.json"), b"{ not json").unwrap();
    let (dest_c, state_c) = (
        c(elsewhere.join("game").to_str().unwrap()),
        c(elsewhere.join("state").to_str().unwrap()),
    );
    let refused = envelope(unsafe {
        save_relay_game_files_download(app.as_ptr(), dest_c.as_ptr(), state_c.as_ptr())
    });
    assert_eq!(
        refused["error"]["code"], "destination_conflict",
        "{refused}"
    );
    assert!(!elsewhere.exists(), "nothing created");
}

#[test]
fn the_compatibility_download_is_stopped_by_the_cancel_function() {
    let rig = rig("ffi-compat-cancel");
    let dest = rig.root.join("compat-game-folder");
    let manifest = c(&format!(
        r#"{{"game_id":"compat-two","files":[{{"path":"big.bin","size":{},"sha256":"{}"}},{{"path":"sub/small.bin","size":{},"sha256":"{}"}}]}}"#,
        rig.big.len(),
        sha(&rig.big),
        rig.small.len(),
        sha(&rig.small)
    ));
    rig.server
        .put("game-files/compat-two/big.bin", rig.big.clone());
    rig.server
        .put("game-files/compat-two/sub/small.bin", rig.small.clone());
    // The first request is held; the cancel arrives while the run is in it.
    rig.gate.arm_first_request();
    let dest_c = c(dest.to_str().unwrap());
    let (m, d) = (manifest.clone(), dest_c.clone());
    let worker = std::thread::spawn(move || {
        envelope(unsafe { save_relay_download_game_files(m.as_ptr(), d.as_ptr()) })
    });
    rig.gate.wait_reached();
    let reply = envelope(save_relay_game_files_cancel());
    assert_eq!(reply["data"]["running"], true, "{reply}");
    rig.gate.release();
    let done = worker.join().unwrap();
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["data"]["complete"], false, "{done}");
    assert!(
        !dest.join("sub/small.bin").exists(),
        "stopped before the second file"
    );
    // The slot is free again, and a second call continues to the end.
    let again =
        envelope(unsafe { save_relay_download_game_files(manifest.as_ptr(), dest_c.as_ptr()) });
    assert_eq!(again["data"]["complete"], true, "{again}");
    assert_eq!(
        std::fs::read(dest.join("sub/small.bin")).unwrap(),
        rig.small
    );
}

// ---------------------------------------------------------------------------------------
// #371: the `<os>` layout, the flat layout read in place, a legacy root, free space.
// ---------------------------------------------------------------------------------------

const LEGACY: &str = "acnh-universal-game/android";

/// The start offsets of the ranged requests for paths ending in `suffix`.
fn range_starts(server: &RangeServer, suffix: &str) -> Vec<u64> {
    server
        .log()
        .iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .filter_map(|(_, range)| {
            range
                .as_deref()?
                .strip_prefix("bytes=")?
                .split('-')
                .next()?
                .parse()
                .ok()
        })
        .collect()
}

#[test]
fn the_c_functions_read_the_os_folder_and_the_flat_folder_of_version_1_in_place() {
    let rig = rig("ffi-layout");
    // The standard layout: `game-files/<app_id>/<os>/`, `<os>` being this build's.
    let (d, s) = rig.folders("ios-two");
    let plan = envelope(unsafe {
        save_relay_game_files_plan(c("ios-two").as_ptr(), d.as_ptr(), s.as_ptr())
    });
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(
        plan["data"]["remote_root"],
        format!("game-files/ios-two/{OS}"),
        "{plan}"
    );
    assert!(plan["data"]["bytes_free"].as_u64().is_some(), "{plan}");

    // What an owner staged for 1.0.0-rc.3 (interface version 1) has no `<os>` folder: it is
    // read where it is.
    let old = body(6, 450_000);
    rig.server.put(
        "game-files/rc3-game/manifest.json",
        manifest("rc3-game", &[("old.bin", &old)]),
    );
    rig.server
        .put("game-files/rc3-game/files/old.bin", old.clone());
    let (d, s) = rig.folders("rc3-game");
    let plan = envelope(unsafe {
        save_relay_game_files_plan(c("rc3-game").as_ptr(), d.as_ptr(), s.as_ptr())
    });
    assert_eq!(plan["data"]["remote_root"], "game-files/rc3-game", "{plan}");
    rig.server.clear_log();
    let done = rig.download("rc3-game");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    assert_eq!(
        std::fs::read(rig.root.join("game-rc3-game/old.bin")).unwrap(),
        old
    );
    for (path, range) in rig.server.log() {
        assert!(
            range.is_none() || path.ends_with("game-files/rc3-game/files/old.bin"),
            "read {path}"
        );
    }
}

#[test]
fn a_legacy_root_is_read_in_place_through_the_c_functions_over_a_partial_folder() {
    let rig = rig("ffi-legacy");
    let (d, s) = rig.folders("acnh");
    let app = c("acnh");
    let root = c(LEGACY);
    let late = body(8, 2_000);
    let entry = |path: &str, bytes: &[u8]| {
        format!(
            r#"{{"path":"{path}","size":{},"sha256":"{}"}}"#,
            bytes.len(),
            sha(bytes)
        )
    };
    // The legacy manifest has no `app_id`; its last file is not uploaded yet.
    let listing = format!(
        r#"{{"version":1,"files":[{},{},{}]}}"#,
        entry("lib/big.bin", &rig.big),
        entry("small.bin", &rig.small),
        entry("zz/late.bin", &late)
    );
    rig.server
        .put(&format!("{LEGACY}/manifest.json"), listing.into_bytes());
    rig.server
        .put(&format!("{LEGACY}/lib/big.bin"), rig.big.clone());
    rig.server
        .put(&format!("{LEGACY}/small.bin"), rig.small.clone());

    // The plain calls read `game-files/acnh/...`, where this app has nothing.
    let plain =
        envelope(unsafe { save_relay_game_files_plan(app.as_ptr(), d.as_ptr(), s.as_ptr()) });
    assert_eq!(plain["error"]["code"], "not_yet_uploaded", "{plain}");

    let plan = envelope(unsafe {
        save_relay_game_files_plan_legacy(app.as_ptr(), d.as_ptr(), s.as_ptr(), root.as_ptr())
    });
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["command"], "game-files-plan");
    assert_eq!(plan["data"]["remote_root"], LEGACY, "{plan}");
    assert_eq!(plan["data"]["files_total"], 3, "{plan}");

    // Pause is cancel, here too: stop inside big.bin, keep the checkpoint.
    let download = {
        let (a, d, s, r) = (app.clone(), d.clone(), s.clone(), root.clone());
        move || {
            envelope(unsafe {
                save_relay_game_files_download_legacy(
                    a.as_ptr(),
                    d.as_ptr(),
                    s.as_ptr(),
                    r.as_ptr(),
                )
            })
        }
    };
    rig.gate.arm();
    let worker = std::thread::spawn(download.clone());
    rig.gate.wait_reached();
    assert_eq!(
        envelope(save_relay_game_files_cancel())["data"]["running"],
        true
    );
    rig.gate.release();
    let paused = worker.join().unwrap();
    assert_eq!(paused["command"], "game-files-download");
    assert_eq!(paused["data"]["state"], "cancelled", "{paused}");

    // The next call continues from the checkpoint, installs what the folder holds and says
    // what is missing.
    rig.server.clear_log();
    let partial = download();
    assert_eq!(partial["ok"], false, "{partial}");
    assert_eq!(partial["error"]["code"], "not_yet_uploaded", "{partial}");
    assert_eq!(partial["error"]["class"], "not_yet_uploaded", "{partial}");
    assert!(
        partial["error"]["message"]
            .as_str()
            .unwrap()
            .contains("zz/late.bin"),
        "{partial}"
    );
    let starts = range_starts(&rig.server, "lib/big.bin");
    assert!(
        !starts.is_empty() && starts[0] >= CHUNK,
        "resumed from {starts:?}"
    );
    let game = rig.root.join("game-acnh");
    assert_eq!(std::fs::read(game.join("lib/big.bin")).unwrap(), rig.big);
    assert_eq!(std::fs::read(game.join("small.bin")).unwrap(), rig.small);
    assert!(!game.join("zz/late.bin").exists());
    let progress = envelope(save_relay_game_files_progress());
    assert_eq!(progress["data"]["app_id"], "acnh", "{progress}");
    assert_eq!(progress["data"]["state"], "error", "{progress}");
    // Everything was read from the legacy folder, in place.
    for (path, _) in rig.server.log() {
        assert!(path.contains(LEGACY), "read {path}");
    }

    // The rest arrives: only it is fetched.
    rig.server
        .put(&format!("{LEGACY}/zz/late.bin"), late.clone());
    rig.server.clear_log();
    let done = download();
    assert_eq!(done["data"]["state"], "complete", "{done}");
    assert_eq!(std::fs::read(game.join("zz/late.bin")).unwrap(), late);
    assert!(range_starts(&rig.server, "big.bin").is_empty());
    assert!(range_starts(&rig.server, "small.bin").is_empty());

    // The root is the host's to give, as a plain relative folder; never absent, never a way out.
    let none = envelope(unsafe {
        save_relay_game_files_plan_legacy(app.as_ptr(), d.as_ptr(), s.as_ptr(), std::ptr::null())
    });
    assert_eq!(none["error"]["code"], "usage", "{none}");
    for bad in ["../elsewhere", "/absolute", "a\\b", ""] {
        let refused = envelope(unsafe {
            save_relay_game_files_download_legacy(
                app.as_ptr(),
                d.as_ptr(),
                s.as_ptr(),
                c(bad).as_ptr(),
            )
        });
        assert_eq!(refused["error"]["code"], "usage", "{bad:?}: {refused}");
    }
    // And a legacy manifest may not name the player's own files.
    let evil = format!(
        r#"{{"version":1,"files":[{}]}}"#,
        entry("user/save.dat", b"abc")
    );
    rig.server
        .put(&format!("{LEGACY}/manifest.json"), evil.into_bytes());
    let refused = envelope(unsafe {
        save_relay_game_files_plan_legacy(app.as_ptr(), d.as_ptr(), s.as_ptr(), root.as_ptr())
    });
    assert_eq!(refused["error"]["code"], "manifest_invalid", "{refused}");
}

#[test]
fn a_download_the_device_has_no_room_for_is_storage_full_before_a_file_is_fetched() {
    let rig = rig("ffi-storage-full");
    // A file of 2^60 bytes: no device has room for it, and its bytes are never asked for.
    let huge: u64 = 1 << 60;
    let listing = format!(
        r#"{{"version":1,"app_id":"huge-app","files":[{{"path":"small.bin","size":{},"sha256":"{}"}},{{"path":"huge.bin","size":{huge},"sha256":"{}"}}]}}"#,
        rig.small.len(),
        sha(&rig.small),
        "ab".repeat(32)
    );
    rig.server.put(
        &format!("game-files/huge-app/{OS}/manifest.json"),
        listing.into_bytes(),
    );
    rig.server.put(
        &format!("game-files/huge-app/{OS}/files/small.bin"),
        rig.small.clone(),
    );
    let (d, s) = rig.folders("huge-app");
    let plan = envelope(unsafe {
        save_relay_game_files_plan(c("huge-app").as_ptr(), d.as_ptr(), s.as_ptr())
    });
    assert_eq!(plan["ok"], true, "{plan}");
    let free = plan["data"]["bytes_free"].as_u64().unwrap();
    assert!(
        free < plan["data"]["bytes_to_fetch"].as_u64().unwrap(),
        "{plan}"
    );

    rig.server.clear_log();
    let full = rig.download("huge-app");
    assert_eq!(full["ok"], false, "{full}");
    assert_eq!(full["command"], "game-files-download");
    assert_eq!(full["error"]["code"], "storage_full", "{full}");
    assert_eq!(full["error"]["class"], "fatal", "{full}");
    assert!(
        rig.server.log().iter().all(|(_, range)| range.is_none()),
        "a payload byte was requested: {:?}",
        rig.server.log()
    );
    assert!(!rig.root.join("game-huge-app/small.bin").exists());
    let progress = envelope(save_relay_game_files_progress());
    assert_eq!(progress["data"]["app_id"], "huge-app", "{progress}");
    assert_eq!(progress["data"]["state"], "error", "{progress}");

    // The slot is free again, and a game that fits downloads.
    let done = rig.download("ios-three");
    assert_eq!(done["data"]["state"], "complete", "{done}");
}

#[test]
fn a_blocked_content_host_is_download_host_blocked_in_the_envelope() {
    use std::sync::atomic::Ordering::SeqCst;
    let rig = rig("ffi-blocked");
    // The content host is blocked, the API host answers.
    rig.gate.block_content.store(true, SeqCst);
    let blocked = rig.download("ios-two");
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert_eq!(
        blocked["error"]["code"], "download_host_blocked",
        "{blocked}"
    );
    assert_eq!(blocked["error"]["class"], "fatal");
    let message = blocked["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("content.dropboxapi.com") && message.ends_with("content.dropboxapi.com"),
        "{message}"
    );
    assert!(
        !message.contains("://") && !message.contains('?'),
        "{message}"
    );
    assert_eq!(rig.progress()["data"]["state"], "error");

    // A working network afterwards completes the same download.
    rig.gate.block_content.store(false, SeqCst);
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
}

// ---------------------------------------------------------------------------------------
// #502: the offline installed check behind the C interface.
// ---------------------------------------------------------------------------------------

fn installed_envelope(app: &CString, dest: &CString, state: &CString) -> Value {
    envelope(unsafe {
        save_relay_game_files_installed(app.as_ptr(), dest.as_ptr(), state.as_ptr())
    })
}

fn installed_with_verify_envelope(
    app: &CString,
    dest: &CString,
    state: &CString,
    verify: bool,
) -> Value {
    envelope(unsafe {
        save_relay_game_files_installed_with_verify(
            app.as_ptr(),
            dest.as_ptr(),
            state.as_ptr(),
            i32::from(verify),
        )
    })
}

#[test]
fn ffi_installed_refuses_null_non_utf8_and_invalid_app_ids() {
    let rig = rig("ffi-installed-arguments");
    let (dest, state) = rig.folders("ios-two");
    let app = c("ios-two");
    let valid = [app.as_ptr(), dest.as_ptr(), state.as_ptr()];
    let non_utf8 = CString::new(vec![0xff]).unwrap();
    for (index, name) in ["app_id", "dest_dir", "state_dir"].into_iter().enumerate() {
        for (bad, problem) in [
            (std::ptr::null(), "is null"),
            (non_utf8.as_ptr(), "is not valid UTF-8"),
        ] {
            let mut args = valid;
            args[index] = bad;
            let answer =
                envelope(unsafe { save_relay_game_files_installed(args[0], args[1], args[2]) });
            assert_eq!(answer["ok"], false, "{answer}");
            assert_eq!(answer["command"], "game-files-installed", "{answer}");
            assert_eq!(answer["error"]["code"], "usage", "{answer}");
            assert_eq!(answer["error"]["class"], "fatal", "{answer}");
            assert_eq!(answer["error"]["message"], format!("{name} {problem}"));
        }
    }
    for bad_id in ["", "Bad/Id", "../escape", &"a".repeat(129)] {
        let answer = installed_envelope(&c(bad_id), &dest, &state);
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["error"]["code"], "usage", "{answer}");
        assert_eq!(answer["error"]["class"], "fatal", "{answer}");
    }
    assert!(!rig.root.join("game").exists());
    assert!(!rig.root.join("state").exists());
}

#[test]
fn ffi_installed_matches_the_engine_for_ready_truncated_and_busy() {
    let rig = rig("ffi-installed");
    let (dest_c, state_c) = rig.folders("ios-two");
    // A complete download writes the ownership record the check reads.
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let dest = rig.root.join("game");
    let state = rig.root.join("state");
    let app = c("ios-two");

    // Ready: the record names every file at its recorded size.
    let answer = installed_envelope(&app, &dest_c, &state_c);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["command"], "game-files-installed", "{answer}");
    let engine_answer = engine::installed("ios-two", &dest, &state).unwrap();
    assert_eq!(
        answer["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{answer}"
    );
    assert_eq!(answer["data"]["ready"], true, "{answer}");
    assert_eq!(answer["data"]["busy"], false, "{answer}");

    // A truncated recorded file is named, and the engine agrees on which one.
    std::fs::write(dest.join("sub/small.bin"), &rig.small[..10]).unwrap();
    let answer = installed_envelope(&app, &dest_c, &state_c);
    let engine_answer = engine::installed("ios-two", &dest, &state).unwrap();
    assert_eq!(
        answer["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{answer}"
    );
    assert_eq!(answer["data"]["ready"], false, "{answer}");
    assert_eq!(answer["data"]["missing"], "sub/small.bin", "{answer}");

    // A download holding the state lock answers busy, without waiting.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(state.join("lock"))
        .unwrap();
    held.try_lock().unwrap();
    let answer = installed_envelope(&app, &dest_c, &state_c);
    let engine_answer = engine::installed("ios-two", &dest, &state).unwrap();
    assert_eq!(
        answer["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{answer}"
    );
    assert_eq!(answer["data"]["busy"], true, "{answer}");
    assert_eq!(answer["data"]["ready"], false, "{answer}");
    drop(held);
}

#[test]
fn ffi_installed_answers_verified_false_for_a_ready_install() {
    let rig = rig("ffi-installed-verified-field");
    let (dest_c, state_c) = rig.folders("ios-two");
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let app = c("ios-two");
    let answer = installed_envelope(&app, &dest_c, &state_c);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["ready"], true, "{answer}");
    assert_eq!(answer["data"]["verified"], false, "{answer}");
    assert!(answer["data"].get("changed").is_none(), "{answer}");
}

#[test]
fn game_files_version_is_7() {
    assert_eq!(save_relay_game_files_version(), 7);
}

#[test]
fn installed_with_verify_zero_is_the_size_only_answer() {
    let rig = rig("ffi-installed-verify-zero");
    let (dest_c, state_c) = rig.folders("ios-two");
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let app = c("ios-two");

    let plain = installed_envelope(&app, &dest_c, &state_c);
    assert_eq!(plain["data"]["ready"], true, "{plain}");
    assert_eq!(plain["data"]["verified"], false, "{plain}");
    assert!(plain["data"].get("changed").is_none(), "{plain}");

    // verify 0 asks for the same size-only check, so the answer is the plain one, byte for byte.
    let off = installed_with_verify_envelope(&app, &dest_c, &state_c, false);
    assert_eq!(off["ok"], true, "{off}");
    assert_eq!(off["command"], "game-files-installed", "{off}");
    assert_eq!(off["data"], plain["data"], "{off}");
    let engine_answer =
        engine::installed("ios-two", &rig.root.join("game"), &rig.root.join("state")).unwrap();
    assert_eq!(
        off["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{off}"
    );
}

#[test]
fn installed_with_verify_passes_an_untouched_install() {
    let rig = rig("ffi-installed-verify-pass");
    let (dest_c, state_c) = rig.folders("ios-two");
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let app = c("ios-two");

    let answer = installed_with_verify_envelope(&app, &dest_c, &state_c, true);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["ready"], true, "{answer}");
    assert_eq!(answer["data"]["verified"], true, "{answer}");
    assert!(answer["data"].get("changed").is_none(), "{answer}");
    assert!(answer["data"].get("missing").is_none(), "{answer}");
    let engine_answer =
        engine::installed_verified("ios-two", &rig.root.join("game"), &rig.root.join("state"))
            .unwrap();
    assert_eq!(
        answer["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{answer}"
    );
}

#[test]
fn installed_with_verify_catches_a_flipped_byte() {
    let rig = rig("ffi-installed-verify-flipped");
    let (dest_c, state_c) = rig.folders("ios-two");
    let done = rig.download("ios-two");
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let app = c("ios-two");

    // Flip one byte in the middle of `big.bin`, leaving its size unchanged.
    let path = rig.root.join("game/big.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x80;
    std::fs::write(&path, &bytes).unwrap();

    // The size-only call still says ready: only the hash pass can see the difference.
    let plain = installed_envelope(&app, &dest_c, &state_c);
    assert_eq!(plain["data"]["ready"], true, "{plain}");
    assert_eq!(plain["data"]["verified"], false, "{plain}");

    let changed = installed_with_verify_envelope(&app, &dest_c, &state_c, true);
    assert_eq!(changed["ok"], true, "{changed}");
    assert_eq!(changed["data"]["ready"], false, "{changed}");
    assert_eq!(changed["data"]["verified"], false, "{changed}");
    assert_eq!(changed["data"]["changed"], "big.bin", "{changed}");
    let engine_answer =
        engine::installed_verified("ios-two", &rig.root.join("game"), &rig.root.join("state"))
            .unwrap();
    assert_eq!(
        changed["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{changed}"
    );
}

#[test]
fn installed_with_verify_refuses_null_pointers() {
    let rig = rig("ffi-installed-verify-arguments");
    let (dest, state) = rig.folders("ios-two");
    let app = c("ios-two");
    let valid = [app.as_ptr(), dest.as_ptr(), state.as_ptr()];
    let non_utf8 = CString::new(vec![0xff]).unwrap();
    for (index, name) in ["app_id", "dest_dir", "state_dir"].into_iter().enumerate() {
        for (bad, problem) in [
            (std::ptr::null(), "is null"),
            (non_utf8.as_ptr(), "is not valid UTF-8"),
        ] {
            let mut args = valid;
            args[index] = bad;
            let answer = envelope(unsafe {
                save_relay_game_files_installed_with_verify(args[0], args[1], args[2], 1)
            });
            assert_eq!(answer["ok"], false, "{answer}");
            assert_eq!(answer["command"], "game-files-installed", "{answer}");
            assert_eq!(answer["error"]["code"], "usage", "{answer}");
            assert_eq!(answer["error"]["class"], "fatal", "{answer}");
            assert_eq!(answer["error"]["message"], format!("{name} {problem}"));
        }
    }
    for bad_id in ["", "Bad/Id", "../escape", &"a".repeat(129)] {
        let answer = installed_with_verify_envelope(&c(bad_id), &dest, &state, true);
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(answer["error"]["code"], "usage", "{answer}");
        assert_eq!(answer["error"]["class"], "fatal", "{answer}");
    }
    assert!(!rig.root.join("game").exists());
    assert!(!rig.root.join("state").exists());
}

#[test]
fn ffi_installed_recovers_an_interrupted_update_like_the_engine() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = folder("ffi-installed-interrupted");
    let (home, data, config) = (root.join("h"), root.join("d"), root.join("c"));
    for dir in [&home, &data, &config] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let paths = [&home, &data, &config].map(|p| c(p.to_str().unwrap()));
    let host = SaveRelayHost {
        home: paths[0].as_ptr(),
        data: paths[1].as_ptr(),
        config: paths[2].as_ptr(),
        ..native_host(&paths[0])
    };
    let init: Value =
        serde_json::from_str(&unsafe { init_with_net(&host, None, None, ClientSet::shipped()) })
            .unwrap();
    assert_eq!(init["ok"], true, "{init}");

    let app = "ios-two";
    let dest = root.join("game");
    let state = root.join("state");
    let keep = body(1, 900);
    let change_v1 = body(2, 700);
    let change_v2 = body(3, 700);
    let options = Options {
        chunk: 200,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    };
    let v1 = MemorySource::new(app, &[("keep.bin", &keep), ("change.bin", &change_v1)]);
    engine::run(
        v1.as_ref(),
        app,
        &dest,
        &state,
        &options,
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();
    assert!(state.join("installed.json").is_file());

    // Leave an update interrupted at the journal, as a killed process would.
    let v2 = MemorySource::new(app, &[("keep.bin", &keep), ("change.bin", &change_v2)]);
    let crash = Options {
        crash_at: Some(Arc::new(|b| b == Boundary::JournalWritten)),
        ..options.clone()
    };
    let crashed = engine::run(
        v2.as_ref(),
        app,
        &dest,
        &state,
        &crash,
        &std::sync::atomic::AtomicBool::new(false),
        &mut |_| {},
    );
    assert!(
        matches!(&crashed, Err(Error::Io(message)) if message.contains("crash injected")),
        "{crashed:?}"
    );
    assert!(state.join("update.json").is_file());

    // The C call alone finishes (or undoes) the update and answers ready; the engine then
    // agrees, and the journal is gone.
    let (dest_c, state_c) = (c(dest.to_str().unwrap()), c(state.to_str().unwrap()));
    let answer = installed_envelope(&c(app), &dest_c, &state_c);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["ready"], true, "{answer}");
    assert!(!state.join("update.json").exists(), "{answer}");
    let engine_answer = engine::installed(app, &dest, &state).unwrap();
    assert_eq!(
        answer["data"],
        serde_json::to_value(&engine_answer).unwrap(),
        "{answer}"
    );
}

// --- #370: one file the app downloaded itself ---

/// The manifest of `files` for `ios-two`, as the app holds it.
fn external_manifest(files: &[(&str, &[u8])]) -> CString {
    c(std::str::from_utf8(&manifest("ios-two", files)).unwrap())
}

/// Write `bytes` where an app's own transfer would leave them.
fn downloaded(rig: &Rig, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let folder = rig.root.join("transfer");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(name);
    std::fs::write(&file, bytes).unwrap();
    file
}

fn publish_external(rig: &Rig, manifest: &CString, path: &str, file: &std::path::Path) -> Value {
    let (app, path, file) = (c("ios-two"), c(path), c(file.to_str().unwrap()));
    let (dest, state) = rig.folders("ios-two");
    let answer = envelope(unsafe {
        save_relay_game_files_publish_external(
            app.as_ptr(),
            dest.as_ptr(),
            state.as_ptr(),
            manifest.as_ptr(),
            path.as_ptr(),
            file.as_ptr(),
        )
    });
    assert_eq!(answer["command"], "game-files-publish-external", "{answer}");
    answer
}

fn modified(path: &std::path::Path) -> std::time::SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

/// Give `path` an old modification time, so that any rewrite of it shows.
fn backdate(path: &std::path::Path) -> std::time::SystemTime {
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(old).unwrap();
    drop(file);
    modified(path)
}

/// The one part file in the state folder.
fn only_part(rig: &Rig) -> std::path::PathBuf {
    let mut parts: Vec<_> = std::fs::read_dir(rig.root.join("state").join("parts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "part"))
        .collect();
    assert_eq!(parts.len(), 1, "{parts:?}");
    parts.remove(0)
}

fn installed_ready(rig: &Rig) -> bool {
    let (dest, state) = rig.folders("ios-two");
    installed_envelope(&c("ios-two"), &dest, &state)["data"]["ready"] == true
}

fn code(answer: &Value) -> &str {
    assert_eq!(answer["ok"], false, "{answer}");
    answer["error"]["code"].as_str().unwrap()
}

#[test]
fn external_files_are_published_one_by_one_until_the_install_is_ready() {
    let rig = rig("ffi-external-one-by-one");
    let files: &[(&str, &[u8])] = &[
        ("big.bin", &rig.big),
        ("sub/small.bin", &rig.small),
        ("empty.txt", b""),
    ];
    let manifest = external_manifest(files);
    let game = rig.root.join("game");

    let big = downloaded(&rig, "one.tmp", &rig.big);
    let first = publish_external(&rig, &manifest, "big.bin", &big);
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(
        first["data"],
        serde_json::json!({
            "path": "big.bin", "state": "published",
            "files_done": 2, "files_total": 3, "ready": false, "missing": "sub/small.bin"
        })
    );
    assert!(!big.exists(), "the library owns it");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), rig.big);
    assert!(!installed_ready(&rig));

    // Again, with the file gone: ok, and neither the published file nor the state is touched.
    let session = rig.root.join("state").join("session.json");
    let record = rig.root.join("state").join("installed.json");
    let stamp = backdate(&game.join("big.bin"));
    let session_stamp = backdate(&session);
    let again = publish_external(&rig, &manifest, "big.bin", &big);
    assert_eq!(again["data"]["state"], "published", "{again}");
    assert_eq!(again["data"]["ready"], false);
    assert_eq!(modified(&game.join("big.bin")), stamp);
    assert_eq!(modified(&session), session_stamp);
    assert!(!record.exists());

    let small = downloaded(&rig, "two.tmp", &rig.small);
    let last = publish_external(&rig, &manifest, "sub/small.bin", &small);
    assert_eq!(last["data"]["ready"], true, "{last}");
    assert_eq!(last["data"]["files_done"], 3);
    assert!(last["data"].get("missing").is_none(), "{last}");
    assert!(!small.exists());
    assert_eq!(std::fs::read(game.join("empty.txt")).unwrap(), b"");
    assert!(installed_ready(&rig));

    // A second transfer of an installed file: ok, the install is untouched, the copy is taken.
    let stamps = [&session, &record].map(|path| backdate(path));
    let extra = downloaded(&rig, "three.tmp", &rig.big);
    let ready = publish_external(&rig, &manifest, "big.bin", &extra);
    assert_eq!(ready["data"]["ready"], true, "{ready}");
    assert!(!extra.exists());
    assert_eq!(modified(&game.join("big.bin")), stamp);
    assert_eq!([&session, &record].map(|path| modified(path)), stamps);

    // With another file gone the install is not ready, and still nothing is touched.
    std::fs::remove_file(game.join("sub").join("small.bin")).unwrap();
    let partial = publish_external(&rig, &manifest, "big.bin", &extra);
    assert_eq!(
        partial["data"],
        serde_json::json!({
            "path": "big.bin", "state": "published",
            "files_done": 2, "files_total": 3, "ready": false, "missing": "sub/small.bin"
        })
    );
    assert!(!installed_ready(&rig));
    assert_eq!([&session, &record].map(|path| modified(path)), stamps);
    let small = downloaded(&rig, "small-again.tmp", &rig.small);
    let whole = publish_external(&rig, &manifest, "sub/small.bin", &small);
    assert_eq!(whole["data"]["ready"], true, "{whole}");
    assert!(installed_ready(&rig));

    // A file that went missing is put back.
    std::fs::remove_file(game.join("big.bin")).unwrap();
    let repair = downloaded(&rig, "four.tmp", &rig.big);
    let repaired = publish_external(&rig, &manifest, "big.bin", &repair);
    assert_eq!(repaired["data"]["ready"], true, "{repaired}");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), rig.big);
    assert!(installed_ready(&rig));

    let unknown = publish_external(&rig, &manifest, "other.bin", &repair);
    assert_eq!(code(&unknown), "usage", "{unknown}");
}

/// `missing` can name an installed file that was changed. It is never replaced, so the caller
/// gets a conflict until that file is out of the way; cleanup does not touch it.
#[test]
fn a_changed_installed_file_has_to_go_before_it_is_handed_over() {
    let rig = rig("ffi-external-changed");
    let manifest = external_manifest(&[("big.bin", &rig.big), ("sub/small.bin", &rig.small)]);
    let big = downloaded(&rig, "one.tmp", &rig.big);
    publish_external(&rig, &manifest, "big.bin", &big);
    let small = downloaded(&rig, "two.tmp", &rig.small);
    let done = publish_external(&rig, &manifest, "sub/small.bin", &small);
    assert_eq!(done["data"]["ready"], true, "{done}");

    let changed = rig.root.join("game").join("sub").join("small.bin");
    std::fs::write(&changed, b"changed").unwrap();
    let answer = publish_external(&rig, &manifest, "big.bin", &big);
    assert_eq!(answer["data"]["ready"], false, "{answer}");
    assert_eq!(answer["data"]["missing"], "sub/small.bin");

    let small = downloaded(&rig, "three.tmp", &rig.small);
    let state = c(rig.root.join("state").to_str().unwrap());
    for _ in 0..2 {
        let answer = publish_external(&rig, &manifest, "sub/small.bin", &small);
        assert_eq!(code(&answer), "destination_conflict", "{answer}");
        assert_eq!(std::fs::read(&small).unwrap(), rig.small);
        assert_eq!(std::fs::read(&changed).unwrap(), b"changed");
        let cleaned = envelope(unsafe { save_relay_game_files_cleanup(state.as_ptr()) });
        assert_eq!(cleaned["ok"], true, "{cleaned}");
    }

    std::fs::remove_file(&changed).unwrap();
    let answer = publish_external(&rig, &manifest, "sub/small.bin", &small);
    assert_eq!(answer["data"]["ready"], true, "{answer}");
    assert_eq!(std::fs::read(&changed).unwrap(), rig.small);
    assert!(installed_ready(&rig));
}

#[test]
fn external_files_that_fail_a_check_are_left_where_they_are() {
    let rig = rig("ffi-external-refused");
    let manifest = external_manifest(&[("big.bin", &rig.big), ("sub/small.bin", &rig.small)]);
    let game = rig.root.join("game");

    let short = downloaded(&rig, "short.tmp", &rig.big[..1000]);
    let answer = publish_external(&rig, &manifest, "big.bin", &short);
    assert_eq!(code(&answer), "integrity_failed", "{answer}");
    assert_eq!(std::fs::read(&short).unwrap(), &rig.big[..1000]);

    let wrong_bytes = body(9, rig.big.len());
    let wrong = downloaded(&rig, "wrong.tmp", &wrong_bytes);
    let answer = publish_external(&rig, &manifest, "big.bin", &wrong);
    assert_eq!(code(&answer), "integrity_failed", "{answer}");
    assert_eq!(std::fs::read(&wrong).unwrap(), wrong_bytes);
    assert!(!game.join("big.bin").exists());
    assert!(!rig.root.join("state").exists(), "nothing was begun");

    // Inside the game folder or the state folder is not a place an app downloads to.
    for folder in ["game", "state"] {
        let folder = rig.root.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        let inside = folder.join("inside.tmp");
        std::fs::write(&inside, &rig.big).unwrap();
        let answer = publish_external(&rig, &manifest, "big.bin", &inside);
        assert_eq!(code(&answer), "destination_conflict", "{answer}");
        assert!(inside.exists());
        std::fs::remove_file(inside).unwrap();
    }

    // Another name of one file is not a file of its own.
    let original = downloaded(&rig, "original.tmp", &rig.big);
    let linked = original.with_file_name("linked.tmp");
    std::fs::hard_link(&original, &linked).unwrap();
    let answer = publish_external(&rig, &manifest, "big.bin", &linked);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert!(original.exists() && linked.exists());
    std::fs::remove_file(linked).unwrap();

    // A different file at the manifest's path is never overwritten.
    std::fs::write(game.join("big.bin"), b"the player's own").unwrap();
    let answer = publish_external(&rig, &manifest, "big.bin", &original);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert!(original.exists());
    assert_eq!(
        std::fs::read(game.join("big.bin")).unwrap(),
        b"the player's own"
    );
}

#[cfg(unix)]
#[test]
fn a_link_in_place_of_the_external_file_is_refused() {
    let rig = rig("ffi-external-link");
    let manifest = external_manifest(&[("big.bin", &rig.big)]);
    let real = downloaded(&rig, "real.tmp", &rig.big);
    let link = real.with_file_name("link.tmp");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let answer = publish_external(&rig, &manifest, "big.bin", &link);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert!(real.exists() && link.symlink_metadata().is_ok());
    assert!(!rig.root.join("game").join("big.bin").exists());
}

#[test]
fn an_external_file_is_never_taken_from_or_written_into_a_saves_folder() {
    let rig = rig("ffi-external-protected");
    let root = rig.root.clone();
    let saves = root.join("game").join("profile");
    std::fs::create_dir_all(&saves).unwrap();
    let store = save_relay::local::LocalStore::new(save_relay::platform::AppDirs::from_vars(
        &save_relay::platform::PathVars {
            home: root.join("h"),
            data: root.join("d"),
            config: root.join("c"),
            documents: None,
        },
    ));
    store
        .save_game(&save_relay::local::GameRecord {
            manifest: save_relay::manifest::Manifest::from_json(
                r#"{"format":1,"id":"demo-game","name":"Demo Game","saves_from":"launcher","saves":{},"include":["**/*.sav"]}"#,
            )
            .unwrap(),
            saves_dir: Some(saves.clone()),
        })
        .unwrap();

    let inside = saves.join("slot.sav");
    std::fs::write(&inside, &rig.big).unwrap();
    let manifest = external_manifest(&[("big.bin", &rig.big)]);
    let answer = publish_external(&rig, &manifest, "big.bin", &inside);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert_eq!(std::fs::read(&inside).unwrap(), rig.big);

    let into_saves = external_manifest(&[("profile/slot.sav", &rig.small)]);
    let file = downloaded(&rig, "save.tmp", &rig.small);
    let answer = publish_external(&rig, &into_saves, "profile/slot.sav", &file);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert!(file.exists());
    assert_eq!(std::fs::read(&inside).unwrap(), rig.big);
}

#[test]
fn an_external_update_is_staged_and_committed_by_the_last_file() {
    let rig = rig("ffi-external-update");
    let old: &[(&str, &[u8])] = &[("big.bin", &rig.big), ("sub/small.bin", &rig.small)];
    let manifest = external_manifest(old);
    for (path, bytes) in old {
        let file = downloaded(&rig, "old.tmp", bytes);
        assert_eq!(publish_external(&rig, &manifest, path, &file)["ok"], true);
    }
    let game = rig.root.join("game");
    let (new_big, new_small) = (body(6, 500_000), body(7, 900));
    let update = external_manifest(&[("big.bin", &new_big), ("sub/small.bin", &new_small)]);

    let file = downloaded(&rig, "big.tmp", &new_big);
    // A player's change at the path itself refuses the file before it is taken.
    std::fs::write(game.join("big.bin"), b"changed by hand").unwrap();
    let answer = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert_eq!(std::fs::read(&file).unwrap(), new_big);
    std::fs::write(game.join("big.bin"), &rig.big).unwrap();
    let staged = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(staged["data"]["state"], "staged", "{staged}");
    assert_eq!(staged["data"]["files_done"], 1);
    assert_eq!(staged["data"]["ready"], false);
    assert!(!file.exists());
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), rig.big);
    let again = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(again["data"]["state"], "staged", "{again}");

    // The last file meets a player's change to the other: nothing moves, and the app keeps it.
    std::fs::write(game.join("big.bin"), b"changed by hand").unwrap();
    let last = downloaded(&rig, "small.tmp", &new_small);
    let answer = publish_external(&rig, &update, "sub/small.bin", &last);
    assert_eq!(code(&answer), "destination_conflict", "{answer}");
    assert_eq!(std::fs::read(&last).unwrap(), new_small);
    assert_eq!(
        std::fs::read(game.join("sub/small.bin")).unwrap(),
        rig.small
    );

    std::fs::write(game.join("big.bin"), &rig.big).unwrap();
    let done = publish_external(&rig, &update, "sub/small.bin", &last);
    assert_eq!(done["data"]["ready"], true, "{done}");
    assert_eq!(done["data"]["state"], "published");
    assert!(!last.exists());
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), new_big);
    assert_eq!(
        std::fs::read(game.join("sub/small.bin")).unwrap(),
        new_small
    );
    assert!(installed_ready(&rig));
}

/// Install two files through the call, then answer the manifest and bytes of an update to both.
fn external_update(rig: &Rig) -> (CString, Vec<u8>, Vec<u8>) {
    let old: &[(&str, &[u8])] = &[("big.bin", &rig.big), ("sub/small.bin", &rig.small)];
    let manifest = external_manifest(old);
    for (path, bytes) in old {
        let file = downloaded(rig, "old.tmp", bytes);
        assert_eq!(publish_external(rig, &manifest, path, &file)["ok"], true);
    }
    let (big, small) = (body(6, 500_000), body(7, 900));
    let update = external_manifest(&[("big.bin", &big), ("sub/small.bin", &small)]);
    (update, big, small)
}

#[test]
fn a_damaged_staged_file_is_named_and_replaced() {
    let rig = rig("ffi-external-damaged");
    let (update, big, small) = external_update(&rig);
    let file = downloaded(&rig, "big.tmp", &big);
    let staged = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(staged["data"]["state"], "staged", "{staged}");
    let part = only_part(&rig);
    let damage = || std::fs::write(&part, vec![0; big.len()]).unwrap();

    // A good copy replaces the damaged part instead of being thrown away.
    damage();
    let file = downloaded(&rig, "big.tmp", &big);
    let again = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(again["data"]["state"], "staged", "{again}");
    assert_eq!(std::fs::read(&part).unwrap(), big);

    // Damage found by the last file: that file stays, the damaged one is asked for again.
    damage();
    let last = downloaded(&rig, "small.tmp", &small);
    let answer = publish_external(&rig, &update, "sub/small.bin", &last);
    assert_eq!(
        answer["data"],
        serde_json::json!({
            "path": "sub/small.bin", "state": "staged",
            "files_done": 1, "files_total": 2, "ready": false, "missing": "big.bin"
        }),
        "{answer}"
    );
    assert!(!last.exists());
    let game = rig.root.join("game");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), rig.big);

    let file = downloaded(&rig, "big.tmp", &big);
    let done = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(done["data"]["ready"], true, "{done}");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(game.join("sub/small.bin")).unwrap(), small);
    assert!(installed_ready(&rig));
}

#[test]
fn a_write_protected_external_file_becomes_a_writable_part() {
    let rig = rig("ffi-external-protected-mode");
    let read_only = |name: &str, bytes: &[u8]| {
        let file = downloaded(&rig, name, bytes);
        let mut mode = std::fs::metadata(&file).unwrap().permissions();
        mode.set_readonly(true);
        std::fs::set_permissions(&file, mode).unwrap();
        file
    };
    let writable = |path: &std::path::Path| {
        let mode = std::fs::metadata(path).unwrap().permissions();
        assert!(!mode.readonly(), "{}", path.display());
    };
    let game = rig.root.join("game");

    // A first install. The mode is asserted because root may write whatever it says.
    let manifest = external_manifest(&[("big.bin", &rig.big), ("sub/small.bin", &rig.small)]);
    for (path, bytes) in [("big.bin", &rig.big), ("sub/small.bin", &rig.small)] {
        let file = read_only("first.tmp", bytes);
        let answer = publish_external(&rig, &manifest, path, &file);
        assert_eq!(answer["data"]["state"], "published", "{answer}");
        writable(&game.join(path));
    }
    assert!(installed_ready(&rig));

    // An update, where the commit opens the staged part later.
    let (update, big, small) = external_update(&rig);
    let file = read_only("big.tmp", &big);
    let staged = publish_external(&rig, &update, "big.bin", &file);
    assert_eq!(staged["data"]["state"], "staged", "{staged}");
    writable(&only_part(&rig));
    let last = read_only("small.tmp", &small);
    let done = publish_external(&rig, &update, "sub/small.bin", &last);
    assert_eq!(done["data"]["ready"], true, "{done}");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), big);
}

#[test]
fn an_external_publish_is_busy_while_a_download_runs() {
    let rig = rig("ffi-external-busy");
    let manifest = external_manifest(&[("one.bin", &rig.small)]);
    let file = downloaded(&rig, "one.tmp", &rig.small);
    rig.gate.arm();
    let download = rig.download_on_thread("ios-two");
    rig.gate.wait_reached();
    let answer = publish_external(&rig, &manifest, "one.bin", &file);
    assert_eq!(code(&answer), "busy", "{answer}");
    assert!(file.exists());
    rig.gate.release();
    download.join().unwrap();
}

// --- #882: the read-only install ---

/// Unix: no write bit at all. Windows: the read-only attribute.
fn locked(rig: &Rig, rel: &str) -> bool {
    std::fs::symlink_metadata(rig.root.join("game").join(rel))
        .unwrap()
        .permissions()
        .readonly()
}

/// `save_relay_game_files_download_read_only` for `app`, with these optional arguments.
fn download_read_only(
    rig: &Rig,
    app: &str,
    legacy_root: Option<&str>,
    expect_build_ids: Option<&str>,
    expect_abi: Option<&str>,
) -> Value {
    let (dest, state) = rig.folders(app);
    let app = c(app);
    let (root, ids) = (legacy_root.map(c), expect_build_ids.map(c));
    let abi = expect_abi.map(c);
    let raw = |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    let answer = envelope(unsafe {
        save_relay_game_files_download_read_only(
            app.as_ptr(),
            dest.as_ptr(),
            state.as_ptr(),
            raw(&root),
            raw(&ids),
            raw(&abi),
        )
    });
    assert_eq!(answer["command"], "game-files-download", "{answer}");
    answer
}

#[test]
fn a_read_only_download_locks_the_install_and_a_plain_one_keeps_it_locked() {
    let rig = rig("ffi-read-only");
    let done = download_read_only(&rig, "ios-two", None, None, None);
    assert_eq!(done["data"]["state"], "complete", "{done}");
    for rel in ["big.bin", "sub/small.bin", "sub"] {
        assert!(locked(&rig, rel), "{rel}");
    }
    assert!(!locked(&rig, ""), "the game folder itself");
    assert!(installed_ready(&rig));

    // A plain download over it fetches nothing and keeps the lock.
    rig.server.clear_log();
    let again = rig.download("ios-two");
    assert_eq!(again["data"]["state"], "complete", "{again}");
    assert!(rig
        .server
        .log()
        .iter()
        .all(|(p, _)| p.ends_with("manifest.json")));
    assert!(locked(&rig, "big.bin") && locked(&rig, "sub"));

    // So does an update, for the files it adds too.
    let (big, new) = (body(8, 500_000), body(9, 77));
    rig.server
        .put_game("ios-two", &[("big.bin", &big), ("sub/new.bin", &new)]);
    let updated = rig.download("ios-two");
    assert_eq!(updated["data"]["state"], "complete", "{updated}");
    let game = rig.root.join("game");
    assert_eq!(std::fs::read(game.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(game.join("sub/new.bin")).unwrap(), new);
    assert!(!game.join("sub/small.bin").exists());
    for rel in ["big.bin", "sub/new.bin", "sub"] {
        assert!(locked(&rig, rel), "{rel}");
    }
}

#[test]
fn a_plain_download_locks_nothing_until_a_read_only_one_asks() {
    let rig = rig("ffi-read-only-later");
    assert_eq!(rig.download("ios-two")["data"]["state"], "complete");
    for rel in ["big.bin", "sub/small.bin", "sub"] {
        assert!(!locked(&rig, rel), "{rel}");
    }
    let record = rig.root.join("state/installed.json");
    assert!(!std::fs::read_to_string(&record)
        .unwrap()
        .contains("read_only"));
    rig.server.clear_log();
    let done = download_read_only(&rig, "ios-two", None, None, None);
    assert_eq!(done["data"]["state"], "complete", "{done}");
    assert!(rig
        .server
        .log()
        .iter()
        .all(|(p, _)| p.ends_with("manifest.json")));
    assert!(locked(&rig, "big.bin") && locked(&rig, "sub/small.bin") && locked(&rig, "sub"));
}

/// The three other plain download calls, like `save_relay_game_files_download` above, still
/// lock and record nothing.
#[test]
fn the_legacy_and_expecting_downloads_lock_nothing() {
    for call in ["legacy", "expecting", "legacy_expecting"] {
        let rig = rig(&format!("ffi-writable-{call}"));
        let listing = format!(
            r#"{{"version":1,"files":[{{"path":"lib/big.bin","size":{},"sha256":"{}"}}]}}"#,
            rig.big.len(),
            sha(&rig.big)
        );
        rig.server
            .put(&format!("{LEGACY}/manifest.json"), listing.into_bytes());
        rig.server
            .put(&format!("{LEGACY}/lib/big.bin"), rig.big.clone());
        rig.server.put_game("acnh", &[("lib/big.bin", &rig.big)]);
        let (d, s) = rig.folders("acnh");
        let (app, root, none) = (c("acnh"), c(LEGACY), std::ptr::null());
        let (a, d, s, r) = (app.as_ptr(), d.as_ptr(), s.as_ptr(), root.as_ptr());
        let done = envelope(unsafe {
            match call {
                "legacy" => save_relay_game_files_download_legacy(a, d, s, r),
                "expecting" => save_relay_game_files_download_expecting(a, d, s, none, none),
                _ => save_relay_game_files_download_legacy_expecting(a, d, s, r, none, none),
            }
        });
        assert_eq!(done["data"]["state"], "complete", "{call}: {done}");
        for rel in ["lib/big.bin", "lib"] {
            let path = rig.root.join("game-acnh").join(rel);
            let permissions = std::fs::symlink_metadata(path).unwrap().permissions();
            assert!(!permissions.readonly(), "{call}: {rel}");
        }
        let record = std::fs::read_to_string(rig.root.join("state-acnh/installed.json")).unwrap();
        assert!(!record.contains("read_only"), "{call}: {record}");
    }
}

#[test]
fn a_cancelled_read_only_download_locks_nothing_and_has_to_be_asked_for_again() {
    for read_only_again in [true, false] {
        let rig = rig(&format!("ffi-read-only-cancel-{read_only_again}"));
        rig.gate.arm();
        let (dest, state) = rig.folders("ios-two");
        let worker = std::thread::spawn(move || {
            let app = c("ios-two");
            let none = std::ptr::null();
            envelope(unsafe {
                save_relay_game_files_download_read_only(
                    app.as_ptr(),
                    dest.as_ptr(),
                    state.as_ptr(),
                    none,
                    none,
                    none,
                )
            })
        });
        rig.gate.wait_reached();
        assert_eq!(
            envelope(save_relay_game_files_cancel())["data"]["running"],
            true
        );
        rig.gate.release();
        let first = worker.join().unwrap();
        assert_eq!(first["data"]["state"], "cancelled", "{first}");
        let second = if read_only_again {
            download_read_only(&rig, "ios-two", None, None, None)
        } else {
            rig.download("ios-two")
        };
        assert_eq!(second["data"]["state"], "complete", "{second}");
        assert_eq!(locked(&rig, "big.bin"), read_only_again);
        assert_eq!(locked(&rig, "sub"), read_only_again);
    }
}

#[test]
fn an_external_update_of_a_read_only_install_ends_read_only() {
    let rig = rig("ffi-read-only-external");
    let done = download_read_only(&rig, "ios-two", None, None, None);
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let (big, small) = (body(6, 500_000), body(7, 900));
    let update = external_manifest(&[("big.bin", &big), ("sub/small.bin", &small)]);
    for (path, bytes) in [("big.bin", &big), ("sub/small.bin", &small)] {
        let file = downloaded(&rig, "next.tmp", bytes);
        let answer = publish_external(&rig, &update, path, &file);
        assert_eq!(answer["ok"], true, "{answer}");
    }
    assert!(installed_ready(&rig));
    assert_eq!(std::fs::read(rig.root.join("game/big.bin")).unwrap(), big);
    assert!(locked(&rig, "big.bin") && locked(&rig, "sub/small.bin") && locked(&rig, "sub"));
}

#[test]
fn a_read_only_download_checks_its_arguments_like_the_calls_it_joins() {
    let rig = rig("ffi-read-only-arguments");
    let empty_root = download_read_only(&rig, "ios-two", Some(""), None, None);
    assert_eq!(code(&empty_root), "usage", "{empty_root}");
    let up = download_read_only(&rig, "ios-two", Some("../up"), None, None);
    assert_eq!(code(&up), "usage", "{up}");
    let ids = download_read_only(&rig, "ios-two", None, Some("{}"), None);
    assert_eq!(code(&ids), "usage", "{ids}");
    let other = download_read_only(&rig, "ios-two", None, Some(r#"["abc"]"#), None);
    assert_eq!(code(&other), "incompatible_game_files", "{other}");
    let abi = download_read_only(&rig, "ios-two", None, None, Some("made-up-abi"));
    assert_eq!(code(&abi), "incompatible_game_files", "{abi}");
    let absent = download_read_only(&rig, "ios-two", Some("old/ios"), None, None);
    assert_eq!(code(&absent), "not_yet_uploaded", "{absent}");
    assert!(!rig.root.join("game/big.bin").exists());
}

#[test]
fn a_read_only_download_reads_and_locks_a_legacy_folder() {
    let rig = rig("ffi-read-only-legacy");
    // The legacy manifest has no `app_id`.
    let listing = format!(
        r#"{{"version":1,"files":[{{"path":"lib/big.bin","size":{},"sha256":"{}"}}]}}"#,
        rig.big.len(),
        sha(&rig.big)
    );
    rig.server
        .put(&format!("{LEGACY}/manifest.json"), listing.into_bytes());
    rig.server
        .put(&format!("{LEGACY}/lib/big.bin"), rig.big.clone());
    let done = download_read_only(&rig, "acnh", Some(LEGACY), None, None);
    assert_eq!(done["data"]["state"], "complete", "{done}");
    let game = rig.root.join("game-acnh");
    assert_eq!(std::fs::read(game.join("lib/big.bin")).unwrap(), rig.big);
    for rel in ["lib/big.bin", "lib"] {
        let permissions = std::fs::symlink_metadata(game.join(rel))
            .unwrap()
            .permissions();
        assert!(permissions.readonly(), "{rel}");
    }
    for (path, _) in rig.server.log() {
        assert!(path.contains(LEGACY), "read {path}");
    }
}

#[test]
fn a_read_only_download_refuses_null_and_non_utf8_arguments() {
    let rig = rig("ffi-read-only-pointers");
    let (dest, state) = rig.folders("ios-two");
    let app = c("ios-two");
    let none = std::ptr::null();
    let valid = [
        app.as_ptr(),
        dest.as_ptr(),
        state.as_ptr(),
        none,
        none,
        none,
    ];
    let non_utf8 = CString::new(vec![0xff]).unwrap();
    let names = [
        "app_id",
        "dest_dir",
        "state_dir",
        "legacy_root",
        "expect_build_ids",
        "expect_abi",
    ];
    for (index, name) in names.into_iter().enumerate() {
        let mut bad = vec![(non_utf8.as_ptr(), "is not valid UTF-8")];
        // The last three may be null.
        if index < 3 {
            bad.push((none, "is null"));
        }
        for (pointer, problem) in bad {
            let mut args = valid;
            args[index] = pointer;
            let answer = envelope(unsafe {
                save_relay_game_files_download_read_only(
                    args[0], args[1], args[2], args[3], args[4], args[5],
                )
            });
            assert_eq!(answer["command"], "game-files-download", "{answer}");
            assert_eq!(answer["error"]["code"], "usage", "{answer}");
            assert_eq!(answer["error"]["message"], format!("{name} {problem}"));
        }
    }
    assert!(!rig.root.join("game").exists());
    assert!(!rig.root.join("state").exists());
}
