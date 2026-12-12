//! #493: "Turn off save sync" (`sync-off`) keeps the game-file sign-in so installs still work,
//! and `sign-out` ends both. Over `cli::run_with_net` with `MemoryStore`, `FileStore` and the
//! game-files fakes: the Dropbox plan through the local ranged server (`support_gamefiles`), and
//! the Nextcloud and Drive sources opened from the kept record.
#![cfg(feature = "http")]

mod support_gamefiles;

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{self, CredentialStore, FileStore, MemoryStore, Secret};
use save_relay::fake::REFRESH_TOKEN;
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, GameFilesSetup, LocalStore, Session};
use save_relay::pending::{ChoiceKind, PendingChoice};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::service::{
    self, game_files_account, google_client_account, token_account, Service,
};
use save_relay::stamp;
use save_relay::{Error, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use support_gamefiles::*;

const T0: u64 = 1_793_476_260;
const ACCOUNT: &str = "fake@example.com";
const APP: &str = "ios-one";
const CLOUD: &str = "https://cloud.example.org";
const CLOUD_USER: &str = "alice";

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn no_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed("no browser".into()))
}

fn clients() -> ClientSet {
    ClientSet {
        google_desktop: Client {
            id: "g",
            secret: Some("s"),
        },
        google_device: Client {
            id: "g",
            secret: Some("s"),
        },
        dropbox: Client {
            id: "test-dropbox-app-key",
            secret: None,
        },
    }
}

/// A transport that refuses every request: opening a source must not send one.
struct Silent;

impl Transport for Silent {
    fn send(&self, _: &Request) -> Result<Response> {
        Err(Error::Unreachable("no network in this test".into()))
    }
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = save_relay::gamefiles::readonly::remove_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dirs() -> (TempDir, LocalStore, PathVars) {
    let root = std::env::temp_dir().join(format!(
        "sr-sync-off-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let vars = PathVars {
        home: root.join("home"),
        data: root.join("data"),
        config: root.join("config"),
        documents: None,
    };
    let store = LocalStore::new(AppDirs {
        config: root.join("config").join("save-relay"),
        data: root.join("data").join("save-relay"),
    });
    (TempDir(root), store, vars)
}

fn run(
    store: &LocalStore,
    vars: &PathVars,
    transport: Arc<dyn Transport>,
    creds: &dyn CredentialStore,
    line: &str,
) -> (i32, String) {
    run_stdin(store, vars, transport, creds, line, b"")
}

fn run_stdin(
    store: &LocalStore,
    vars: &PathVars,
    transport: Arc<dyn Transport>,
    creds: &dyn CredentialStore,
    line: &str,
    stdin: &[u8],
) -> (i32, String) {
    let args: Vec<String> = line.split_whitespace().map(String::from).collect();
    let net = Net {
        transport,
        open_browser: &no_browser,
        clients: clients(),
        game_mode: false,
        clock: || T0,
    };
    let mut output = Vec::new();
    let mut input = std::io::Cursor::new(stdin.to_vec());
    let code = run_with_net(
        &args,
        &mut input,
        &mut output,
        &MemoryRemote::new(),
        creds,
        store,
        vars,
        T0,
        &net,
    );
    (code, String::from_utf8(output).unwrap())
}

/// `line --json`, out of the one envelope line.
fn json(
    store: &LocalStore,
    vars: &PathVars,
    transport: Arc<dyn Transport>,
    creds: &dyn CredentialStore,
    line: &str,
) -> (i32, Value) {
    let (code, out) = run(store, vars, transport, creds, &format!("{line} --json"));
    assert_eq!(
        out.trim_end().lines().count(),
        1,
        "one envelope line: {out}"
    );
    let envelope: Value = serde_json::from_str(out.trim_end()).unwrap();
    assert!(
        !out.contains(REFRESH_TOKEN),
        "no token in the output: {out}"
    );
    (code, envelope)
}

fn config(server: &str, user: &str) -> Config {
    Config {
        format: 1,
        server: server.into(),
        user: user.into(),
        root: "save-relay".into(),
        device: "desk".into(),
    }
}

fn sign_in_dropbox(store: &LocalStore, creds: &dyn CredentialStore) {
    store.save_config(&config("dropbox", ACCOUNT)).unwrap();
    creds
        .set(
            &token_account(Service::Dropbox, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN.to_string()),
        )
        .unwrap();
}

fn sign_in_nextcloud(store: &LocalStore, creds: &dyn CredentialStore) {
    store.save_config(&config(CLOUD, CLOUD_USER)).unwrap();
    creds
        .set(
            &creds::account(CLOUD, CLOUD_USER).unwrap(),
            &Secret::new("app-password"),
        )
        .unwrap();
}

fn sign_in_drive(store: &LocalStore, creds: &dyn CredentialStore) {
    store.save_config(&config("gdrive", ACCOUNT)).unwrap();
    creds
        .set(
            &token_account(Service::Gdrive, ACCOUNT).unwrap(),
            &Secret::new(REFRESH_TOKEN.to_string()),
        )
        .unwrap();
    creds
        .set(&google_client_account(ACCOUNT), &Secret::new("device"))
        .unwrap();
}

fn game_account(service: Service, user: &str) -> String {
    game_files_account(service, user).unwrap()
}

// ---------------------------------------------------------------------------------------
// Dropbox: the whole path through the CLI over the ranged fake
// ---------------------------------------------------------------------------------------

#[test]
fn dropbox_sync_off_keeps_installs_and_sign_out_ends_both() {
    let (root, store, vars) = dirs();
    let server = RangeServer::start();
    server.put_game(APP, &[("a.bin", b"abc")]);
    let creds = MemoryStore::new();
    sign_in_dropbox(&store, &creds);
    let transport: Arc<dyn Transport> = server.transport();
    let dest = root.join("game");
    let state = root.join("state");
    let plan = format!(
        "game-files plan {APP} --dest {} --state {}",
        dest.display(),
        state.display()
    );

    // Set up, the install works from the sync sign-in.
    let (code, e) = json(&store, &vars, transport.clone(), &creds, &plan);
    assert_eq!(code, 0, "{e}");

    let (code, out) = run(&store, &vars, transport.clone(), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("Sync is off. Game installs still work."),
        "{out}"
    );

    // The sync setup is gone; the game-files record and account hold the copy.
    assert!(store.load_config().unwrap().is_none());
    assert_eq!(
        store.load_game_files_setup().unwrap().unwrap(),
        GameFilesSetup {
            server: "dropbox".into(),
            user: ACCOUNT.into(),
            client_kind: None,
        }
    );
    let kept = game_account(Service::Dropbox, ACCOUNT);
    assert_eq!(
        creds.get(&kept).unwrap().unwrap().expose(),
        REFRESH_TOKEN,
        "the game-files account keeps the sign-in"
    );
    assert_eq!(
        creds
            .get(&token_account(Service::Dropbox, ACCOUNT).unwrap())
            .unwrap(),
        None,
        "the sync account is gone"
    );

    // A pull is not set up; an install still works from the kept record.
    let (code, e) = json(&store, &vars, transport.clone(), &creds, "pull demo-game");
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
    let (code, e) = json(&store, &vars, transport.clone(), &creds, &plan);
    assert_eq!(code, 0, "{e}");

    // Sign-out ends both.
    let (code, out) = run(&store, &vars, transport.clone(), &creds, "sign-out");
    assert_eq!(code, 0, "{out}");
    assert!(store.load_game_files_setup().unwrap().is_none());
    assert_eq!(creds.get(&kept).unwrap(), None);
    let (code, e) = json(&store, &vars, transport.clone(), &creds, &plan);
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
    let (code, e) = json(&store, &vars, transport, &creds, "pull demo-game");
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
}

// ---------------------------------------------------------------------------------------
// Nextcloud and Drive: the kept record opens the source (no fake game-files server)
// ---------------------------------------------------------------------------------------

#[test]
fn nextcloud_sync_off_keeps_the_app_password_for_installs() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    sign_in_nextcloud(&store, &creds);
    let transport: Arc<dyn Transport> = Arc::new(Silent);

    let (code, e) = json(&store, &vars, transport.clone(), &creds, "sync-off");
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "sync-off");
    assert_eq!(e["data"], serde_json::json!({}));

    let setup = store.load_game_files_setup().unwrap().unwrap();
    assert_eq!(setup.server, CLOUD);
    assert_eq!(setup.user, CLOUD_USER);
    assert_eq!(setup.client_kind, None);
    assert!(store.load_config().unwrap().is_none());
    assert_eq!(
        creds
            .get(&creds::account(CLOUD, CLOUD_USER).unwrap())
            .unwrap(),
        None
    );
    assert_eq!(
        creds
            .get(&game_account(Service::Nextcloud, CLOUD_USER))
            .unwrap()
            .unwrap()
            .expose(),
        "app-password"
    );

    let opened =
        service::open_game_files_source(&store, &creds, transport.clone(), || T0, &clients())
            .unwrap();
    assert_eq!(opened.source.service(), "nextcloud");
    assert!(opened.tokens.is_none());

    let (code, e) = json(&store, &vars, transport, &creds, "pull demo-game");
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
}

#[test]
fn drive_sync_off_keeps_the_refresh_token_and_the_client_kind() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    sign_in_drive(&store, &creds);
    let transport: Arc<dyn Transport> = Arc::new(Silent);

    let (code, out) = run(&store, &vars, transport.clone(), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");

    let setup = store.load_game_files_setup().unwrap().unwrap();
    assert_eq!(setup.server, "gdrive");
    assert_eq!(setup.user, ACCOUNT);
    assert_eq!(setup.client_kind.as_deref(), Some("device"));
    assert!(store.load_config().unwrap().is_none());
    assert_eq!(
        creds
            .get(&token_account(Service::Gdrive, ACCOUNT).unwrap())
            .unwrap(),
        None
    );
    assert_eq!(creds.get(&google_client_account(ACCOUNT)).unwrap(), None);
    let kept = game_account(Service::Gdrive, ACCOUNT);
    assert_eq!(creds.get(&kept).unwrap().unwrap().expose(), REFRESH_TOKEN);

    let opened =
        service::open_game_files_source(&store, &creds, transport.clone(), || T0, &clients())
            .unwrap();
    assert_eq!(opened.source.service(), "gdrive");
    assert_eq!(opened.account.as_deref(), Some(kept.as_str()));

    let (code, e) = json(&store, &vars, transport, &creds, "pull demo-game");
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "not_set_up");
}

// ---------------------------------------------------------------------------------------
// A new setup removes what sync-off kept
// ---------------------------------------------------------------------------------------

#[test]
fn a_new_setup_removes_the_kept_game_files_account_and_record() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    sign_in_dropbox(&store, &creds);
    let transport: Arc<dyn Transport> = Arc::new(Silent);
    let (code, out) = run(&store, &vars, transport.clone(), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    let kept = game_account(Service::Dropbox, ACCOUNT);
    assert!(creds.get(&kept).unwrap().is_some());

    let (code, out) = run_stdin(
        &store,
        &vars,
        transport,
        &creds,
        &format!("setup --server {CLOUD} --user {CLOUD_USER}"),
        b"new-password\n",
    );
    assert_eq!(code, 0, "{out}");
    assert!(store.load_config().unwrap().is_some());
    assert!(store.load_game_files_setup().unwrap().is_none());
    assert_eq!(creds.get(&kept).unwrap(), None);
}

// ---------------------------------------------------------------------------------------
// A damaged FileStore does not keep sync on
// ---------------------------------------------------------------------------------------

#[test]
fn a_damaged_file_store_still_turns_sync_off_and_is_removed() {
    let (root, store, vars) = dirs();
    let path = root.join("logins.json");
    let creds = FileStore::new(&path);
    sign_in_dropbox(&store, &creds);
    assert!(path.exists());
    fs::write(&path, b"not json").unwrap();

    let (code, out) = run(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    assert!(!path.exists(), "the unreadable file is cleared");
    assert!(store.load_config().unwrap().is_none());
    assert!(store.load_game_files_setup().unwrap().is_none());
}

// ---------------------------------------------------------------------------------------
// A store that refuses a delete
// ---------------------------------------------------------------------------------------

/// A file-like store the test can make refuse a delete, a retain or a whole-file removal.
#[derive(Default)]
struct RefusingFile {
    secrets: Mutex<BTreeMap<String, Secret>>,
    refuse_delete: AtomicBool,
    refuse_retain: AtomicBool,
    refuse_remove: AtomicBool,
}

impl RefusingFile {
    fn new() -> RefusingFile {
        RefusingFile::default()
    }

    fn all(&self) -> Vec<String> {
        self.secrets.lock().unwrap().keys().cloned().collect()
    }
}

impl CredentialStore for RefusingFile {
    fn get(&self, account: &str) -> Result<Option<Secret>> {
        Ok(self.secrets.lock().unwrap().get(account).cloned())
    }
    fn set(&self, account: &str, secret: &Secret) -> Result<()> {
        self.secrets
            .lock()
            .unwrap()
            .insert(account.to_owned(), secret.clone());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<()> {
        if self.refuse_delete.load(Ordering::SeqCst) {
            return Err(Error::Credentials("the test store refuses a delete".into()));
        }
        self.secrets.lock().unwrap().remove(account);
        Ok(())
    }
    fn retain(&self, accounts: &[&str]) -> Result<()> {
        if self.refuse_retain.load(Ordering::SeqCst) {
            return Err(Error::Credentials("the test store refuses a retain".into()));
        }
        self.secrets
            .lock()
            .unwrap()
            .retain(|account, _| accounts.contains(&account.as_str()));
        Ok(())
    }
    fn remove_file(&self) -> Result<()> {
        if self.refuse_remove.load(Ordering::SeqCst) {
            return Err(Error::Credentials(
                "the test store refuses a removal".into(),
            ));
        }
        self.secrets.lock().unwrap().clear();
        Ok(())
    }
    fn kind(&self) -> &'static str {
        "file"
    }
}

#[test]
fn a_refused_delete_keeps_only_the_game_files_account() {
    let (_root, store, vars) = dirs();
    let creds = RefusingFile::new();
    sign_in_dropbox(&store, &creds);
    creds.refuse_delete.store(true, Ordering::SeqCst);

    let (code, out) = run(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    assert!(store.load_config().unwrap().is_none());
    let kept = game_account(Service::Dropbox, ACCOUNT);
    assert_eq!(creds.all(), vec![kept.clone()]);
    assert!(creds.get(&kept).unwrap().is_some());
}

#[test]
fn a_store_that_cannot_delete_or_keep_answers_an_error_naming_what_is_left() {
    let (_root, store, vars) = dirs();
    let creds = RefusingFile::new();
    sign_in_dropbox(&store, &creds);
    creds.refuse_delete.store(true, Ordering::SeqCst);
    creds.refuse_retain.store(true, Ordering::SeqCst);
    creds.refuse_remove.store(true, Ordering::SeqCst);

    let (code, e) = json(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 4, "{e}");
    assert_eq!(e["error"]["code"], "credentials");
    let message = e["error"]["message"].as_str().unwrap();
    let left = token_account(Service::Dropbox, ACCOUNT).unwrap();
    assert!(message.contains(&left), "names what is left: {message}");
    assert!(!message.contains(REFRESH_TOKEN), "no secret: {message}");
    // Everything else was done first.
    assert!(store.load_config().unwrap().is_none());
}

// ---------------------------------------------------------------------------------------
// Per-game sync state goes with sync-off
// ---------------------------------------------------------------------------------------

#[test]
fn sync_off_clears_push_waiting_sessions_and_pending_choices() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    sign_in_dropbox(&store, &creds);
    store.mark_push_waiting("game-a", T0).unwrap();
    store
        .save_session(&Session {
            format: 1,
            game: "game-a".into(),
            started: T0,
        })
        .unwrap();
    store
        .save_pending(&PendingChoice {
            format: 1,
            game: "game-a".into(),
            kind: ChoiceKind::Held,
            server: None,
            local: None,
            server_card: None,
            local_card: None,
            held: None,
            time: stamp::rfc3339(T0),
            answer: None,
        })
        .unwrap();
    assert!(store.push_waiting("game-a"));

    let (code, out) = run(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    assert!(!store.push_waiting("game-a"));
    assert!(store.load_session("game-a").unwrap().is_none());
    assert!(store.load_pending("game-a").unwrap().is_none());
}

#[test]
fn sync_off_and_sign_out_clear_the_mark_waiting_flag() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    sign_in_dropbox(&store, &creds);
    store.mark_mark_waiting("game-a", T0).unwrap();
    assert!(store.mark_waiting("game-a"));

    let (code, out) = run(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 0, "{out}");
    assert!(!store.mark_waiting("game-a"));

    // A fresh sign-in, then signing out, clears it too.
    sign_in_dropbox(&store, &creds);
    store.mark_mark_waiting("game-a", T0).unwrap();
    assert!(store.mark_waiting("game-a"));
    let (code, out) = run(&store, &vars, Arc::new(Silent), &creds, "sign-out");
    assert_eq!(code, 0, "{out}");
    assert!(!store.mark_waiting("game-a"));
}

// ---------------------------------------------------------------------------------------
// Nothing to turn off
// ---------------------------------------------------------------------------------------

#[test]
fn sync_off_with_no_setup_succeeds() {
    let (_root, store, vars) = dirs();
    let creds = MemoryStore::new();
    let (code, e) = json(&store, &vars, Arc::new(Silent), &creds, "sync-off");
    assert_eq!(code, 0, "{e}");
    assert_eq!(e["command"], "sync-off");
    assert_eq!(e["data"], serde_json::json!({}));
}
