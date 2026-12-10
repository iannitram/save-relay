//! K7 (#438): per-game OS file lock (`<data>/locks/<game>.lock`) across CLI, panel, `wrap` and
//! the C interface.

use save_relay::api::{self, Action};
use save_relay::cli;
use save_relay::creds::{self, CredentialStore, MemoryStore, Secret};
use save_relay::error::Class;
use save_relay::layout::Layout;
use save_relay::local::{Config, LocalStore};
use save_relay::lock;
use save_relay::manifest::Manifest;
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::sync::{self, Game, Session};
use save_relay::wrap;
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const NOW: u64 = 1_793_476_260;
const DEVICE: &str = "lock-test-device";
const PASSWORD: &str = "hunter2-app-password";
static NEXT: AtomicUsize = AtomicUsize::new(0);
static WAIT_LOCK: Mutex<()> = Mutex::new(());

const CHILD_DATA: &str = "SAVE_RELAY_LOCK_CHILD_DATA";
const CHILD_GAME: &str = "SAVE_RELAY_LOCK_CHILD_GAME";
const CHILD_READY: &str = "SAVE_RELAY_LOCK_CHILD_READY";

struct WaitOverride {
    _guard: MutexGuard<'static, ()>,
}

impl WaitOverride {
    fn set(wait: Duration) -> Self {
        let guard = WAIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        lock::set_wait_for_tests(Some(wait));
        Self { _guard: guard }
    }
}

impl Drop for WaitOverride {
    fn drop(&mut self) {
        lock::set_wait_for_tests(None);
    }
}

struct Env {
    root: PathBuf,
    vars: PathVars,
    store: LocalStore,
    creds: MemoryStore,
}

impl Env {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-game-lock-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        for sub in ["home", "data", "config", "saves"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let vars = PathVars {
            home: root.join("home"),
            data: root.join("data"),
            config: root.join("config"),
            documents: None,
        };
        let store = LocalStore::new(AppDirs::from_vars(&vars));
        Self {
            root,
            vars,
            store,
            creds: MemoryStore::new(),
        }
    }

    fn setup_nextcloud(&self) {
        let server = "https://nc.example.test";
        let user = "player";
        self.store
            .save_config(&Config {
                format: 1,
                server: server.into(),
                user: user.into(),
                root: "save-relay".into(),
                device: DEVICE.into(),
            })
            .unwrap();
        let account = creds::account(server, user).unwrap();
        self.creds.set(&account, &Secret::new(PASSWORD)).unwrap();
    }

    fn manifest_json(&self, id: &str) -> String {
        format!(
            r#"{{"format":1,"id":"{id}","name":"Test {id}","saves":{{}},"saves_from":"launcher","include":["**/*.sav"]}}"#
        )
    }

    fn manifest_file(&self, id: &str) -> PathBuf {
        let path = self.root.join(format!("{id}.manifest.json"));
        fs::write(&path, self.manifest_json(id)).unwrap();
        path
    }

    fn saves_dir(&self, id: &str) -> PathBuf {
        let dir = self.root.join(format!("saves-{id}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn game(&self, id: &str) -> Game {
        Game {
            manifest: Manifest::from_json(&self.manifest_json(id)).unwrap(),
            saves_dir: self.saves_dir(id),
        }
    }

    fn cli(&self, remote: &dyn Remote, args: &[&str]) -> (i32, Value) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let mut stdin = Cursor::new(Vec::<u8>::new());
        let mut stdout = Vec::new();
        let code = cli::run_with(
            &args,
            &mut stdin,
            &mut stdout,
            remote,
            &self.creds,
            &self.store,
            &self.vars,
            NOW,
        );
        let text = String::from_utf8(stdout).unwrap();
        let value = serde_json::from_str(text.trim())
            .unwrap_or_else(|e| panic!("invalid JSON ({e}): {text:?}"));
        (code, value)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Remote wrapper that records active calls across threads to detect any interleaving.
struct RecordingRemote {
    inner: MemoryRemote,
    active: AtomicUsize,
    peak: AtomicUsize,
    events: Mutex<Vec<String>>,
    first_entered: Mutex<Option<mpsc::Sender<()>>>,
    hold_put: Duration,
}

impl RecordingRemote {
    fn new(first_entered: mpsc::Sender<()>, hold_put: Duration) -> Self {
        Self {
            inner: MemoryRemote::new(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
            first_entered: Mutex::new(Some(first_entered)),
            hold_put,
        }
    }

    fn enter(&self, op: &str, path: &str) -> CallGuard<'_> {
        let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now_active, Ordering::SeqCst);
        let tid = format!("{:?}", thread::current().id());
        self.events
            .lock()
            .unwrap()
            .push(format!("enter:{tid}:{op}:{path}"));
        CallGuard {
            remote: self,
            tid,
            op: op.to_string(),
            path: path.to_string(),
        }
    }
}

struct CallGuard<'a> {
    remote: &'a RecordingRemote,
    tid: String,
    op: String,
    path: String,
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        self.remote
            .events
            .lock()
            .unwrap()
            .push(format!("exit:{}:{}:{}", self.tid, self.op, self.path));
        self.remote.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Remote for RecordingRemote {
    fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let _g = self.enter("list", path);
        self.inner.list(path)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        let _g = self.enter("get", path);
        self.inner.get(path)
    }

    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        let _g = self.enter("put", path);
        if let Some(tx) = self.first_entered.lock().unwrap().take() {
            let _ = tx.send(());
            thread::sleep(self.hold_put);
        }
        self.inner.put(path, bytes, pre)
    }

    fn mkcol(&self, path: &str) -> Result<()> {
        let _g = self.enter("mkcol", path);
        self.inner.mkcol(path)
    }

    fn copy(&self, from: &str, to: &str) -> Result<()> {
        let _g = self.enter("copy", from);
        self.inner.copy(from, to)
    }

    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        let _g = self.enter("move_to", from);
        self.inner.move_to(from, to)
    }

    fn delete(&self, path: &str) -> Result<()> {
        let _g = self.enter("delete", path);
        self.inner.delete(path)
    }
}

#[test]
fn two_threads_pushing_one_game_serialize_without_interleaving() {
    let _wait = WaitOverride::set(Duration::from_secs(5));
    let env = Arc::new(Env::new("serialize"));
    let game = env.game("alpha");
    fs::write(game.saves_dir.join("slot1.sav"), b"save-one").unwrap();

    let (tx, rx) = mpsc::channel();
    let remote = Arc::new(RecordingRemote::new(tx, Duration::from_millis(180)));

    let env1 = env.clone();
    let remote1 = remote.clone();
    let game1 = game.clone();
    let h1 = thread::spawn(move || {
        let session = Session {
            remote: &*remote1,
            layout: Layout::new("save-relay").unwrap(),
            device: DEVICE.into(),
            now: NOW,
        };
        sync::push(&session, &game1, &env1.store, None).unwrap()
    });

    rx.recv_timeout(Duration::from_secs(5))
        .expect("first push enters remote");

    let env2 = env.clone();
    let remote2 = remote.clone();
    let game2 = game.clone();
    let h2 = thread::spawn(move || {
        let session = Session {
            remote: &*remote2,
            layout: Layout::new("save-relay").unwrap(),
            device: DEVICE.into(),
            now: NOW + 1,
        };
        sync::push(&session, &game2, &env2.store, None).unwrap()
    });

    let r1 = h1.join().unwrap();
    let r2 = h2.join().unwrap();
    assert_eq!(r1.sync.action, Action::Pushed);
    assert_eq!(r2.sync.action, Action::Noop);
    assert_eq!(
        remote.peak.load(Ordering::SeqCst),
        1,
        "two pushes for the same game must never run concurrently"
    );

    // Every event from the first thread finishes before any event from the second thread starts.
    let events = remote.events.lock().unwrap();
    let first_tid = events[0].split(':').nth(1).unwrap().to_string();
    let mut switched = false;
    for event in events.iter() {
        let tid = event.split(':').nth(1).unwrap();
        if tid != first_tid {
            switched = true;
        } else {
            assert!(!switched, "thread calls interleaved: {events:#?}");
        }
    }
    assert!(switched, "both threads executed remote operations");
}

#[test]
fn held_lock_past_wait_gives_busy_through_cli() {
    let _wait = WaitOverride::set(Duration::from_millis(80));
    let env = Env::new("cli-busy");
    env.setup_nextcloud();
    let remote = MemoryRemote::new();
    let manifest = env.manifest_file("demo");
    let saves = env.saves_dir("demo");
    fs::write(saves.join("slot1.sav"), b"local").unwrap();

    // Seed one revision first so `restore` also has a real entry to test.
    let (code, init_push) = env.cli(
        &remote,
        &[
            "push",
            "demo",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{init_push}");
    let hist = env.cli(&remote, &["history", "demo", "--json"]);
    assert_eq!(hist.0, 0, "{}", hist.1);
    let entry = hist.1["data"]["entries"][0]["entry"]
        .as_str()
        .unwrap()
        .to_string();

    let held = lock::acquire(&env.store.dirs().data, "demo").unwrap();

    for args in [
        vec![
            "push",
            "demo",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
        vec![
            "pull",
            "demo",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
        vec![
            "push",
            "demo",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--checkpoint",
            "--json",
        ],
        vec![
            "restore",
            "demo",
            &entry,
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
    ] {
        let (code, envelope) = env.cli(&remote, &args);
        assert_eq!(code, 1, "{args:?}: {envelope}");
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["error"]["code"], "busy", "{envelope}");
    }

    drop(held);
    let (code, ok_push) = env.cli(
        &remote,
        &[
            "push",
            "demo",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{ok_push}");
    assert_eq!(ok_push["ok"], true, "{ok_push}");
}

#[cfg(feature = "ffi")]
#[test]
fn held_lock_past_wait_gives_busy_through_c_interface() {
    use save_relay::ffi::*;
    use std::ffi::{c_char, c_int, c_void, CStr, CString};

    unsafe extern "C" fn noop_cred_get(
        _: *mut c_void,
        _: *const c_char,
        _: *mut u8,
        _: usize,
        _: *mut usize,
    ) -> c_int {
        1
    }
    unsafe extern "C" fn noop_cred_set(
        _: *mut c_void,
        _: *const c_char,
        _: *const c_char,
    ) -> c_int {
        0
    }
    unsafe extern "C" fn noop_cred_delete(_: *mut c_void, _: *const c_char) -> c_int {
        0
    }
    unsafe extern "C" fn noop_http(
        _: *mut c_void,
        _: *const save_relay::ffi::SaveRelayHttpRequest,
        _: *mut save_relay::ffi::SaveRelayHttpSink,
    ) -> c_int {
        7
    }

    let _wait = WaitOverride::set(Duration::from_millis(80));
    let env = Env::new("ffi-busy");
    let remote = Arc::new(MemoryRemote::new());

    let c = |s: &str| CString::new(s).unwrap();
    let home = c(env.vars.home.to_str().unwrap());
    let data = c(env.vars.data.to_str().unwrap());
    let config = c(env.vars.config.to_str().unwrap());
    let host = SaveRelayHost {
        user_data: std::ptr::null_mut(),
        home: home.as_ptr(),
        data: data.as_ptr(),
        config: config.as_ptr(),
        documents: std::ptr::null(),
        cred_get: Some(noop_cred_get),
        cred_set: Some(noop_cred_set),
        cred_delete: Some(noop_cred_delete),
        http: Some(noop_http),
    };
    let init: Value =
        serde_json::from_str(&unsafe { init_with_remote(&host, remote.clone()) }).unwrap();
    assert_eq!(init["ok"], true, "{init}");

    // `setup` writes config.json; with `init_with_remote`, `MemoryRemote` handles server ops.
    let take = |ptr: *mut c_char| -> Value {
        assert!(!ptr.is_null());
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { save_relay_free(ptr) };
        serde_json::from_str(&text).unwrap()
    };
    let setup = take(unsafe {
        save_relay_setup(
            c("https://nc.example.test").as_ptr(),
            c("player").as_ptr(),
            c(PASSWORD).as_ptr(),
            c("phone").as_ptr(),
            std::ptr::null(),
        )
    });
    assert_eq!(setup["ok"], true, "{setup}");

    let manifest = env.manifest_json("ffi-game");
    let saves = env.saves_dir("ffi-game");
    fs::write(saves.join("slot1.sav"), b"chapter 1").unwrap();

    let first_push = take(unsafe {
        save_relay_push(
            c(&manifest).as_ptr(),
            c(saves.to_str().unwrap()).as_ptr(),
            std::ptr::null(),
        )
    });
    assert_eq!(first_push["ok"], true, "{first_push}");
    let history = take(unsafe { save_relay_history(c("ffi-game").as_ptr()) });
    let entry = history["data"]["entries"][0]["entry"]
        .as_str()
        .unwrap()
        .to_string();

    let held = lock::acquire(&env.store.dirs().data, "ffi-game").unwrap();

    for envelope in [
        take(unsafe {
            save_relay_push(
                c(&manifest).as_ptr(),
                c(saves.to_str().unwrap()).as_ptr(),
                std::ptr::null(),
            )
        }),
        take(unsafe {
            save_relay_pull(
                c(&manifest).as_ptr(),
                c(saves.to_str().unwrap()).as_ptr(),
                std::ptr::null(),
            )
        }),
        take(unsafe {
            save_relay_checkpoint(
                c(&manifest).as_ptr(),
                c(saves.to_str().unwrap()).as_ptr(),
                std::ptr::null(),
            )
        }),
        take(unsafe {
            save_relay_restore(
                c(&manifest).as_ptr(),
                c(saves.to_str().unwrap()).as_ptr(),
                c(&entry).as_ptr(),
            )
        }),
    ] {
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["error"]["code"], "busy", "{envelope}");
    }

    drop(held);
    let after = take(unsafe {
        save_relay_push(
            c(&manifest).as_ptr(),
            c(saves.to_str().unwrap()).as_ptr(),
            std::ptr::null(),
        )
    });
    assert_eq!(after["ok"], true, "{after}");
}

/// Remote that forces two threads pushing different games to overlap at a barrier inside `put`.
struct BarrierRemote {
    inner: MemoryRemote,
    barrier: Barrier,
    in_put: AtomicUsize,
    peak_in_put: AtomicUsize,
}

impl BarrierRemote {
    fn new() -> Self {
        Self {
            inner: MemoryRemote::new(),
            barrier: Barrier::new(2),
            in_put: AtomicUsize::new(0),
            peak_in_put: AtomicUsize::new(0),
        }
    }
}

impl Remote for BarrierRemote {
    fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(path)
    }
    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        if path.ends_with("/state.json") {
            let active = self.in_put.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_put.fetch_max(active, Ordering::SeqCst);
            self.barrier.wait();
            let result = self.inner.put(path, bytes, pre);
            self.in_put.fetch_sub(1, Ordering::SeqCst);
            return result;
        }
        self.inner.put(path, bytes, pre)
    }
    fn mkcol(&self, path: &str) -> Result<()> {
        self.inner.mkcol(path)
    }
    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }
    fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path)
    }
}

#[test]
fn two_different_games_sync_at_the_same_time() {
    let env = Arc::new(Env::new("two-games"));
    let g1 = env.game("game-one");
    let g2 = env.game("game-two");
    fs::write(g1.saves_dir.join("a.sav"), b"one").unwrap();
    fs::write(g2.saves_dir.join("b.sav"), b"two").unwrap();
    let remote = Arc::new(BarrierRemote::new());

    let h1 = {
        let env = env.clone();
        let remote = remote.clone();
        thread::spawn(move || {
            let s = Session {
                remote: &*remote,
                layout: Layout::new("save-relay").unwrap(),
                device: DEVICE.into(),
                now: NOW,
            };
            sync::push(&s, &g1, &env.store, None).unwrap()
        })
    };
    let h2 = {
        let env = env.clone();
        let remote = remote.clone();
        thread::spawn(move || {
            let s = Session {
                remote: &*remote,
                layout: Layout::new("save-relay").unwrap(),
                device: DEVICE.into(),
                now: NOW,
            };
            sync::push(&s, &g2, &env.store, None).unwrap()
        })
    };

    assert_eq!(h1.join().unwrap().sync.action, Action::Pushed);
    assert_eq!(h2.join().unwrap().sync.action, Action::Pushed);
    assert_eq!(
        remote.peak_in_put.load(Ordering::SeqCst),
        2,
        "different games must run concurrently without waiting on each other"
    );
}

#[test]
#[ignore = "run as a child process by killed_process_holding_lock_does_not_block_next_sync"]
fn child_hold_lock() {
    let Some(data_dir) = std::env::var_os(CHILD_DATA).map(PathBuf::from) else {
        return;
    };
    let game = std::env::var(CHILD_GAME).unwrap();
    let ready = std::env::var(CHILD_READY).unwrap();
    let _held = lock::acquire(&data_dir, &game).unwrap();
    fs::write(ready, "locked").unwrap();
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn killed_process_holding_lock_does_not_block_next_sync() {
    let env = Env::new("killed-child");
    env.setup_nextcloud();
    let game = "crash-game";
    let manifest = env.manifest_file(game);
    let saves = env.saves_dir(game);
    fs::write(saves.join("slot1.sav"), b"after-crash").unwrap();
    let ready = env.root.join("ready");

    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args(["--exact", "child_hold_lock", "--ignored"])
        .env(CHILD_DATA, &env.store.dirs().data)
        .env(CHILD_GAME, game)
        .env(CHILD_READY, &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "child never acquired lock");
        thread::sleep(Duration::from_millis(10));
    }

    let while_alive =
        lock::acquire_with_wait(&env.store.dirs().data, game, Duration::from_millis(40));
    assert!(
        matches!(while_alive, Err(Error::Busy(_))),
        "live child must hold the OS lock"
    );

    child.kill().unwrap();
    let _ = child.wait();

    // The lock file stays on disk, yet the next sync succeeds immediately because the OS dropped
    // the dead process's lock.
    assert!(lock::path(&env.store.dirs().data, game).is_file());
    let remote = MemoryRemote::new();
    let (code, pushed) = env.cli(
        &remote,
        &[
            "push",
            game,
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 0, "{pushed}");
    assert_eq!(pushed["ok"], true, "{pushed}");
    assert_eq!(pushed["data"]["action"], "pushed", "{pushed}");
}

#[test]
fn pull_checkpoint_and_restore_hold_the_lock() {
    let _wait = WaitOverride::set(Duration::from_millis(40));
    let env = Env::new("all-ops");
    let game = env.game("ops-game");
    fs::write(game.saves_dir.join("slot1.sav"), b"v1").unwrap();
    let remote = MemoryRemote::new();
    let session = Session {
        remote: &remote,
        layout: Layout::new("save-relay").unwrap(),
        device: DEVICE.into(),
        now: NOW,
    };
    sync::push(&session, &game, &env.store, None).unwrap();
    let entry = sync::history(&session, "ops-game").unwrap().entries[0]
        .entry
        .clone();

    let held = lock::acquire(&env.store.dirs().data, "ops-game").unwrap();
    for err in [
        sync::pull(&session, &game, &env.store, None, false).unwrap_err(),
        sync::push(&session, &game, &env.store, None).unwrap_err(),
        sync::checkpoint(&session, &game, &env.store, None).unwrap_err(),
        sync::restore(&session, &game, &env.store, &entry).unwrap_err(),
    ] {
        assert!(matches!(err, Error::Busy(_)), "{err:?}");
        assert_eq!(err.code(), "busy");
        assert_eq!(err.class(), Class::Retryable);
        assert_eq!(api::exit_code(&err), 1);
    }
    drop(held);
}

#[test]
fn panel_and_wrap_go_through_the_game_lock() {
    let _wait = WaitOverride::set(Duration::from_millis(40));
    let env = Env::new("panel-wrap");
    env.setup_nextcloud();
    let manifest = env.manifest_file("pw-game");
    let saves = env.saves_dir("pw-game");
    fs::write(saves.join("slot1.sav"), b"save").unwrap();
    let remote = MemoryRemote::new();

    // Panel path: `panel::api_args` builds CLI args and dispatches through `cli::run` -> `sync`.
    let argv = save_relay::panel::api_args("pull", br#"{"game":"pw-game"}"#).unwrap();
    assert_eq!(argv, vec!["pull", "pw-game", "--json"]);

    let held = lock::acquire(&env.store.dirs().data, "pw-game").unwrap();

    // Calling the CLI command for the panel while the game is locked returns `busy` (exit 1).
    let (code, envelope) = env.cli(
        &remote,
        &[
            "pull",
            "pw-game",
            "--manifest",
            manifest.to_str().unwrap(),
            "--saves-dir",
            saves.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(code, 1, "{envelope}");
    assert_eq!(envelope["error"]["code"], "busy", "{envelope}");

    // Wrap path: a `wrap::Engine` backed by `sync::pull`/`sync::push` hits the same lock.
    struct SyncWrap<'a> {
        remote: &'a dyn Remote,
        game: Game,
        store: &'a LocalStore,
    }
    impl wrap::Engine for SyncWrap<'_> {
        fn game(&self) -> &str {
            &self.game.manifest.id
        }
        fn pull(&self, resolve: Option<sync::Resolve>, anyway: bool) -> Result<api::SyncReport> {
            let s = Session {
                remote: self.remote,
                layout: Layout::new("save-relay").unwrap(),
                device: DEVICE.into(),
                now: NOW,
            };
            sync::pull(&s, &self.game, self.store, resolve, anyway)
        }
        fn push(&self, resolve: Option<sync::Resolve>) -> Result<api::SyncReport> {
            let s = Session {
                remote: self.remote,
                layout: Layout::new("save-relay").unwrap(),
                device: DEVICE.into(),
                now: NOW + 1,
            };
            sync::push(&s, &self.game, self.store, resolve)
        }
    }

    let engine = SyncWrap {
        remote: &remote,
        game: env.game("pw-game"),
        store: &env.store,
    };
    let err = wrap::Engine::pull(&engine, None, false).unwrap_err();
    assert!(matches!(err, Error::Busy(_)), "{err:?}");
    let err = wrap::Engine::push(&engine, None).unwrap_err();
    assert!(matches!(err, Error::Busy(_)), "{err:?}");
    drop(held);

    // Once released, `wrap::Engine` syncs cleanly.
    let pulled = wrap::Engine::pull(&engine, None, false).unwrap();
    assert_eq!(pulled.sync.action, Action::Pushed);
    let _ = io::sink();
}
