//! `sign-out` revokes the configured OAuth service's token before deleting it (K20, A8): the
//! `data.revocation` value, the provider request, and that a failure never stops the sign-out.

use save_relay::cli::{run_with_net, Net};
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::http::{Request, Response, Transport};
use save_relay::local::{Config, LocalStore};
use save_relay::platform::{AppDirs, PathVars};
use save_relay::remote::MemoryRemote;
use save_relay::service::{game_files_account, token_account, Service};
use save_relay::{Error, Result};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const T0: u64 = 1_793_476_260;
const TOKEN: &str = "refresh-token";
static NEXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
    method: String,
    url: String,
    content_type: Option<String>,
    authorization: Option<String>,
    body: String,
}

#[derive(Clone, Copy)]
enum Answer {
    Status(u16),
    Unreachable,
}

struct Recorder {
    answer: Answer,
    seen: Mutex<Option<Seen>>,
    calls: AtomicUsize,
}

impl Recorder {
    fn answering(status: u16) -> Recorder {
        Recorder {
            answer: Answer::Status(status),
            seen: Mutex::new(None),
            calls: AtomicUsize::new(0),
        }
    }

    fn unreachable() -> Recorder {
        Recorder {
            answer: Answer::Unreachable,
            seen: Mutex::new(None),
            calls: AtomicUsize::new(0),
        }
    }

    fn seen(&self) -> Option<Seen> {
        self.seen.lock().unwrap().take()
    }

    fn seen_once(&self) -> Seen {
        self.seen().expect("a request was expected")
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl Transport for Recorder {
    fn send(&self, request: &Request) -> Result<Response> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        *self.seen.lock().unwrap() = Some(Seen {
            method: request.method.clone(),
            url: request.url.clone(),
            content_type: request.header_value("Content-Type").map(str::to_string),
            authorization: request.header_value("Authorization").map(str::to_string),
            body: String::from_utf8_lossy(&request.body).into_owned(),
        });
        match self.answer {
            Answer::Status(status) => Ok(Response::new(status, "{}")),
            Answer::Unreachable => Err(Error::Unreachable("offline".into())),
        }
    }
}

struct NoNetwork;

impl Transport for NoNetwork {
    fn send(&self, _: &Request) -> Result<Response> {
        panic!("sign-out must not use the network")
    }
}

fn clock() -> u64 {
    T0
}

fn clients() -> ClientSet {
    ClientSet {
        google_desktop: Client {
            id: "test-google-desktop-id",
            secret: None,
        },
        google_device: Client {
            id: "test-google-device-id",
            secret: None,
        },
        dropbox: Client {
            id: "test-dropbox-app-key",
            secret: None,
        },
    }
}

fn no_browser(_url: &str) -> Result<()> {
    Err(Error::SignInFailed("this test has no browser".into()))
}

struct Rig {
    root: PathBuf,
    store: LocalStore,
    vars: PathVars,
    creds: MemoryStore,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn new() -> Rig {
        let root = std::env::temp_dir().join(format!(
            "save-relay-cli-revoke-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("saves")).unwrap();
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
        Rig {
            root,
            store,
            vars,
            creds: MemoryStore::new(),
        }
    }

    fn configure(&self, server: &str, user: &str) {
        self.store
            .save_config(&Config {
                format: 1,
                server: server.into(),
                user: user.into(),
                root: "save-relay".into(),
                device: "desk".into(),
            })
            .unwrap();
    }

    fn store_token(&self, service: Service, user: &str) {
        self.creds
            .set(&token_account(service, user).unwrap(), &Secret::new(TOKEN))
            .unwrap();
    }

    fn run_with(
        &self,
        args: &[&str],
        creds: &dyn CredentialStore,
        transport: &Arc<dyn Transport>,
    ) -> (i32, String) {
        let net = Net {
            transport: transport.clone(),
            open_browser: &no_browser,
            clients: clients(),
            game_mode: false,
            clock,
        };
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let mut input = &b""[..];
        let mut output = Vec::new();
        let code = run_with_net(
            &args,
            &mut input,
            &mut output,
            &MemoryRemote::new(),
            creds,
            &self.store,
            &self.vars,
            clock(),
            &net,
        );
        (code, String::from_utf8(output).unwrap())
    }

    fn sign_out_with(
        &self,
        creds: &dyn CredentialStore,
        transport: &Arc<dyn Transport>,
    ) -> (i32, Value) {
        let (code, text) = self.run_with(&["sign-out", "--json"], creds, transport);
        assert_eq!(
            text.lines().count(),
            1,
            "expected one envelope line, got: {text}"
        );
        (code, serde_json::from_str(&text).unwrap())
    }

    fn sign_out(&self, transport: &Arc<dyn Transport>) -> (i32, Value) {
        self.sign_out_with(&self.creds, transport)
    }

    fn sync_off(&self) {
        let transport: Arc<dyn Transport> = Arc::new(NoNetwork);
        let (code, text) = self.run_with(&["sync-off", "--json"], &self.creds, &transport);
        assert_eq!(code, 0, "{text}");
    }

    fn assert_signed_out(&self, service: Service, user: &str) {
        assert!(
            self.creds
                .get(&token_account(service, user).unwrap())
                .unwrap()
                .is_none(),
            "the refresh token is still stored"
        );
        assert!(self.store.load_config().unwrap().is_none());
    }

    fn assert_clean_folders(&self) {
        let mut files = Vec::new();
        files_under(&self.root, &mut files);
        for file in files {
            let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
            assert!(!text.contains(TOKEN), "{} holds the token", file.display());
        }
    }
}

fn files_under(dir: &std::path::Path, found: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path, found);
            } else {
                found.push(path);
            }
        }
    }
}

fn revocation(envelope: &Value) -> &str {
    envelope["data"]["revocation"].as_str().unwrap()
}

#[test]
fn gdrive_sign_out_revokes_the_token_then_deletes_it() {
    let rig = Rig::new();
    rig.configure("gdrive", "alice");
    rig.store_token(Service::Gdrive, "alice");
    let recorder = Arc::new(Recorder::answering(200));
    let transport: Arc<dyn Transport> = recorder.clone();

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "revoked");
    assert_eq!(envelope["data"].as_object().unwrap().len(), 1);

    let seen = recorder.seen_once();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.url, "https://oauth2.googleapis.com/revoke");
    assert_eq!(
        seen.content_type.as_deref(),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(seen.body, format!("token={TOKEN}"));

    rig.assert_signed_out(Service::Gdrive, "alice");
    rig.assert_clean_folders();
}

#[test]
fn gdrive_failure_still_signs_out() {
    let rig = Rig::new();
    rig.configure("gdrive", "alice");
    rig.store_token(Service::Gdrive, "alice");
    let transport: Arc<dyn Transport> = Arc::new(Recorder::answering(500));

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "failed");
    rig.assert_signed_out(Service::Gdrive, "alice");
}

#[test]
fn dropbox_sign_out_uses_a_bearer_and_an_empty_body() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    rig.store_token(Service::Dropbox, "alice");
    let recorder = Arc::new(Recorder::answering(200));
    let transport: Arc<dyn Transport> = recorder.clone();

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "revoked");

    let seen = recorder.seen_once();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.url, "https://api.dropboxapi.com/2/auth/token/revoke");
    assert_eq!(seen.content_type, None);
    assert_eq!(seen.authorization, Some(format!("Bearer {TOKEN}")));
    assert!(seen.body.is_empty());

    rig.assert_signed_out(Service::Dropbox, "alice");
    rig.assert_clean_folders();
}

#[test]
fn dropbox_401_is_revoked_already_and_still_signs_out() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    rig.store_token(Service::Dropbox, "alice");
    let transport: Arc<dyn Transport> = Arc::new(Recorder::answering(401));

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "revoked");
    rig.assert_signed_out(Service::Dropbox, "alice");
}

#[test]
fn a_network_failure_is_failed_and_still_signs_out() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    rig.store_token(Service::Dropbox, "alice");
    let transport: Arc<dyn Transport> = Arc::new(Recorder::unreachable());

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "failed");
    rig.assert_signed_out(Service::Dropbox, "alice");
}

#[test]
fn nextcloud_is_not_applicable() {
    let rig = Rig::new();
    rig.configure("https://example.org", "alice");
    let transport: Arc<dyn Transport> = Arc::new(NoNetwork);

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "not_applicable");
    assert!(rig.store.load_config().unwrap().is_none());
}

#[test]
fn no_configuration_is_not_applicable() {
    let rig = Rig::new();
    let transport: Arc<dyn Transport> = Arc::new(NoNetwork);

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "not_applicable");
}

#[test]
fn no_stored_token_is_not_applicable() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    let transport: Arc<dyn Transport> = Arc::new(NoNetwork);

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "not_applicable");
    assert!(rig.store.load_config().unwrap().is_none());
}

struct UnreadableStore;

impl CredentialStore for UnreadableStore {
    fn get(&self, _: &str) -> Result<Option<Secret>> {
        Err(Error::Credentials("cannot read".into()))
    }
    fn set(&self, _: &str, _: &Secret) -> Result<()> {
        Ok(())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn kind(&self) -> &'static str {
        "test"
    }
}

#[test]
fn a_store_that_does_not_read_is_not_applicable() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    let transport: Arc<dyn Transport> = Arc::new(NoNetwork);

    let (code, envelope) = rig.sign_out_with(&UnreadableStore, &transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "not_applicable");
    assert!(rig.store.load_config().unwrap().is_none());
}

#[test]
fn sync_off_keeps_a_game_files_token_that_sign_out_revokes_and_deletes() {
    let rig = Rig::new();
    rig.configure("gdrive", "alice");
    rig.store_token(Service::Gdrive, "alice");
    rig.sync_off();

    // "Turn off save sync" left only the game-files record and its token copy.
    let kept = game_files_account(Service::Gdrive, "alice").unwrap();
    assert!(rig.creds.get(&kept).unwrap().is_some());
    assert!(rig.store.load_config().unwrap().is_none());
    assert!(rig.store.load_game_files_setup().unwrap().is_some());

    let recorder = Arc::new(Recorder::answering(200));
    let transport: Arc<dyn Transport> = recorder.clone();
    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "revoked");

    let seen = recorder.seen_once();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.url, "https://oauth2.googleapis.com/revoke");
    assert_eq!(seen.body, format!("token={TOKEN}"));

    // The kept copy is deleted locally afterwards, with the record.
    assert!(rig.creds.get(&kept).unwrap().is_none());
    assert!(rig.store.load_game_files_setup().unwrap().is_none());
    rig.assert_clean_folders();
}

#[test]
fn a_failing_revoke_of_the_kept_game_files_token_reports_failed_and_deletes_it() {
    let rig = Rig::new();
    rig.configure("dropbox", "alice");
    rig.store_token(Service::Dropbox, "alice");
    rig.sync_off();

    let kept = game_files_account(Service::Dropbox, "alice").unwrap();
    let transport: Arc<dyn Transport> = Arc::new(Recorder::answering(500));

    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "failed");
    assert!(rig.creds.get(&kept).unwrap().is_none());
    assert!(rig.store.load_game_files_setup().unwrap().is_none());
}

#[test]
fn a_token_held_under_both_records_is_revoked_once() {
    let rig = Rig::new();
    rig.configure("gdrive", "alice");
    rig.store_token(Service::Gdrive, "alice");
    rig.sync_off();

    // The same secret is now under both the sync and game-files records.
    rig.configure("gdrive", "alice");
    rig.store_token(Service::Gdrive, "alice");

    let recorder = Arc::new(Recorder::answering(200));
    let transport: Arc<dyn Transport> = recorder.clone();
    let (code, envelope) = rig.sign_out(&transport);
    assert_eq!(code, 0, "{envelope}");
    assert_eq!(revocation(&envelope), "revoked");
    assert_eq!(recorder.calls(), 1, "the shared token is revoked once");
}
