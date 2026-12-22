//! Before-Play session controller tests (#491) over save-relay's `MemoryRemote` and a scripted
//! `Prompt`.

use save_relay::api::{self, Held, Side, SyncData, SyncReport};
use save_relay::card::Card;
use save_relay::creds::{self, CredentialStore, MemoryStore, Secret};
use save_relay::http::{Request, Response, Transport};
use save_relay::layout::Layout;
use save_relay::local::{Config, LocalStore, SessionSettings, FORMAT};
use save_relay::lock;
use save_relay::manifest::Manifest;
use save_relay::oauth::{self, TokenSource};
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::service::{self, Service};
use save_relay::session::{
    decide, ready_without_prompt, run_bounded, sign_in_again_message, Action, Blocked,
    BlockedAnswer, Bounded, Conflict, Connector, Controller, HeldAnswer, PlayState, Prompt,
    SignInAnswer, SignInForm, Start, SyncNow, SyncNowSlot, SyncReady,
};
use save_relay::sync::{self, Game, Resolve};
use save_relay::transfer::Counts;
use save_relay::{Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const GAME_ID: &str = "demo-game";
const SERVER: &str = "https://cloud.example.test";
const USER: &str = "player";
const DEVICE: &str = "handheld";
const PASSWORD: &str = "app-pass-one-secret";
const SECOND_PASSWORD: &str = "app-pass-two-secret";
const WRONG_PASSWORD: &str = "app-pass-wrong-secret";
const NOW: u64 = 1_793_476_260;

static NEXT: AtomicUsize = AtomicUsize::new(0);
static WAIT_LOCK: Mutex<()> = Mutex::new(());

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

fn manifest() -> Manifest {
    Manifest::from_json(
        r#"{"format":1,"id":"demo-game","name":"Demo Game","saves":{},"saves_from":"launcher","include":["**/*.sav"],"exclude":[]}"#,
    )
    .unwrap()
}

fn account_key() -> String {
    creds::account(SERVER, USER).unwrap()
}

fn write_save(dir: &Path, content: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("slot1.sav"), content).unwrap();
}

fn read_save(dir: &Path) -> String {
    fs::read_to_string(dir.join("slot1.sav")).unwrap()
}

/// Remote wrapper around `MemoryRemote` that enforces a password/token check and injects
/// transient server failures, panics, or a barrier for simulating a running checkpoint.
struct TestRemote {
    inner: Arc<MemoryRemote>,
    auth_error: Option<Error>,
    broken: Arc<AtomicBool>,
    put_gate: Option<Arc<PutGate>>,
}

struct PutGate {
    entered: Mutex<Option<mpsc::Sender<()>>>,
    release: Mutex<Option<mpsc::Receiver<()>>>,
}

impl PutGate {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gate = Arc::new(PutGate {
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        (gate, entered_rx, release_tx)
    }

    fn pause_once(&self) {
        let entered = self.entered.lock().unwrap().take();
        let release = self.release.lock().unwrap().take();
        if let (Some(tx), Some(rx)) = (entered, release) {
            let _ = tx.send(());
            let _ = rx.recv();
        }
    }
}

impl TestRemote {
    fn check(&self) -> Result<()> {
        if let Some(error) = &self.auth_error {
            return Err(error.clone());
        }
        if self.broken.load(Ordering::SeqCst) {
            return Err(Error::Server("the server fell over".into()));
        }
        Ok(())
    }
}

impl Remote for TestRemote {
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
        if let Some(gate) = &self.put_gate {
            gate.pause_once();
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

struct TestConnector {
    remote: Arc<MemoryRemote>,
    accepted: Mutex<String>,
    broken: Arc<AtomicBool>,
    panic_once: AtomicBool,
    open_calls: AtomicUsize,
}

impl TestConnector {
    fn new(remote: Arc<MemoryRemote>) -> Self {
        TestConnector {
            remote,
            accepted: Mutex::new(PASSWORD.into()),
            broken: Arc::new(AtomicBool::new(false)),
            panic_once: AtomicBool::new(false),
            open_calls: AtomicUsize::new(0),
        }
    }
}

impl Connector for TestConnector {
    fn open(&self, config: &Config, creds: &dyn CredentialStore) -> Result<service::Opened> {
        self.open_calls.fetch_add(1, Ordering::SeqCst);
        if self.panic_once.swap(false, Ordering::SeqCst) {
            panic!("simulated controller panic");
        }
        let service = Service::from_server(&config.server)?;
        let account = match service {
            Service::Nextcloud => creds::account(&config.server, &config.user)?,
            _ => service::token_account(service, &config.user)?,
        };
        let stored = creds.get(&account)?.ok_or(Error::NotSetUp)?;
        let expected = self.accepted.lock().unwrap().clone();
        let auth_error = if stored.expose() == expected {
            None
        } else if service.uses_oauth() {
            Some(Error::ReauthNeeded(service.label().into()))
        } else {
            Some(Error::AuthFailed)
        };
        Ok(service::Opened {
            remote: Box::new(TestRemote {
                inner: self.remote.clone(),
                auth_error,
                broken: self.broken.clone(),
                put_gate: None,
            }),
            tokens: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    SignIn(SignInForm),
    Conflict(Box<Conflict>),
    Held(String, String),
    Blocked(Blocked),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    SignIn(SignInAnswer),
    Keep(Resolve),
    Held(HeldAnswer),
    Blocked(BlockedAnswer),
}

/// Scripted prompt that hands each screen to the test thread and blocks until the test replies.
struct ScriptPrompt {
    shown_tx: mpsc::Sender<Shown>,
    reply_rx: Mutex<mpsc::Receiver<Reply>>,
}

impl Prompt for ScriptPrompt {
    fn sign_in(&self, form: &SignInForm) -> SignInAnswer {
        self.shown_tx.send(Shown::SignIn(form.clone())).unwrap();
        match self.reply_rx.lock().unwrap().recv().unwrap() {
            Reply::SignIn(answer) => answer,
            other => panic!("expected SignIn reply, got {other:?}"),
        }
    }

    fn conflict(&self, conflict: &Conflict) -> Resolve {
        self.shown_tx
            .send(Shown::Conflict(Box::new(conflict.clone())))
            .unwrap();
        match self.reply_rx.lock().unwrap().recv().unwrap() {
            Reply::Keep(answer) => answer,
            other => panic!("expected Keep reply, got {other:?}"),
        }
    }

    fn held(&self, device: &str, since: &str) -> HeldAnswer {
        self.shown_tx
            .send(Shown::Held(device.into(), since.into()))
            .unwrap();
        match self.reply_rx.lock().unwrap().recv().unwrap() {
            Reply::Held(answer) => answer,
            other => panic!("expected Held reply, got {other:?}"),
        }
    }

    fn blocked(&self, why: &Blocked) -> BlockedAnswer {
        self.shown_tx.send(Shown::Blocked(why.clone())).unwrap();
        match self.reply_rx.lock().unwrap().recv().unwrap() {
            Reply::Blocked(answer) => answer,
            other => panic!("expected Blocked reply, got {other:?}"),
        }
    }
}

struct Fx {
    root: PathBuf,
    game: Game,
    store: LocalStore,
    creds: MemoryStore,
    remote: Arc<MemoryRemote>,
    connector: TestConnector,
    logs: Mutex<Vec<String>>,
}

impl Fx {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "save-relay-session-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let store = LocalStore::new(AppDirs {
            config: root.join("config"),
            data: root.join("data"),
        });
        let game = Game {
            manifest: manifest(),
            saves_dir: root.join("saves"),
        };
        let remote = Arc::new(MemoryRemote::new());
        let connector = TestConnector::new(remote.clone());
        Fx {
            root,
            game,
            store,
            creds: MemoryStore::new(),
            remote,
            connector,
            logs: Mutex::new(Vec::new()),
        }
    }

    fn set_up(&self) {
        self.set_up_with(SERVER, USER, PASSWORD);
    }

    fn set_up_with(&self, server: &str, user: &str, secret: &str) {
        self.store
            .save_config(&Config {
                format: FORMAT,
                server: server.into(),
                user: user.into(),
                root: "save-relay".into(),
                device: DEVICE.into(),
            })
            .unwrap();
        let service = Service::from_server(server).unwrap();
        let account = match service {
            Service::Nextcloud => creds::account(server, user).unwrap(),
            _ => service::token_account(service, user).unwrap(),
        };
        self.creds.set(&account, &Secret::new(secret)).unwrap();
    }

    fn session<'a>(&'a self, device: &str, now: u64) -> sync::Session<'a> {
        sync::Session {
            remote: self.remote.as_ref(),
            layout: Layout::new("save-relay").unwrap(),
            device: device.into(),
            now,
        }
    }

    fn push_self(&self, now: u64) -> Result<SyncReport> {
        sync::push(&self.session(DEVICE, now), &self.game, &self.store, None)
    }

    fn other(&self, device: &str) -> (Game, LocalStore) {
        let base = self.root.join(format!("other-{device}"));
        let game = Game {
            manifest: manifest(),
            saves_dir: base.join("saves"),
        };
        let store = LocalStore::new(AppDirs {
            config: base.join("config"),
            data: base.join("data"),
        });
        (game, store)
    }

    fn history(&self) -> Vec<(String, bool)> {
        sync::history(&self.session(DEVICE, NOW + 500), GAME_ID)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| (entry.device, entry.current))
            .collect()
    }

    fn log_text(&self) -> String {
        self.logs.lock().unwrap().join("\n")
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct Driver {
    shown_rx: mpsc::Receiver<Shown>,
    reply_tx: mpsc::Sender<Reply>,
    done_rx: mpsc::Receiver<Start>,
    finished: Option<Start>,
}

impl Driver {
    fn shown(&self) -> Shown {
        self.shown_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller should show a screen")
    }

    fn reply(&self, reply: Reply) {
        self.reply_tx.send(reply).unwrap();
    }

    fn returned(&mut self) -> bool {
        if self.finished.is_some() {
            return true;
        }
        match self.done_rx.try_recv() {
            Ok(start) => {
                self.finished = Some(start);
                true
            }
            Err(_) => false,
        }
    }

    fn finish(self) -> Start {
        if let Some(start) = self.finished {
            return start;
        }
        let start = self
            .done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller should finish and allow the game to start");
        assert!(
            self.shown_rx.try_recv().is_err(),
            "controller showed an unexpected extra screen"
        );
        start
    }
}

fn run_controller(fx: &Fx, drive: impl FnOnce(&mut Driver)) -> Start {
    let (shown_tx, shown_rx) = mpsc::channel();
    let (reply_tx, reply_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let prompt = ScriptPrompt {
        shown_tx,
        reply_rx: Mutex::new(reply_rx),
    };
    let mut result = None;
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let controller = Controller {
                game: &fx.game,
                store: &fx.store,
                creds: &fx.creds,
                connector: &fx.connector,
                prompt: &prompt,
                clock: || NOW,
                log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
            };
            let start = controller.before_play();
            let _ = done_tx.send(start);
            start
        });
        let mut driver = Driver {
            shown_rx,
            reply_tx,
            done_rx,
            finished: None,
        };
        drive(&mut driver);
        let start = driver.finish();
        assert_eq!(handle.join().unwrap(), start);
        result = Some(start);
    });
    result.unwrap()
}

fn turned_off(fx: &Fx) {
    assert!(fx.creds.get(&account_key()).unwrap().is_none());
    assert!(fx.store.load_config().unwrap().is_none());
    assert!(fx.store.ask_off());
    // Next start asks nothing and starts with sync off without pulling.
    let before_opens = fx.connector.open_calls.load(Ordering::SeqCst);
    let start = run_controller(fx, |_| {});
    assert_eq!(start, Start::SyncOff);
    assert_eq!(fx.connector.open_calls.load(Ordering::SeqCst), before_opens);
}

// ---- pure decision and helpers ---------------------------------------------------------------

fn report(action: api::Action) -> SyncReport {
    SyncReport {
        sync: SyncData {
            game: GAME_ID.into(),
            action,
            revision: Some(1),
            server: None,
            local: None,
            backup: None,
            counts: Counts::default(),
            message: "msg".into(),
        },
        held: None,
        server_card: None,
        local_card: None,
        safety_copy: None,
    }
}

#[test]
fn each_answer_gives_its_action() {
    for action in [
        api::Action::Noop,
        api::Action::Adopted,
        api::Action::Pulled,
        api::Action::Pushed,
    ] {
        assert_eq!(decide(&Ok(report(action))), Action::Play);
    }
    assert_eq!(
        decide(&Ok(report(api::Action::Offline))),
        Action::RefuseOffline
    );
    assert_eq!(
        decide(&Ok(report(api::Action::Deferred))),
        Action::RefuseOffline
    );

    let server_side = Side {
        device: "desktop".into(),
        time: "2026-12-09T07:15:00Z".into(),
        revision: Some(2),
    };
    let local_side = Side {
        device: DEVICE.into(),
        time: "2026-12-09T08:00:00Z".into(),
        revision: Some(1),
    };
    let server_card = Card {
        format: 1,
        device: "desktop".into(),
        time: "2026-12-09T07:15:00Z".into(),
        playtime_secs: Some(60),
        place: Some("Level 2".into()),
        picture: None,
    };
    let mut conflict = report(api::Action::Conflict);
    conflict.sync.server = Some(server_side.clone());
    conflict.sync.local = Some(local_side.clone());
    conflict.server_card = Some(server_card.clone());
    assert_eq!(
        decide(&Ok(conflict)),
        Action::PickConflict(Box::new(Conflict {
            server: Some(server_side),
            local: Some(local_side),
            server_card: Some(server_card),
            local_card: None,
        }))
    );

    let mut held = report(api::Action::Held);
    held.held = Some(Held {
        device: "desktop".into(),
        since: "2026-12-09T07:15:00Z".into(),
    });
    assert_eq!(
        decide(&Ok(held)),
        Action::AskHeld {
            device: "desktop".into(),
            since: "2026-12-09T07:15:00Z".into(),
        }
    );

    assert_eq!(decide(&Err(Error::NotSetUp)), Action::PlaySyncOff);
    assert_eq!(decide(&Err(Error::AuthFailed)), Action::SignInAgain);
    assert_eq!(
        decide(&Err(Error::ReauthNeeded("Dropbox".into()))),
        Action::SignInAgain
    );
    assert_eq!(
        decide(&Err(Error::Unreachable("timed out".into()))),
        Action::RefuseOffline
    );
    // Busy (#438) is always an error with Retry, never offline.
    assert_eq!(
        decide(&Err(Error::Busy(
            "another sync is already running for game 'demo-game'".into()
        ))),
        Action::ShowError("another sync is already running for game 'demo-game'".into())
    );
    assert_eq!(
        decide(&Err(Error::Server("the server fell over".into()))),
        Action::ShowError("server error: the server fell over".into())
    );
}

#[test]
fn helpers_cover_restored_readiness_and_sign_in_messages() {
    assert!(ready_without_prompt(true, true, false));
    assert!(ready_without_prompt(false, false, true));
    assert!(!ready_without_prompt(false, false, false));
    assert!(!ready_without_prompt(false, true, true));

    assert!(sign_in_again_message("dropbox").contains("Dropbox"));
    assert!(sign_in_again_message("gdrive").contains("Google Drive"));
    assert!(sign_in_again_message(SERVER).contains("app password"));
}

// ---- ported flows ----------------------------------------------------------------------------

#[test]
fn a_successful_pull_starts_without_a_screen() {
    let fx = Fx::new("pull-ok");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let start = run_controller(&fx, |_| {});
    assert_eq!(start, Start::Synced);
    assert!(fx.log_text().contains("the game may start"));
}

#[test]
fn not_set_up_asks_once_and_not_now_is_remembered() {
    let fx = Fx::new("not-now");
    write_save(&fx.game.saves_dir, "v1");
    let start = run_controller(&fx, |game| {
        let Shown::SignIn(form) = game.shown() else {
            panic!("expected the sign-in form");
        };
        assert!(form.allow_not_now);
        assert!(form.message.is_none());
        assert!(form.service.is_none());
        assert!(!game.returned());
        game.reply(Reply::SignIn(SignInAnswer::NotNow));
    });
    assert_eq!(start, Start::SyncOff);
    assert!(fx.store.ask_off());
    assert!(fx.store.load_config().unwrap().is_none());
    assert_eq!(
        fx.store.load_session_settings().unwrap(),
        SessionSettings {
            format: FORMAT,
            ask_off: true,
        }
    );

    // Next start plays with sync off, asks nothing, and makes no pull.
    let start = run_controller(&fx, |_| {});
    assert_eq!(start, Start::SyncOff);
    assert_eq!(fx.connector.open_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn sync_off_plays_without_a_pull_and_additive_settings_load_with_defaults() {
    let fx = Fx::new("sync-off-defaults");
    write_save(&fx.game.saves_dir, "v1");
    // Minimal JSON missing newer fields still loads with defaults.
    let settings_path = fx.store.dirs().config.join("settings.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    fs::write(&settings_path, "{}\n").unwrap();
    assert!(!fx.store.ask_off());

    // Cancelling first start leaves ask_off false (sync off this start, asks again next start).
    let start = run_controller(&fx, |game| {
        let Shown::SignIn(form) = game.shown() else {
            panic!("expected first-start sign-in form");
        };
        assert!(form.allow_not_now);
        game.reply(Reply::SignIn(SignInAnswer::Cancel));
    });
    assert_eq!(start, Start::SyncOff);
    assert!(!fx.store.ask_off());

    // Choosing Not now on the next start remembers it.
    let start = run_controller(&fx, |game| {
        let Shown::SignIn(_) = game.shown() else {
            panic!("expected first-start sign-in form again");
        };
        game.reply(Reply::SignIn(SignInAnswer::NotNow));
    });
    assert_eq!(start, Start::SyncOff);
    assert!(fx.store.ask_off());
    assert_eq!(fx.connector.open_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn not_now_leaves_corrupt_settings_file_untouched() {
    let fx = Fx::new("bad-settings");
    write_save(&fx.game.saves_dir, "v1");
    let settings_path = fx.store.dirs().config.join("settings.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    fs::write(&settings_path, "not valid json\n").unwrap();

    let start = run_controller(&fx, |game| {
        let Shown::SignIn(_) = game.shown() else {
            panic!("expected first-start sign-in form");
        };
        game.reply(Reply::SignIn(SignInAnswer::NotNow));
    });
    assert_eq!(start, Start::SyncOff);
    assert_eq!(
        fs::read_to_string(&settings_path).unwrap(),
        "not valid json\n"
    );
}

#[test]
fn a_conflict_shows_both_sides_and_nothing_plays_until_one_is_picked() {
    for keep in [Resolve::KeepLocal, Resolve::KeepServer] {
        let fx = Fx::new("conflict");
        fx.set_up();
        write_save(&fx.game.saves_dir, "handheld-1");
        assert_eq!(run_controller(&fx, |_| {}), Start::Synced);
        fx.push_self(NOW + 10).unwrap();

        let (desktop_game, desktop_store) = fx.other("desktop");
        let pulled = sync::pull(
            &fx.session("desktop", NOW + 20),
            &desktop_game,
            &desktop_store,
            None,
            false,
        )
        .unwrap();
        assert_eq!(pulled.sync.action, api::Action::Pulled);
        write_save(&desktop_game.saves_dir, "desktop-2");
        sync::push(
            &fx.session("desktop", NOW + 30),
            &desktop_game,
            &desktop_store,
            None,
        )
        .unwrap();

        // This device changed its saves locally too.
        write_save(&fx.game.saves_dir, "handheld-2");

        let start = run_controller(&fx, |game| {
            let Shown::Conflict(conflict) = game.shown() else {
                panic!("expected the conflict screen");
            };
            assert_eq!(
                conflict.server.as_ref().map(|s| s.device.as_str()),
                Some("desktop")
            );
            assert_eq!(
                conflict.local.as_ref().map(|s| s.device.as_str()),
                Some(DEVICE)
            );
            assert!(!game.returned(), "nothing plays until one is picked");
            game.reply(Reply::Keep(keep));
        });
        assert_eq!(start, Start::Synced);

        let expected = match keep {
            Resolve::KeepServer => "desktop-2",
            Resolve::KeepLocal => "handheld-2",
        };
        assert_eq!(read_save(&fx.game.saves_dir), expected);

        // The side not kept is preserved in history.
        let history = fx.history();
        match keep {
            Resolve::KeepLocal => {
                assert!(history.contains(&(DEVICE.to_string(), true)), "{history:?}");
                assert!(
                    history.contains(&("desktop".to_string(), false)),
                    "{history:?}"
                );
            }
            Resolve::KeepServer => {
                assert!(
                    history.contains(&("desktop".to_string(), true)),
                    "{history:?}"
                );
                let handheld_backups = history.iter().filter(|(d, c)| d == DEVICE && !c).count();
                assert!(handheld_backups >= 2, "{history:?}");
            }
        }
    }
}

#[test]
fn a_held_game_plays_only_after_play_anyway() {
    let fx = Fx::new("held");
    fx.set_up();
    write_save(&fx.game.saves_dir, "handheld-1");
    assert_eq!(run_controller(&fx, |_| {}), Start::Synced);
    fx.push_self(NOW + 10).unwrap();

    // Another device starts the game: its pull marks the game open there.
    let (desktop_game, desktop_store) = fx.other("desktop");
    let pulled = sync::pull(
        &fx.session("desktop", NOW + 20),
        &desktop_game,
        &desktop_store,
        None,
        false,
    )
    .unwrap();
    assert_eq!(pulled.sync.action, api::Action::Pulled);

    let start = run_controller(&fx, |game| {
        let Shown::Held(device, _since) = game.shown() else {
            panic!("expected the held screen");
        };
        assert_eq!(device, "desktop");
        assert!(!game.returned());
        game.reply(Reply::Held(HeldAnswer::CheckAgain));

        let Shown::Held(device, _) = game.shown() else {
            panic!("expected the held screen again");
        };
        assert_eq!(device, "desktop");
        assert!(!game.returned());
        game.reply(Reply::Held(HeldAnswer::PlayAnyway));
    });
    assert_eq!(start, Start::Synced);
}

#[test]
fn an_offline_start_refuses_until_retry_sends_the_waiting_push_and_pulls() {
    let fx = Fx::new("offline");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    assert_eq!(run_controller(&fx, |_| {}), Start::Synced);

    // The game ran and quit with the server unreachable: push is deferred and push_waiting is set.
    write_save(&fx.game.saves_dir, "played-offline");
    fx.remote.set_reachable(false);
    let deferred = fx.push_self(NOW + 10).unwrap();
    assert_eq!(deferred.sync.action, api::Action::Deferred);
    assert!(fx.store.push_waiting(GAME_ID));

    let start = run_controller(&fx, |game| {
        // Still unreachable: refuses to start and shows Offline.
        let Shown::Blocked(Blocked::Offline) = game.shown() else {
            panic!("expected the offline screen");
        };
        assert!(!game.returned());
        game.reply(Reply::Blocked(BlockedAnswer::Retry));

        // Still down: offline screen comes back, still not started.
        let Shown::Blocked(Blocked::Offline) = game.shown() else {
            panic!("expected the offline screen again");
        };
        assert!(!game.returned());

        // Server is back: Retry reads push_waiting, pulls (uploading local changes), and starts.
        fx.remote.set_reachable(true);
        game.reply(Reply::Blocked(BlockedAnswer::Retry));
    });
    assert_eq!(start, Start::Synced);
    assert!(!fx.store.push_waiting(GAME_ID));
    assert!(fx.log_text().contains("a previous push is waiting"));

    // Another device pulling from the server receives the offline saves.
    fx.push_self(NOW + 20).unwrap();
    let (desktop_game, desktop_store) = fx.other("desktop");
    sync::pull(
        &fx.session("desktop", NOW + 30),
        &desktop_game,
        &desktop_store,
        None,
        false,
    )
    .unwrap();
    assert_eq!(read_save(&desktop_game.saves_dir), "played-offline");
}

#[test]
fn any_other_pull_error_shows_its_message_with_retry_and_does_not_start() {
    let fx = Fx::new("error");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    fx.connector.broken.store(true, Ordering::SeqCst);

    let start = run_controller(&fx, |game| {
        let Shown::Blocked(Blocked::Error(message)) = game.shown() else {
            panic!("expected the error screen");
        };
        assert!(message.contains("fell over"), "{message}");
        assert!(!message.contains(PASSWORD));
        assert!(!game.returned());
        fx.connector.broken.store(false, Ordering::SeqCst);
        game.reply(Reply::Blocked(BlockedAnswer::Retry));
    });
    assert_eq!(start, Start::Synced);
}

#[test]
fn a_refused_sign_in_asks_again_and_starts_only_after_new_sign_in_pulls() {
    let fx = Fx::new("sign-in");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    // The stored credential is revoked and replaced on the server.
    *fx.connector.accepted.lock().unwrap() = SECOND_PASSWORD.into();

    let start = run_controller(&fx, |game| {
        let Shown::SignIn(form) = game.shown() else {
            panic!("expected the sign-in form");
        };
        assert_eq!(form.service, Some(Service::Nextcloud));
        assert_eq!((form.server.as_str(), form.user.as_str()), (SERVER, USER));
        assert!(!form.allow_not_now, "no Not now when save sync is set up");
        assert!(form.message.is_some());
        assert!(!game.returned());

        // App stores a still-wrong credential: the pull fails auth again and asks again.
        fx.set_up_with(SERVER, USER, WRONG_PASSWORD);
        game.reply(Reply::SignIn(SignInAnswer::SignedIn));

        let Shown::SignIn(form) = game.shown() else {
            panic!("expected the sign-in form again");
        };
        assert!(!form.allow_not_now);
        assert!(!form.message.unwrap_or_default().contains(WRONG_PASSWORD));
        assert!(!game.returned());

        // App completes sign-in with the valid credential: pull succeeds.
        fx.set_up_with(SERVER, USER, SECOND_PASSWORD);
        game.reply(Reply::SignIn(SignInAnswer::SignedIn));
    });
    assert_eq!(start, Start::Synced);
    assert_eq!(
        fx.creds.get(&account_key()).unwrap().unwrap().expose(),
        SECOND_PASSWORD
    );
    for secret in [PASSWORD, SECOND_PASSWORD, WRONG_PASSWORD] {
        assert!(
            !fx.log_text().contains(secret),
            "secret leaked into session log"
        );
    }
}

#[test]
fn cancelling_sign_in_offers_retry_and_sign_in_again() {
    let fx = Fx::new("sign-in-cancel");
    fx.set_up_with("dropbox", "player@example.test", PASSWORD);
    write_save(&fx.game.saves_dir, "v1");
    *fx.connector.accepted.lock().unwrap() = SECOND_PASSWORD.into();

    let start = run_controller(&fx, |game| {
        let Shown::SignIn(form) = game.shown() else {
            panic!("expected the sign-in form");
        };
        assert_eq!(form.service, Some(Service::Dropbox));
        assert!(form.message.unwrap_or_default().contains("Dropbox"));
        game.reply(Reply::SignIn(SignInAnswer::Cancel));

        let Shown::Blocked(Blocked::SignInCancelled) = game.shown() else {
            panic!("expected the cancelled screen");
        };
        assert!(!game.returned());
        // Retry: pull still fails reauth, so sign-in comes back.
        game.reply(Reply::Blocked(BlockedAnswer::Retry));

        let Shown::SignIn(form) = game.shown() else {
            panic!("expected the sign-in form again");
        };
        assert!(!form.allow_not_now);
        game.reply(Reply::SignIn(SignInAnswer::Cancel));

        let Shown::Blocked(Blocked::SignInCancelled) = game.shown() else {
            panic!("expected the cancelled screen");
        };
        game.reply(Reply::Blocked(BlockedAnswer::SignInAgain));

        let Shown::SignIn(_) = game.shown() else {
            panic!("expected the sign-in form");
        };
        assert!(!game.returned());
        fx.set_up_with("dropbox", "player@example.test", SECOND_PASSWORD);
        game.reply(Reply::SignIn(SignInAnswer::SignedIn));
    });
    assert_eq!(start, Start::Synced);
}

#[test]
fn turn_off_on_an_error_screen_starts_with_sync_off_and_asks_nothing_again() {
    let fx = Fx::new("turn-off-error");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    fx.connector.broken.store(true, Ordering::SeqCst);

    let start = run_controller(&fx, |game| {
        let Shown::Blocked(Blocked::Error(_)) = game.shown() else {
            panic!("expected the error screen");
        };
        assert!(!game.returned());
        game.reply(Reply::Blocked(BlockedAnswer::TurnOff));
    });
    assert_eq!(start, Start::SyncOff);
    turned_off(&fx);
    assert_eq!(read_save(&fx.game.saves_dir), "v1");
}

#[test]
fn turn_off_after_a_cancelled_sign_in_starts_with_sync_off() {
    let fx = Fx::new("turn-off-cancel");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    *fx.connector.accepted.lock().unwrap() = SECOND_PASSWORD.into();

    let start = run_controller(&fx, |game| {
        let Shown::SignIn(_) = game.shown() else {
            panic!("expected the sign-in form");
        };
        game.reply(Reply::SignIn(SignInAnswer::Cancel));

        let Shown::Blocked(Blocked::SignInCancelled) = game.shown() else {
            panic!("expected the cancelled screen");
        };
        game.reply(Reply::Blocked(BlockedAnswer::TurnOff));
    });
    assert_eq!(start, Start::SyncOff);
    turned_off(&fx);
}

#[test]
fn a_conflict_after_play_anyway_goes_through_the_conflict_screen_and_resolves() {
    let fx = Fx::new("anyway-conflict");
    fx.set_up();
    write_save(&fx.game.saves_dir, "handheld-1");
    assert_eq!(run_controller(&fx, |_| {}), Start::Synced);
    fx.push_self(NOW + 10).unwrap();

    // Desktop plays, pushes a new revision, then starts again so it holds the game open.
    let (desktop_game, desktop_store) = fx.other("desktop");
    sync::pull(
        &fx.session("desktop", NOW + 20),
        &desktop_game,
        &desktop_store,
        None,
        false,
    )
    .unwrap();
    write_save(&desktop_game.saves_dir, "desktop-2");
    sync::push(
        &fx.session("desktop", NOW + 30),
        &desktop_game,
        &desktop_store,
        None,
    )
    .unwrap();
    sync::pull(
        &fx.session("desktop", NOW + 40),
        &desktop_game,
        &desktop_store,
        None,
        false,
    )
    .unwrap();

    // Meanwhile this device changed its local saves.
    write_save(&fx.game.saves_dir, "handheld-2");

    let start = run_controller(&fx, |game| {
        let Shown::Held(device, _) = game.shown() else {
            panic!("expected the held screen");
        };
        assert_eq!(device, "desktop");
        game.reply(Reply::Held(HeldAnswer::PlayAnyway));

        // Play anyway does not skip the conflict: it is asked and settled.
        let Shown::Conflict(_) = game.shown() else {
            panic!("expected the conflict screen");
        };
        assert!(!game.returned());
        game.reply(Reply::Keep(Resolve::KeepServer));
    });
    assert_eq!(start, Start::Synced);
    assert_eq!(read_save(&fx.game.saves_dir), "desktop-2");
}

#[test]
fn a_panic_shows_the_error_screen_and_never_starts_without_syncing() {
    let fx = Fx::new("panic");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    fx.connector.panic_once.store(true, Ordering::SeqCst);

    let start = run_controller(&fx, |game| {
        let Shown::Blocked(Blocked::Error(_)) = game.shown() else {
            panic!("expected the error screen");
        };
        assert!(!game.returned());
        game.reply(Reply::Blocked(BlockedAnswer::Retry));
    });
    assert_eq!(start, Start::Synced);
}

#[test]
fn turn_off_on_the_panic_screen_forgets_setup_and_starts_with_sync_off() {
    let fx = Fx::new("panic-turn-off");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    fx.connector.panic_once.store(true, Ordering::SeqCst);

    let start = run_controller(&fx, |game| {
        let Shown::Blocked(Blocked::Error(_)) = game.shown() else {
            panic!("expected the error screen");
        };
        assert!(!game.returned());
        game.reply(Reply::Blocked(BlockedAnswer::TurnOff));
    });
    assert_eq!(start, Start::SyncOff);
    turned_off(&fx);
}

#[test]
fn turning_sync_off_with_a_failed_setup_write_changes_nothing() {
    // The game-files record cannot be written (a folder stands where the file goes): turn-off
    // returns the error before deleting the sync credential or the config, and the copied
    // game-file credential is not left behind without its record.
    let fx = Fx::new("turn-off-write-fails");
    fx.set_up_with("dropbox", USER, "dropbox-refresh-token");
    let service = Service::Dropbox;
    let sync_account = service::token_account(service, USER).unwrap();
    let game_account = service::game_files_account(service, USER).unwrap();
    fs::create_dir_all(fx.root.join("data").join("game-files.json")).unwrap();

    let result = save_relay::session::turn_off_sync(&fx.store, &fx.creds);

    assert!(result.is_err(), "{result:?}");
    assert!(fx.store.load_config().unwrap().is_some());
    assert!(fx.creds.get(&sync_account).unwrap().is_some());
    assert!(fx.creds.get(&game_account).unwrap().is_none());
}

#[test]
fn the_sign_in_answer_never_prints_a_password() {
    // Sign-in itself runs through save-relay's setup / sign-in start and finish calls, so
    // SignInAnswer carries no password or token field at all.
    let answers = [
        SignInAnswer::SignedIn,
        SignInAnswer::NotNow,
        SignInAnswer::Cancel,
    ];
    let shown = format!("{answers:?}");
    assert!(!shown.contains(PASSWORD), "{shown}");
    assert!(!shown.contains("password"), "{shown}");
}

#[test]
fn a_pull_meeting_busy_behind_a_running_checkpoint_is_shown_as_error_never_offline() {
    let _wait = WaitOverride::set(Duration::from_millis(40));
    let fx = Fx::new("busy-checkpoint");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    assert_eq!(run_controller(&fx, |_| {}), Start::Synced);

    // Modify saves and start a real checkpoint on another thread, paused mid-upload while
    // holding the game's OS lock (#438).
    write_save(&fx.game.saves_dir, "v2-checkpoint");
    let (gate, entered_rx, release_tx) = PutGate::new();
    let checkpoint_remote = TestRemote {
        inner: fx.remote.clone(),
        auth_error: None,
        broken: Arc::new(AtomicBool::new(false)),
        put_gate: Some(gate),
    };
    let checkpoint_game = fx.game.clone();
    let checkpoint_store = fx.store.clone();
    let checkpoint_thread = thread::spawn(move || {
        let session = sync::Session {
            remote: &checkpoint_remote,
            layout: Layout::new("save-relay").unwrap(),
            device: DEVICE.into(),
            now: NOW + 10,
        };
        sync::checkpoint(&session, &checkpoint_game, &checkpoint_store, None).unwrap()
    });
    // Wait until the checkpoint is holding the per-game lock inside its upload.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("checkpoint should enter remote put while holding the game lock");

    let start = run_controller(&fx, |game| {
        match game.shown() {
            Shown::Blocked(Blocked::Error(message)) => {
                assert!(
                    message.contains("already running") && message.contains(GAME_ID),
                    "expected busy error message, got: {message}"
                );
            }
            Shown::Blocked(Blocked::Offline) => {
                panic!("busy behind a running checkpoint must never be shown as Offline");
            }
            other => panic!("expected Blocked::Error for busy lock, got {other:?}"),
        }
        assert!(!game.returned());

        // Let the checkpoint finish and release the per-game lock, then Retry succeeds.
        release_tx.send(()).unwrap();
        let report = checkpoint_thread.join().unwrap();
        assert_eq!(report.sync.action, api::Action::Pushed);
        game.reply(Reply::Blocked(BlockedAnswer::Retry));
    });
    assert_eq!(start, Start::Synced);
}

#[test]
fn before_play_with_mirror_fails_over_copies_mark_and_degrades_without_secondary_token() {
    struct DualConnector {
        primary: Arc<MemoryRemote>,
        secondary: Arc<MemoryRemote>,
    }

    // Intentionally implements ONLY `Connector::open` so existing `Connector` implementations stay
    // source-compatible while inheriting mirrored support.
    impl Connector for DualConnector {
        fn open(&self, config: &Config, creds: &dyn CredentialStore) -> Result<service::Opened> {
            let service = Service::from_server(&config.server)?;
            let account = service::token_account(service, &config.user)?;
            let _stored = creds.get(&account)?.ok_or(Error::NotSetUp)?;
            let inner = match service {
                Service::Dropbox => self.primary.clone(),
                Service::Gdrive => self.secondary.clone(),
                Service::Nextcloud => unreachable!(),
            };
            Ok(service::Opened {
                remote: Box::new(TestRemote {
                    inner,
                    auth_error: None,
                    broken: Arc::new(AtomicBool::new(false)),
                    put_gate: None,
                }),
                tokens: None,
            })
        }
    }

    let fx = Fx::new("mirror-controller");
    let primary = Arc::new(MemoryRemote::new());
    let secondary = Arc::new(MemoryRemote::new());
    let dual = DualConnector {
        primary: primary.clone(),
        secondary: secondary.clone(),
    };

    fx.set_up_with("dropbox", "player@example.org", "dbx-token");
    fx.store
        .save_mirror(&save_relay::local::MirrorConfig {
            format: FORMAT,
            server: "gdrive".into(),
            user: "player@example.org".into(),
        })
        .unwrap();
    fx.creds
        .set(
            &service::token_account(Service::Gdrive, "player@example.org").unwrap(),
            &Secret::new("drv-token"),
        )
        .unwrap();

    // Seed a save onto secondary only (e.g. pushed by another device while primary was down).
    let (desk_game, desk_store) = fx.other("desktop");
    write_save(&desk_game.saves_dir, "from-secondary");
    sync::push(
        &sync::Session {
            remote: secondary.as_ref(),
            layout: Layout::new("save-relay").unwrap(),
            device: "desktop".into(),
            now: NOW,
        },
        &desk_game,
        &desk_store,
        None,
    )
    .unwrap();

    // Primary is down at launch: Controller::before_play fails over to secondary with no Offline screen.
    primary.set_reachable(false);
    let prompt = ScriptPrompt {
        shown_tx: mpsc::channel().0,
        reply_rx: Mutex::new(mpsc::channel().1),
    };
    let start = Controller {
        game: &fx.game,
        store: &fx.store,
        creds: &fx.creds,
        connector: &dual,
        prompt: &prompt,
        clock: || NOW + 30,
        log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
    }
    .before_play();
    assert_eq!(start, Start::Synced);
    assert_eq!(read_save(&fx.game.saves_dir), "from-secondary");
    assert_eq!(fx.store.mirror_pending().unwrap(), vec![GAME_ID]);

    // Bring primary back up: next launch reconciles both clouds and writes playing.json to both.
    primary.set_reachable(true);
    let start = Controller {
        game: &fx.game,
        store: &fx.store,
        creds: &fx.creds,
        connector: &dual,
        prompt: &prompt,
        clock: || NOW + 60,
        log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
    }
    .before_play();
    assert_eq!(start, Start::Synced);
    let playing = Layout::new("save-relay").unwrap().playing_path(GAME_ID);
    assert!(primary.read(&playing).is_some() && secondary.read(&playing).is_some());
    assert!(fx.store.mirror_pending().unwrap().is_empty());

    // Delete secondary's stored token while mirror.json remains: Controller degrades to primary
    // without showing a SignIn prompt and marks mirror-pending.
    fx.creds
        .delete(&service::token_account(Service::Gdrive, "player@example.org").unwrap())
        .unwrap();
    let start = Controller {
        game: &fx.game,
        store: &fx.store,
        creds: &fx.creds,
        connector: &dual,
        prompt: &prompt,
        clock: || NOW + 90,
        log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
    }
    .before_play();
    assert_eq!(start, Start::Synced);
    assert_eq!(fx.store.mirror_pending().unwrap(), vec![GAME_ID]);
}

#[test]
#[allow(clippy::arc_with_non_send_sync)]
fn transport_connector_before_play_fails_over_to_second_cloud_over_fake_services() {
    use save_relay::clients::{Client, ClientSet};
    use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
    use save_relay::http::{Request, Response, Transport};
    use save_relay::session::TransportConnector;

    struct FakeRouter {
        dbx: FakeDropbox,
        drv: FakeDrive,
        dbx_down: AtomicBool,
    }
    impl Transport for FakeRouter {
        fn send(&self, request: &Request) -> Result<Response> {
            let dropbox = request.url.contains("dropbox");
            if dropbox && self.dbx_down.load(Ordering::SeqCst) {
                return Err(Error::Unreachable("dropbox is down".into()));
            }
            if dropbox {
                self.dbx.send(request)
            } else {
                self.drv.send(request)
            }
        }
    }

    let fx = Fx::new("transport-mirror");
    let router = Arc::new(FakeRouter {
        dbx: FakeDropbox::new(),
        drv: FakeDrive::new(),
        dbx_down: AtomicBool::new(false),
    });
    let client = Client {
        id: "test-id",
        secret: Some("test-secret"),
    };
    let clients = ClientSet {
        google_desktop: client,
        google_device: client,
        dropbox: Client {
            id: "test-key",
            secret: None,
        },
    };
    let transport: Arc<dyn Transport> = router.clone();

    fx.set_up_with("dropbox", "fake@example.org", REFRESH_TOKEN);
    fx.store
        .save_mirror(&save_relay::local::MirrorConfig {
            format: FORMAT,
            server: "gdrive".into(),
            user: "fake@example.org".into(),
        })
        .unwrap();
    fx.creds
        .set(
            &service::token_account(Service::Gdrive, "fake@example.org").unwrap(),
            &Secret::new(REFRESH_TOKEN),
        )
        .unwrap();

    // Push a save directly to Drive (the second cloud).
    let (desk_game, desk_store) = fx.other("desktop");
    write_save(&desk_game.saves_dir, "from-fake-drive");
    let drv_opened = service::open_mirror(
        &fx.store.load_config().unwrap().unwrap(),
        &fx.store.load_mirror().unwrap().unwrap(),
        &fx.creds,
        transport.clone(),
        || NOW,
        &clients,
    )
    .unwrap();
    sync::push(
        &sync::Session {
            remote: drv_opened.remote.as_ref(),
            layout: Layout::new("save-relay").unwrap(),
            device: "desktop".into(),
            now: NOW,
        },
        &desk_game,
        &desk_store,
        None,
    )
    .unwrap();

    // Take Dropbox down and run Controller::before_play with TransportConnector.
    router.dbx_down.store(true, Ordering::SeqCst);
    let connector = TransportConnector::new(transport, clients, || NOW + 60);
    let prompt = ScriptPrompt {
        shown_tx: mpsc::channel().0,
        reply_rx: Mutex::new(mpsc::channel().1),
    };
    let start = Controller {
        game: &fx.game,
        store: &fx.store,
        creds: &fx.creds,
        connector: &connector,
        prompt: &prompt,
        clock: || NOW + 60,
        log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
    }
    .before_play();
    assert_eq!(start, Start::Synced);
    assert_eq!(read_save(&fx.game.saves_dir), "from-fake-drive");
}

// ---- bounded final push (#665) ---------------------------------------------------------------

static LOCK: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Waits until a new push can claim the slot again (the previous worker has ended).
fn wait_until_free() {
    let start = Instant::now();
    loop {
        match run_bounded(Duration::from_secs(5), || Ok(()), || Ok("free".to_string())) {
            Ok(Bounded::Done(line)) => {
                assert_eq!(line, "free");
                return;
            }
            Ok(Bounded::Taken) => {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "claim never released"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[test]
fn a_push_inside_the_bound_is_done_with_its_line() {
    let _serial = serial();
    let got = run_bounded(
        Duration::from_secs(5),
        || Ok(()),
        || Ok("{\"ok\":true}".to_string()),
    )
    .unwrap();
    assert_eq!(got, Bounded::Done("{\"ok\":true}".to_string()));
    wait_until_free();
}

#[test]
fn a_push_over_the_bound_is_late_and_keeps_the_claim_until_it_ends() {
    let _serial = serial();
    let (release, hold) = mpsc::channel::<()>();
    let (ended, ended_rx) = mpsc::channel::<()>();
    let started = Instant::now();
    let got = run_bounded(
        Duration::from_millis(100),
        || Ok(()),
        move || {
            let _ = hold.recv_timeout(Duration::from_secs(20));
            let _ = ended.send(());
            Ok("late line".to_string())
        },
    )
    .unwrap();
    assert_eq!(got, Bounded::Late);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "must not wait for the push"
    );

    // While the late push still runs, a second one is taken and neither closure runs.
    let ran = Arc::new(AtomicBool::new(false));
    let (prepared, worked) = (ran.clone(), ran.clone());
    let second = run_bounded(
        Duration::from_secs(1),
        move || {
            prepared.store(true, Ordering::SeqCst);
            Ok(())
        },
        move || {
            worked.store(true, Ordering::SeqCst);
            Ok(String::new())
        },
    )
    .unwrap();
    assert_eq!(second, Bounded::Taken);
    assert!(!ran.load(Ordering::SeqCst));

    release.send(()).unwrap();
    ended_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    wait_until_free();
}

#[test]
fn a_second_push_while_one_runs_is_taken_not_queued() {
    let _serial = serial();
    let (release, hold) = mpsc::channel::<()>();
    let (began, began_rx) = mpsc::channel::<()>();
    let first = std::thread::spawn(move || {
        run_bounded(
            Duration::from_secs(20),
            || Ok(()),
            move || {
                let _ = began.send(());
                let _ = hold.recv_timeout(Duration::from_secs(20));
                Ok("first".to_string())
            },
        )
    });
    began_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let started = Instant::now();
    let second = run_bounded(
        Duration::from_secs(5),
        || Ok(()),
        || Ok("second".to_string()),
    )
    .unwrap();
    assert_eq!(second, Bounded::Taken);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "taken must answer at once"
    );
    release.send(()).unwrap();
    assert_eq!(
        first.join().unwrap().unwrap(),
        Bounded::Done("first".to_string())
    );
    wait_until_free();
}

#[test]
fn a_failed_prepare_returns_its_error_releases_the_claim_and_skips_work() {
    let _serial = serial();
    let worked = Arc::new(AtomicBool::new(false));
    let flag = worked.clone();
    let got = run_bounded(
        Duration::from_secs(5),
        || Err(Error::Io("cannot stage".into())),
        move || {
            flag.store(true, Ordering::SeqCst);
            Ok(String::new())
        },
    );
    match got {
        Err(Error::Io(text)) => assert_eq!(text, "cannot stage"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(!worked.load(Ordering::SeqCst));
    wait_until_free();
}

#[test]
fn a_panicking_push_is_an_internal_error_and_releases_the_claim() {
    let _serial = serial();
    let got = run_bounded(
        Duration::from_secs(5),
        || Ok(()),
        || -> save_relay::error::Result<String> { panic!("boom") },
    );
    match got {
        Err(Error::Io(text)) => assert_eq!(text, "internal error"),
        other => panic!("unexpected {other:?}"),
    }
    wait_until_free();
}

#[test]
fn a_push_that_fails_inside_the_bound_returns_its_error_and_releases_the_claim() {
    let _serial = serial();
    let got = run_bounded(
        Duration::from_secs(5),
        || Ok(()),
        || Err(Error::Io("remote down".into())),
    );
    match got {
        Err(Error::Io(text)) => assert_eq!(text, "remote down"),
        other => panic!("unexpected {other:?}"),
    }
    wait_until_free();
}

// ---- in-game side: Sync now, resume, restored check (#505b) -----------------------------------

/// A prompt for calls that must never draw a screen.
struct NoPrompt;

impl Prompt for NoPrompt {
    fn sign_in(&self, _: &SignInForm) -> SignInAnswer {
        panic!("no screen expected")
    }
    fn conflict(&self, _: &Conflict) -> Resolve {
        panic!("no screen expected")
    }
    fn held(&self, _: &str, _: &str) -> HeldAnswer {
        panic!("no screen expected")
    }
    fn blocked(&self, _: &Blocked) -> BlockedAnswer {
        panic!("no screen expected")
    }
}

fn in_game<'a>(fx: &'a Fx, prompt: &'a NoPrompt) -> Controller<'a> {
    Controller {
        game: &fx.game,
        store: &fx.store,
        creds: &fx.creds,
        connector: &fx.connector,
        prompt,
        clock: || NOW + 20,
        log: Box::new(|line| fx.logs.lock().unwrap().push(line.to_string())),
    }
}

/// Runs the before-Play pull and returns the state of a process that started synced.
fn booted(fx: &Fx) -> PlayState {
    assert_eq!(run_controller(fx, |_| {}), Start::Synced);
    let state = PlayState::new();
    state.record(Start::Synced);
    state
}

#[test]
fn sync_now_codes_are_the_c_interface_codes() {
    assert_eq!(SyncNow::Synced.code(), 1);
    assert_eq!(SyncNow::NothingNew.code(), 2);
    assert_eq!(SyncNow::Newer.code(), 3);
    assert_eq!(SyncNow::TakenOver.code(), 4);
    assert_eq!(SyncNow::Off.code(), 5);
    assert_eq!(SyncNow::SignedOut.code(), 6);
    assert_eq!(SyncNow::Offline.code(), 7);
    assert_eq!(SyncNow::Error.code(), 8);
    assert_eq!(SyncReady::Ready.code(), 0);
    assert_eq!(SyncReady::Off.code(), 1);
    assert_eq!(SyncReady::StartedOff.code(), 2);
    assert_eq!(SyncReady::Busy.code(), 3);
    assert_eq!(SyncReady::SignedOut.code(), 4);
    assert_eq!(SyncReady::NotBooted.code(), 5);
}

#[test]
fn sync_now_pushes_a_changed_save_and_then_finds_nothing_new() {
    let fx = Fx::new("syncnow-push");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);
    let before = fx.history().len();

    write_save(&fx.game.saves_dir, "v2");
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);
    assert_eq!(controller.sync_now(&state), SyncNow::Synced);
    assert_eq!(fx.history().len(), before + 1);
    assert!(!fx.store.push_waiting(GAME_ID));

    assert_eq!(controller.sync_now(&state), SyncNow::NothingNew);
    assert_eq!(fx.history().len(), before + 1);
}

#[test]
fn sync_now_before_boot_or_after_a_sync_off_start_sends_nothing() {
    let fx = Fx::new("syncnow-off");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);

    let fresh = PlayState::new();
    assert_eq!(controller.sync_now(&fresh), SyncNow::Off);

    let started_off = PlayState::new();
    started_off.record(Start::SyncOff);
    assert_eq!(controller.sync_now(&started_off), SyncNow::Off);
    // Nothing went up: a pull on a second device finds an empty server.
    assert!(fx.history().is_empty());
}

#[test]
fn sync_now_with_no_save_files_yet_pulls_nothing_under_the_running_game() {
    let fx = Fx::new("syncnow-no-saves");
    fx.set_up();
    // The game starts fresh: no saves here, none on the server.
    let state = booted(&fx);

    // Meanwhile another device puts a save on the server.
    let (other_game, other_store) = fx.other("tablet");
    write_save(&other_game.saves_dir, "from-the-tablet");
    sync::push(
        &fx.session("tablet", NOW + 5),
        &other_game,
        &other_store,
        None,
    )
    .unwrap();

    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);
    assert_eq!(controller.sync_now(&state), SyncNow::NothingNew);
    assert!(
        !fx.game.saves_dir.join("slot1.sav").exists(),
        "Sync now must never pull the server's save under the running game"
    );
}

#[test]
fn sync_now_names_why_it_could_not_go_and_leaves_the_push_waiting() {
    let fx = Fx::new("syncnow-failures");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);
    write_save(&fx.game.saves_dir, "v2");
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);

    // The sign-in is refused.
    *fx.connector.accepted.lock().unwrap() = SECOND_PASSWORD.into();
    assert_eq!(controller.sync_now(&state), SyncNow::SignedOut);
    assert!(fx.store.push_waiting(GAME_ID));
    *fx.connector.accepted.lock().unwrap() = PASSWORD.into();

    // The server falls over.
    fx.connector.broken.store(true, Ordering::SeqCst);
    assert_eq!(controller.sync_now(&state), SyncNow::Error);
    assert!(fx.store.push_waiting(GAME_ID));
    fx.connector.broken.store(false, Ordering::SeqCst);

    // It comes back: the waiting push goes and the flag drops.
    assert_eq!(controller.sync_now(&state), SyncNow::Synced);
    assert!(!fx.store.push_waiting(GAME_ID));
}

#[test]
fn sync_now_leaves_a_newer_server_save_alone() {
    let fx = Fx::new("syncnow-newer");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);

    // Another device pushes on top while this one plays, and this one changes too.
    let (other_game, other_store) = fx.other("tablet");
    write_save(&other_game.saves_dir, "v1");
    sync::pull(
        &fx.session("tablet", NOW + 5),
        &other_game,
        &other_store,
        None,
        true,
    )
    .unwrap();
    write_save(&other_game.saves_dir, "tablet-change");
    sync::push(
        &fx.session("tablet", NOW + 6),
        &other_game,
        &other_store,
        None,
    )
    .unwrap();
    write_save(&fx.game.saves_dir, "phone-change");

    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);
    assert_eq!(controller.sync_now(&state), SyncNow::Newer);
    assert_eq!(read_save(&fx.game.saves_dir), "phone-change");
}

#[test]
fn sync_now_ready_answers_each_reason_without_the_network() {
    let fx = Fx::new("syncnow-ready");
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);

    let state = PlayState::new();
    assert_eq!(
        controller.sync_now_ready(&state, false),
        SyncReady::NotBooted
    );

    state.record(Start::SyncOff);
    assert_eq!(
        controller.sync_now_ready(&state, false),
        SyncReady::StartedOff
    );

    let state = PlayState::new();
    state.record(Start::Synced);
    assert_eq!(controller.sync_now_ready(&state, true), SyncReady::Busy);
    // Synced start but no config: save sync was turned off meanwhile.
    assert_eq!(controller.sync_now_ready(&state, false), SyncReady::Off);

    fx.set_up();
    assert_eq!(controller.sync_now_ready(&state, false), SyncReady::Ready);
    assert_eq!(controller.sync_now_ready(&state, true), SyncReady::Busy);
    assert_eq!(fx.connector.open_calls.load(Ordering::SeqCst), 0);

    fx.creds.delete(&account_key()).unwrap();
    assert_eq!(
        controller.sync_now_ready(&state, false),
        SyncReady::SignedOut
    );
}

static SLOT: SyncNowSlot = SyncNowSlot::new();

#[test]
fn a_second_sync_now_while_one_runs_is_refused_and_never_queued() {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    assert_eq!(SLOT.poll(), 0);
    assert!(SLOT.start(move || {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        SyncNow::Synced
    }));
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(SLOT.running());
    assert_eq!(SLOT.poll(), -1);

    let second_ran = Arc::new(AtomicBool::new(false));
    let flag = second_ran.clone();
    assert!(!SLOT.start(move || {
        flag.store(true, Ordering::SeqCst);
        SyncNow::Synced
    }));

    release_tx.send(()).unwrap();
    for _ in 0..500 {
        if !SLOT.running() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!SLOT.running());
    assert_eq!(SLOT.poll(), SyncNow::Synced.code());
    assert!(
        !second_ran.load(Ordering::SeqCst),
        "a refused Sync now must not run later"
    );
}

static PANIC_SLOT: SyncNowSlot = SyncNowSlot::new();

#[test]
fn a_panic_in_sync_now_is_an_error_outcome_and_frees_the_slot() {
    assert!(PANIC_SLOT.start(|| panic!("simulated Sync now panic")));
    for _ in 0..500 {
        if !PANIC_SLOT.running() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!PANIC_SLOT.running());
    assert_eq!(PANIC_SLOT.poll(), SyncNow::Error.code());
    assert!(PANIC_SLOT.start(|| SyncNow::NothingNew));
}

#[test]
fn resume_writes_back_a_mark_a_checkpoint_could_not_write() {
    let fx = Fx::new("resume-remark");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);
    let playing = Layout::new("save-relay").unwrap().playing_path(GAME_ID);
    // The start wrote this device's mark; a checkpoint lost it and left the flag up.
    fx.remote.get(&playing).unwrap();
    fx.remote.delete(&playing).unwrap();
    fx.store.mark_mark_waiting(GAME_ID, NOW).unwrap();

    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);
    controller.resume(&state);
    assert!(!fx.store.mark_waiting(GAME_ID));
    fx.remote
        .get(&playing)
        .expect("resume writes the mark back");
}

#[test]
fn resume_does_nothing_without_the_flag_or_after_a_sync_off_start() {
    let fx = Fx::new("resume-idle");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);
    let playing = Layout::new("save-relay").unwrap().playing_path(GAME_ID);
    fx.remote.delete(&playing).unwrap();
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);

    // No flag: the missing mark stays missing.
    controller.resume(&state);
    assert!(fx.remote.get(&playing).is_err());

    // Flag up, but the game started with sync off: no network, flag untouched.
    fx.store.mark_mark_waiting(GAME_ID, NOW).unwrap();
    let off = PlayState::new();
    off.record(Start::SyncOff);
    let opens = fx.connector.open_calls.load(Ordering::SeqCst);
    controller.resume(&off);
    assert!(fx.store.mark_waiting(GAME_ID));
    assert_eq!(fx.connector.open_calls.load(Ordering::SeqCst), opens);
}

#[test]
fn a_restored_game_screen_starts_only_when_handled_or_plainly_off() {
    let fx = Fx::new("restored");
    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);

    // New process, nothing set up, the offer not yet answered: go back through before_play.
    let fresh = PlayState::new();
    assert!(!controller.restored_into_game(&fresh));

    // Nothing set up and the player already said Not now: boot straight in.
    fx.store.remember_not_now().unwrap();
    assert!(controller.restored_into_game(&fresh));

    // Set up in a new process: the pull has not run, so no.
    fx.set_up();
    assert!(!controller.restored_into_game(&fresh));

    // The before-Play controller ran in this process.
    let ran = PlayState::new();
    ran.record(Start::Synced);
    assert!(controller.restored_into_game(&ran));
}

#[test]
fn a_final_push_meeting_busy_behind_a_running_checkpoint_stays_push_waiting_and_is_not_lost() {
    let _serial = serial();
    let _wait = WaitOverride::set(Duration::from_millis(50));
    let fx = Fx::new("final-push-busy");
    fx.set_up();
    write_save(&fx.game.saves_dir, "v1");
    let state = booted(&fx);

    // Start a background checkpoint paused mid-upload while holding the game's OS lock (#438).
    write_save(&fx.game.saves_dir, "v2-checkpoint");
    let (gate, entered_rx, release_tx) = PutGate::new();
    let checkpoint_remote = TestRemote {
        inner: fx.remote.clone(),
        auth_error: None,
        broken: Arc::new(AtomicBool::new(false)),
        put_gate: Some(gate),
    };
    let checkpoint_game = fx.game.clone();
    let checkpoint_store = fx.store.clone();
    let checkpoint_thread = thread::spawn(move || {
        let session = sync::Session {
            remote: &checkpoint_remote,
            layout: Layout::new("save-relay").unwrap(),
            device: DEVICE.into(),
            now: NOW + 10,
        };
        sync::checkpoint(&session, &checkpoint_game, &checkpoint_store, None).unwrap()
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("checkpoint should enter remote put while holding the game lock");

    let prompt = NoPrompt;
    let controller = in_game(&fx, &prompt);
    assert_eq!(controller.sync_now_ready(&state, true), SyncReady::Busy);

    // The game writes a newer save and runs its bounded final push while the checkpoint still
    // holds the per-game lock: `prepare` marks push-waiting, `work` meets `Error::Busy`, and the
    // push-waiting flag stays up on disk.
    write_save(&fx.game.saves_dir, "v3-final");
    let push_remote = fx.remote.clone();
    let push_game = fx.game.clone();
    let push_store = fx.store.clone();
    let got = run_bounded(
        Duration::from_secs(5),
        || fx.store.mark_push_waiting(GAME_ID, NOW + 20),
        move || {
            let session = sync::Session {
                remote: push_remote.as_ref(),
                layout: Layout::new("save-relay").unwrap(),
                device: DEVICE.into(),
                now: NOW + 20,
            };
            sync::push(&session, &push_game, &push_store, None).map(|r| r.sync.message)
        },
    );
    match got {
        Err(Error::Busy(message)) => {
            assert!(
                message.contains("already running") && message.contains(GAME_ID),
                "{message}"
            );
        }
        other => panic!("expected Error::Busy behind running checkpoint, got {other:?}"),
    }
    assert!(
        fx.store.push_waiting(GAME_ID),
        "a final push meeting busy must stay push-waiting"
    );
    wait_until_free();

    // Even after the earlier checkpoint finishes, the newer local save (`v3-final`) is uploaded
    // by the next before-Play start and is never lost.
    release_tx.send(()).unwrap();
    let report = checkpoint_thread.join().unwrap();
    assert_eq!(report.sync.action, api::Action::Pushed);

    assert_eq!(run_controller(&fx, |_| {}), Start::Synced);
    let (other_game, other_store) = fx.other("tablet");
    sync::pull(
        &fx.session("tablet", NOW + 40),
        &other_game,
        &other_store,
        None,
        true,
    )
    .unwrap();
    assert_eq!(read_save(&other_game.saves_dir), "v3-final");
}

/// Hands out remotes whose services just rotated their refresh tokens, so every pull ends with a
/// token to store.
struct RotatingConnector {
    primary: Arc<MemoryRemote>,
    secondary: Arc<MemoryRemote>,
    offline: AtomicBool,
}

struct RotatingTokens;

impl Transport for RotatingTokens {
    fn send(&self, _: &Request) -> Result<Response> {
        Ok(Response::new(
            200,
            br#"{"access_token":"access","expires_in":3600,"refresh_token":"rotated"}"#.to_vec(),
        ))
    }
}

impl Connector for RotatingConnector {
    fn open(&self, config: &Config, _: &dyn CredentialStore) -> Result<service::Opened> {
        let (provider, inner) = match Service::from_server(&config.server)? {
            Service::Dropbox => (&oauth::DROPBOX, self.primary.clone()),
            _ => (&oauth::GOOGLE, self.secondary.clone()),
        };
        let client = save_relay::clients::Client {
            id: "app",
            secret: Some("public"),
        };
        let refresh = Secret::new("original");
        let tokens = TokenSource::new(provider, client, refresh, Arc::new(RotatingTokens), || NOW);
        // Outside `storing_rotation`: the rotated token waits until the pull is done.
        tokens.bearer()?;
        Ok(service::Opened {
            remote: Box::new(TestRemote {
                inner,
                auth_error: self
                    .offline
                    .load(Ordering::SeqCst)
                    .then(|| Error::Unreachable("no route".into())),
                broken: Arc::new(AtomicBool::new(false)),
                put_gate: None,
            }),
            tokens: Some(tokens),
        })
    }
}

/// A credential store that reads but refuses every write.
struct LockedStore<'a>(&'a MemoryStore);

impl CredentialStore for LockedStore<'_> {
    fn get(&self, account: &str) -> Result<Option<Secret>> {
        self.0.get(account)
    }

    fn set(&self, _: &str, _: &Secret) -> Result<()> {
        Err(Error::Credentials("the store is locked".into()))
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.0.delete(account)
    }

    fn kind(&self) -> &'static str {
        "locked"
    }
}

/// The app closes on the first blocked screen; any other screen is a failure.
struct ClosingPrompt {
    seen: Mutex<Vec<Blocked>>,
}

impl Prompt for ClosingPrompt {
    fn sign_in(&self, form: &SignInForm) -> SignInAnswer {
        panic!("unexpected sign-in screen: {form:?}")
    }

    fn conflict(&self, conflict: &Conflict) -> Resolve {
        panic!("unexpected conflict screen: {conflict:?}")
    }

    fn held(&self, device: &str, _: &str) -> HeldAnswer {
        panic!("unexpected held screen: {device}")
    }

    fn blocked(&self, why: &Blocked) -> BlockedAnswer {
        self.seen.lock().unwrap().push(why.clone());
        BlockedAnswer::Retry
    }

    fn gone(&self) -> bool {
        !self.seen.lock().unwrap().is_empty()
    }
}

/// #865: a launch pull that synced has marked the game as open before the credential store
/// refuses the rotated token. The launch then ends on the error screen, and no mark or play
/// session start is left, on either cloud.
#[test]
fn a_launch_abandoned_after_its_token_was_not_stored_leaves_no_mark() {
    for mirrored in [false, true] {
        let fx = Fx::new("token-not-stored");
        fx.set_up_with("dropbox", "player@example.org", "dbx-token");
        if mirrored {
            fx.store
                .save_mirror(&save_relay::local::MirrorConfig {
                    format: FORMAT,
                    server: "gdrive".into(),
                    user: "player@example.org".into(),
                })
                .unwrap();
        }
        write_save(&fx.game.saves_dir, "local");
        let connector = RotatingConnector {
            primary: fx.remote.clone(),
            secondary: Arc::new(MemoryRemote::new()),
            offline: AtomicBool::new(false),
        };
        let prompt = ClosingPrompt {
            seen: Mutex::new(Vec::new()),
        };
        let launch = |creds: &dyn CredentialStore| {
            Controller {
                game: &fx.game,
                store: &fx.store,
                creds,
                connector: &connector,
                prompt: &prompt,
                clock: || NOW,
                log: Box::new(|_| {}),
            }
            .before_play()
        };
        let playing = Layout::new("save-relay").unwrap().playing_path(GAME_ID);
        let marks = || {
            (
                fx.remote.read(&playing).is_some(),
                connector.secondary.read(&playing).is_some(),
            )
        };

        assert_eq!(launch(&LockedStore(&fx.creds)), Start::Abandoned);
        let seen = std::mem::take(&mut *prompt.seen.lock().unwrap());
        assert!(
            matches!(&seen[..], [Blocked::Error(why)] if why.contains("the store is locked")),
            "{seen:?}"
        );
        assert_eq!(fx.history().len(), 1, "the pull itself synced");
        assert_eq!(marks(), (false, false), "mirrored: {mirrored}");
        assert!(fx.store.load_session(GAME_ID).unwrap().is_none());

        // The store takes the token: the same launch goes through and marks.
        assert_eq!(launch(&fx.creds), Start::Synced);
        assert_eq!(marks(), (true, mirrored));
        assert!(fx.store.load_session(GAME_ID).unwrap().is_some());

        // Offline, the same refusal follows a launch that synced nothing: what the last one left
        // stays, because its saves may still be only here.
        connector.offline.store(true, Ordering::SeqCst);
        assert_eq!(launch(&LockedStore(&fx.creds)), Start::Abandoned);
        let seen = std::mem::take(&mut *prompt.seen.lock().unwrap());
        assert!(
            matches!(&seen[..], [Blocked::Error(why)] if why.contains("the store is locked")),
            "{seen:?}"
        );
        assert_eq!(marks(), (true, mirrored));
        assert!(fx.store.load_session(GAME_ID).unwrap().is_some());
    }
}
