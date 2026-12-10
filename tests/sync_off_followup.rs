//! Locked tests for issue #569:
//! - `FileStore::retain` wipes removed entries (K8) and removes the file when empty.
//! - `sign-out` reports failed deletes (including the game-files account from `clear_game_files_sign_in`)
//!   after clearing the game-files setup and every deletable account; a failed delete keeps the config
//!   so sign-out can be retried.

use save_relay::creds::{CredentialStore, FileStore, Secret};
#[cfg(feature = "http")]
use save_relay::{Error, Result};
#[cfg(feature = "http")]
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(feature = "http")]
use std::sync::Mutex;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "sr-569-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join("logins.json")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn file_store_retain_keeps_requested_entries_and_drops_others() {
    let dir = Scratch::new("retain-keep");
    let file = dir.file();
    let store = FileStore::new(&file);
    store
        .set("keep@cloud.test", &Secret::new("kept-secret"))
        .unwrap();
    store
        .set("drop@cloud.test", &Secret::new("dropped-secret"))
        .unwrap();

    store.retain(&["keep@cloud.test"]).unwrap();

    assert!(file.is_file());
    assert_eq!(
        store
            .get("keep@cloud.test")
            .unwrap()
            .as_ref()
            .map(Secret::expose),
        Some("kept-secret")
    );
    assert!(store.get("drop@cloud.test").unwrap().is_none());
}

#[test]
fn file_store_retain_removes_file_when_every_entry_is_removed() {
    let dir = Scratch::new("retain-empty");
    let file = dir.file();
    let store = FileStore::new(&file);
    store
        .set("one@cloud.test", &Secret::new("secret-one"))
        .unwrap();
    store
        .set("two@cloud.test", &Secret::new("secret-two"))
        .unwrap();
    assert!(file.is_file());

    store.retain(&["not-present@cloud.test"]).unwrap();

    assert!(!file.exists(), "empty credential file should be removed");
}

#[cfg(feature = "http")]
mod cli_sign_out {
    use super::*;
    use save_relay::cli::{run_with_net, Net};
    use save_relay::clients::{Client, ClientSet};
    use save_relay::fake::REFRESH_TOKEN;
    use save_relay::http::{Request, Response, Transport};
    use save_relay::local::{Config, GameFilesSetup, LocalStore};
    use save_relay::platform::{AppDirs, PathVars};
    use save_relay::remote::MemoryRemote;
    use save_relay::service::{game_files_account, pending_account, token_account, Service};
    use serde_json::Value;
    use std::sync::Arc;

    const T0: u64 = 1_793_476_260;
    const ACCOUNT: &str = "fake@example.com";

    struct Silent;

    impl Transport for Silent {
        fn send(&self, _: &Request) -> Result<Response> {
            Err(Error::Unreachable("no network in this test".into()))
        }
    }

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

    fn dirs(name: &str) -> (Scratch, LocalStore, PathVars) {
        let scratch = Scratch::new(name);
        let root = &scratch.0;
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
        (scratch, store, vars)
    }

    fn run_json(
        store: &LocalStore,
        vars: &PathVars,
        creds: &dyn CredentialStore,
        line: &str,
    ) -> (i32, Value) {
        let mut args: Vec<String> = line.split_whitespace().map(String::from).collect();
        args.push("--json".into());
        let net = Net {
            transport: Arc::new(Silent),
            open_browser: &no_browser,
            clients: clients(),
            game_mode: false,
            clock: || T0,
        };
        let mut output = Vec::new();
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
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
        let text = String::from_utf8(output).unwrap();
        let value: Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("not json ({e}): {text}"));
        (code, value)
    }

    #[derive(Default)]
    struct SelectiveRefusingStore {
        secrets: Mutex<BTreeMap<String, Secret>>,
        refuse_delete_for: Mutex<BTreeSet<String>>,
    }

    impl SelectiveRefusingStore {
        fn refuse(&self, account: &str) {
            self.refuse_delete_for
                .lock()
                .unwrap()
                .insert(account.to_owned());
        }
    }

    impl CredentialStore for SelectiveRefusingStore {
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
            if self.refuse_delete_for.lock().unwrap().contains(account) {
                return Err(Error::Credentials("the test store refuses a delete".into()));
            }
            self.secrets.lock().unwrap().remove(account);
            Ok(())
        }
        fn kind(&self) -> &'static str {
            "selective"
        }
    }

    #[test]
    fn sign_out_refused_delete_reports_leftover_keeps_config_and_clears_deletable() {
        let (_scratch, store, vars) = dirs("signout-sync-refused");
        let creds = SelectiveRefusingStore::default();
        store
            .save_config(&Config {
                format: save_relay::local::FORMAT,
                server: "dropbox".into(),
                user: ACCOUNT.into(),
                root: "save-relay".into(),
                device: "desk".into(),
            })
            .unwrap();
        let sync_account = token_account(Service::Dropbox, ACCOUNT).unwrap();
        let deletable_pending = pending_account(Service::Gdrive);
        creds
            .set(&sync_account, &Secret::new(REFRESH_TOKEN))
            .unwrap();
        creds
            .set(&deletable_pending, &Secret::new("pending-secret"))
            .unwrap();
        creds.refuse(&sync_account);

        let (code, e) = run_json(&store, &vars, &creds, "sign-out");
        assert_eq!(code, 4, "{e}");
        assert_eq!(e["error"]["code"], "credentials");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(&sync_account),
            "error should name leftover account {sync_account}: {message}"
        );
        assert!(
            !message.contains(REFRESH_TOKEN),
            "error must never contain secret: {message}"
        );
        assert!(
            store.load_config().unwrap().is_some(),
            "config is kept so sign-out can be retried (as failed_sign_out_keeps_configuration_for_retry locks)"
        );
        assert!(
            creds.get(&deletable_pending).unwrap().is_none(),
            "deletable accounts should still be removed"
        );
    }

    #[test]
    fn sign_out_after_sync_off_reports_failed_game_files_delete() {
        let (_scratch, store, vars) = dirs("signout-gf-refused");
        let creds = SelectiveRefusingStore::default();
        store
            .save_game_files_setup(&GameFilesSetup {
                server: "dropbox".into(),
                user: ACCOUNT.into(),
                client_kind: None,
            })
            .unwrap();
        let gf_account = game_files_account(Service::Dropbox, ACCOUNT).unwrap();
        let deletable_pending = pending_account(Service::Dropbox);
        creds.set(&gf_account, &Secret::new(REFRESH_TOKEN)).unwrap();
        creds
            .set(&deletable_pending, &Secret::new("pending-secret"))
            .unwrap();
        creds.refuse(&gf_account);

        let (code, e) = run_json(&store, &vars, &creds, "sign-out");
        assert_eq!(code, 4, "{e}");
        assert_eq!(e["error"]["code"], "credentials");
        let message = e["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(&gf_account),
            "error should name leftover game-files account {gf_account}: {message}"
        );
        assert!(
            !message.contains(REFRESH_TOKEN),
            "error must never contain secret: {message}"
        );
        assert!(
            store.load_game_files_setup().unwrap().is_none(),
            "game-files setup should still be cleared"
        );
        assert!(
            creds.get(&deletable_pending).unwrap().is_none(),
            "deletable accounts should still be removed"
        );
    }
}
