//! The second cloud's record (X3): `<config>/mirror.json`, kept apart from `config.json` so a
//! build that does not know it still reads the primary's config, and `service::open_mirror`.
//! Invented accounts and tokens only.
#![allow(clippy::arc_with_non_send_sync)]
use save_relay::clients::{Client, ClientSet};
use save_relay::creds::{CredentialStore, MemoryStore, Secret};
use save_relay::fake::{FakeDrive, REFRESH_TOKEN};
use save_relay::http::Transport;
use save_relay::local::{Config, LocalStore, MirrorConfig};
use save_relay::platform::AppDirs;
use save_relay::service::{open_mirror, token_account, Service};
use save_relay::Error;
use std::fs;
use std::sync::Arc;

struct TempDir(std::path::PathBuf);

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
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn store(name: &str) -> (LocalStore, TempDir) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "save-relay-mirror-config-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    let dirs = AppDirs {
        config: root.join("config"),
        data: root.join("data"),
    };
    (LocalStore::new(dirs), TempDir(root))
}

fn primary() -> Config {
    Config {
        format: 1,
        server: "dropbox".into(),
        user: "me@example.org".into(),
        root: "save-relay".into(),
        device: "desk".into(),
    }
}

fn mirror() -> MirrorConfig {
    MirrorConfig {
        format: 1,
        server: "gdrive".into(),
        user: "me@example.org".into(),
    }
}

fn clients() -> ClientSet {
    let client = Client {
        id: "test-id",
        secret: Some("test-secret"),
    };
    ClientSet {
        google_desktop: client,
        google_device: client,
        dropbox: Client {
            id: "test-key",
            secret: None,
        },
    }
}

#[test]
fn there_is_no_mirror_until_one_is_saved_and_it_round_trips() {
    let (store, root) = store("round");
    assert_eq!(store.load_mirror().unwrap(), None);
    store.save_mirror(&mirror()).unwrap();
    assert_eq!(store.load_mirror().unwrap(), Some(mirror()));
    assert!(root.join("config/mirror.json").is_file());
    assert!(
        !root.join("config/config.json").exists(),
        "the primary's config is not touched"
    );
    let text = fs::read_to_string(root.join("config/mirror.json")).unwrap();
    assert!(
        !text.contains("token") && !text.contains("password"),
        "{text}"
    );
}

#[test]
fn clear_removes_only_the_mirror_and_clearing_twice_is_fine() {
    let (store, _root) = store("clear");
    store.save_config(&primary()).unwrap();
    store.save_mirror(&mirror()).unwrap();
    store.clear_mirror().unwrap();
    store.clear_mirror().unwrap();
    assert_eq!(store.load_mirror().unwrap(), None);
    assert!(store.load_config().unwrap().is_some());
}

#[test]
fn a_newer_format_or_unreadable_file_is_state_invalid() {
    let (store, root) = store("format");
    fs::create_dir_all(root.join("config")).unwrap();
    fs::write(
        root.join("config/mirror.json"),
        r#"{"format":2,"server":"gdrive","user":"x"}"#,
    )
    .unwrap();
    assert!(matches!(store.load_mirror(), Err(Error::StateInvalid(_))));
    fs::write(root.join("config/mirror.json"), "not json").unwrap();
    assert!(matches!(store.load_mirror(), Err(Error::StateInvalid(_))));
}

#[test]
fn open_mirror_uses_the_mirror_service_and_its_own_token() {
    let creds = MemoryStore::new();
    creds
        .set(
            &token_account(Service::Gdrive, "me@example.org").unwrap(),
            &Secret::new(REFRESH_TOKEN),
        )
        .unwrap();
    let transport: Arc<dyn Transport> = Arc::new(FakeDrive::new());
    let opened = open_mirror(
        &primary(),
        &mirror(),
        &creds,
        transport,
        || 1_793_476_260,
        &clients(),
    )
    .unwrap();
    assert!(
        opened.tokens.is_some(),
        "an OAuth service carries its token source"
    );
}

#[test]
fn open_mirror_without_its_token_is_not_set_up() {
    let creds = MemoryStore::new();
    let transport: Arc<dyn Transport> = Arc::new(FakeDrive::new());
    let result = open_mirror(
        &primary(),
        &mirror(),
        &creds,
        transport,
        || 1_793_476_260,
        &clients(),
    );
    assert!(matches!(result, Err(Error::NotSetUp)));
}
