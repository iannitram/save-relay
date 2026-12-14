//! Tests for #510 (#433): pairing keys in the credential store, `remember_peer`, and the
//! remembered hub. The tests are new, as the issue says: the two-store order, the concurrency
//! test and the "no key in any file" test.
//!
//! The API these tests expect from `save_relay::hub::peers`:
//! - `remember_peer(hub_dir: &Path, store: &dyn CredentialStore, app: &str, name: &str,
//!   key: &[u8; 32]) -> Result<()>`: the key goes into `store` under the namespaced account
//!   `hub/<app>/<name>`, the name into `peers.json`, which holds names only.
//! - `pairing_key(hub_dir: &Path, store: &dyn CredentialStore, app: &str, name: &str)
//!   -> Result<Zeroizing<[u8; 32]>>`: the key reads back through the store; a name whose key
//!   is missing, or a secret that is not 64 lowercase hex digits, or a key with no name, reads
//!   as `Error::Hub("this device is not paired")`.
//! - `forget_peer(hub_dir: &Path, store: &dyn CredentialStore, app: &str, name: &str)
//!   -> Result<bool>`: the name is removed first, then the key is deleted.
//! - `remember_hub(hub_dir: &Path, name: &str, address: &str) -> Result<()>`: `hub.json`
//!   (hub name and last address) beside `peers.json`, written `0600` on Unix.
//! - `read_hub(hub_dir: &Path) -> Result<Option<RememberedHub>>` and
//!   `find_paired_with` / `find_paired` (#529): pick the paired hub (live discovered address
//!   wins over remembered address, never rewriting `hub.json`).
#![cfg(feature = "hub")]

use save_relay::creds::{CredentialStore, FileStore, MemoryStore, Secret};
use save_relay::hub::peers::{forget_peer, pairing_key, peers_path, remember_hub, remember_peer};
use save_relay::{Error, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

/// The app id the tests pair under.
const APP: &str = "save-relay";

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// A fresh root folder per test, removed when the test ends; nothing is shared between tests.
struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-peers-510-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// A hub folder under the root; the functions make it when they write.
    fn dir(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// A file path under the root, for a store's own file.
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(byte: u8) -> [u8; 32] {
    let mut key = [0u8; 32];
    for (i, out) in key.iter_mut().enumerate() {
        *out = byte.wrapping_add(i as u8);
    }
    key
}

fn hex(key: &[u8; 32]) -> String {
    key.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

/// The namespaced account a pairing key is filed under (issue #510): `hub/<app>/<peer>`, so it
/// never collides with the `user@host` accounts of `creds::account`.
fn hub_account(app: &str, name: &str) -> String {
    format!("hub/{app}/{name}")
}

/// A store that answers as a host with no credential store does (keyring's `NoDefaultStore`):
/// every call is a plain `Error::Credentials` that names no key (issue #510).
struct NoStore;

impl CredentialStore for NoStore {
    fn get(&self, _: &str) -> Result<Option<Secret>> {
        Err(Error::Credentials(
            "no credential store is available on this machine".into(),
        ))
    }
    fn set(&self, _: &str, _: &Secret) -> Result<()> {
        Err(Error::Credentials(
            "no credential store is available on this machine".into(),
        ))
    }
    fn delete(&self, _: &str) -> Result<()> {
        Err(Error::Credentials(
            "no credential store is available on this machine".into(),
        ))
    }
    fn kind(&self) -> &'static str {
        "no-store"
    }
}

fn assert_no_key_text(message: &str, secret: &[u8; 32]) {
    assert!(
        !message.contains(&hex(secret)),
        "an error carried the key: {message}"
    );
}

/// No file under `folder` (at any depth) holds the key: not as lowercase or uppercase hex, and
/// not as its raw 32 bytes.
fn assert_no_key_in_folder(folder: &Path, secret: &[u8; 32]) {
    let lower = hex(secret);
    let upper = lower.to_uppercase();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_key_in_folder(&path, secret);
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(&lower) && !text.contains(&upper),
            "{} holds the key as hex",
            path.display()
        );
        assert!(
            !bytes.windows(32).any(|window| window == secret),
            "{} holds the key's bytes",
            path.display()
        );
    }
}

/// `peers.json` holds names only: it parses, and every value in it is one of `names` (no key in
/// any encoding, and no number array that could be one).
fn assert_names_only(hub: &Path, names: &[&str]) {
    fn walk(value: &serde_json::Value, names: &[&str], text: &str) {
        match value {
            serde_json::Value::Array(items) => items.iter().for_each(|v| walk(v, names, text)),
            serde_json::Value::Object(fields) => fields.values().for_each(|v| walk(v, names, text)),
            serde_json::Value::String(found) => {
                assert!(
                    names.contains(&found.as_str()),
                    "not a name: {found:?} in {text}"
                )
            }
            other => panic!("peers.json holds {other} besides names: {text}"),
        }
    }
    let text = fs::read_to_string(peers_path(hub)).unwrap();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    walk(&value, names, &text);
}

fn assert_not_paired(result: Result<impl std::fmt::Debug>) {
    match result {
        Err(Error::Hub(message)) => assert_eq!(message, "this device is not paired"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn remember_read_replace_and_forget_a_peer_over_both_stores() {
    // MemoryStore: the key goes to the store, the name to peers.json.
    let folders = Folders::new();
    let hub = folders.dir("hub-memory");
    let store = MemoryStore::new();
    cycle(&hub, &store);

    // FileStore (the M6 opt-in for a host with no Secret Service): the same over a private
    // file kept outside the hub folder.
    let hub = folders.dir("hub-file");
    let store = FileStore::new(folders.file("login-file.json"));
    cycle(&hub, &store);
}

fn cycle(hub: &Path, store: &dyn CredentialStore) {
    let (first, second) = (key(0x11), key(0x22));
    let account = hub_account(APP, "phone");

    // Remember: the name in peers.json, the key in the store under the namespaced account.
    remember_peer(hub, store, APP, "phone", &first).unwrap();
    let text = fs::read_to_string(peers_path(hub)).unwrap();
    assert!(text.contains("phone"), "{text}");
    assert_names_only(hub, &["phone"]);
    assert_no_key_in_folder(hub, &first);
    assert!(
        !text.contains(&hex(&first)),
        "the key sat in the file: {text}"
    );
    assert!(
        store.get(&account).unwrap().is_some(),
        "no key under {account}"
    );
    assert_eq!(*pairing_key(hub, store, APP, "phone").unwrap(), first);

    // Replace: pairing the same device again drops its old entry and sets the new key.
    remember_peer(hub, store, APP, "phone", &second).unwrap();
    let text = fs::read_to_string(peers_path(hub)).unwrap();
    assert_eq!(
        text.matches("\"phone\"").count(),
        1,
        "the old entry was kept: {text}"
    );
    assert!(!text.contains(&hex(&first)), "{text}");
    assert!(!text.contains(&hex(&second)), "{text}");
    assert_names_only(hub, &["phone"]);
    assert_no_key_in_folder(hub, &second);
    assert_eq!(*pairing_key(hub, store, APP, "phone").unwrap(), second);

    // Forget: the name out of the file, then the key out of the store.
    assert!(forget_peer(hub, store, APP, "phone").unwrap());
    if peers_path(hub).exists() {
        let text = fs::read_to_string(peers_path(hub)).unwrap();
        assert!(!text.contains("phone"), "{text}");
    }
    assert!(store.get(&account).unwrap().is_none());
    assert_not_paired(pairing_key(hub, store, APP, "phone"));
    // Forgetting again changes nothing.
    assert!(!forget_peer(hub, store, APP, "phone").unwrap());
}

#[test]
fn no_key_sits_in_any_file_of_the_hub_folder() {
    // With MemoryStore the key exists only in the store.
    let folders = Folders::new();
    let hub = folders.dir("hub-memory");
    let store = MemoryStore::new();
    let secret = key(0x33);
    remember_peer(&hub, &store, APP, "phone", &secret).unwrap();
    assert_no_key_in_folder(&hub, &secret);

    // With FileStore the key is in the store's file, outside the hub folder; the hub folder
    // still holds no key, and the store's file holds the account.
    let hub = folders.dir("hub-file");
    let store = FileStore::new(folders.file("login-file.json"));
    remember_peer(&hub, &store, APP, "phone", &secret).unwrap();
    assert_no_key_in_folder(&hub, &secret);
    let stored = fs::read_to_string(store.path()).unwrap();
    assert!(stored.contains(&hub_account(APP, "phone")), "{stored}");
    assert!(
        stored.contains(&hex(&secret)),
        "the key is not in the store's file"
    );
}

#[test]
fn a_name_whose_key_is_missing_reads_as_not_paired() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = MemoryStore::new();
    remember_peer(&hub, &store, APP, "phone", &key(0x44)).unwrap();
    // The key is taken out of the store; the name stays in peers.json.
    store.delete(&hub_account(APP, "phone")).unwrap();
    assert_not_paired(pairing_key(&hub, &store, APP, "phone"));

    // A secret that is not 64 lowercase hex digits reads the same way (the 64-hex check on the
    // secret read back, ported from ACNH's read_peers).
    for bad in ["", "zz", &"A".repeat(64), &"0".repeat(63), &"0".repeat(65)] {
        store
            .set(&hub_account(APP, "phone"), &Secret::new(bad))
            .unwrap();
        assert_not_paired(pairing_key(&hub, &store, APP, "phone"));
    }
}

#[test]
fn a_leftover_key_with_no_name_is_replaced_on_the_next_pairing() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = MemoryStore::new();
    // A key left in the store with no name in peers.json: harmless, and replaced when the
    // name pairs again.
    let leftover = key(0x55);
    store
        .set(&hub_account(APP, "phone"), &Secret::new(hex(&leftover)))
        .unwrap();
    assert!(!peers_path(&hub).exists());
    // Harmless: a key with no name does not pair the device.
    assert_not_paired(pairing_key(&hub, &store, APP, "phone"));
    let fresh = key(0x66);
    remember_peer(&hub, &store, APP, "phone", &fresh).unwrap();
    assert_eq!(*pairing_key(&hub, &store, APP, "phone").unwrap(), fresh);
    let text = fs::read_to_string(peers_path(&hub)).unwrap();
    assert!(text.contains("phone"), "{text}");
    assert!(!text.contains(&hex(&leftover)), "{text}");
    assert_names_only(&hub, &["phone"]);
}

#[test]
fn forgetting_a_peer_deletes_its_credential_entry() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = MemoryStore::new();
    remember_peer(&hub, &store, APP, "phone", &key(0x77)).unwrap();
    remember_peer(&hub, &store, APP, "tablet", &key(0x88)).unwrap();
    assert!(forget_peer(&hub, &store, APP, "phone").unwrap());
    assert!(store.get(&hub_account(APP, "phone")).unwrap().is_none());
    // The other peer is untouched, in the file and in the store.
    let text = fs::read_to_string(peers_path(&hub)).unwrap();
    assert!(!text.contains("phone"), "{text}");
    assert!(text.contains("tablet"), "{text}");
    assert!(store.get(&hub_account(APP, "tablet")).unwrap().is_some());
    assert_eq!(
        *pairing_key(&hub, &store, APP, "tablet").unwrap(),
        key(0x88)
    );
}

#[test]
fn a_concurrent_remember_from_two_threads_leaves_a_valid_file_and_matching_keys() {
    const THREADS: u8 = 8;
    let folders = Folders::new();
    // Several rounds, several devices pairing at once: one lock covers the file and the store,
    // so no name and no key is lost.
    for round in 0..10 {
        let hub = folders.dir(&format!("hub-{round}"));
        let store = Arc::new(MemoryStore::new());
        let barrier = Arc::new(Barrier::new(THREADS as usize));
        let handles: Vec<_> = (0..THREADS)
            .map(|n| {
                let (hub, store, barrier) = (hub.clone(), Arc::clone(&store), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    remember_peer(&hub, &*store, APP, &format!("device-{n}"), &key(n * 16))
                        .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let names: Vec<String> = (0..THREADS).map(|n| format!("device-{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_names_only(&hub, &names);
        let text = fs::read_to_string(peers_path(&hub)).unwrap();
        for (n, name) in names.iter().enumerate() {
            assert_eq!(
                text.matches(&format!("\"{name}\"")).count(),
                1,
                "round {round}: {text}"
            );
            assert_eq!(
                *pairing_key(&hub, &*store, APP, name).unwrap(),
                key(n as u8 * 16),
                "round {round}: {name}"
            );
        }
    }

    // The same device remembered by two threads at once: one entry, and a key one of them set.
    for round in 0..10 {
        let hub = folders.dir(&format!("same-{round}"));
        let store = Arc::new(MemoryStore::new());
        let barrier = Arc::new(Barrier::new(2));
        let (third, fourth) = (key(0xbb), key(0xcc));
        let handles: Vec<_> = [third, fourth]
            .into_iter()
            .map(|secret| {
                let (hub, store, barrier) = (hub.clone(), Arc::clone(&store), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    remember_peer(&hub, &*store, APP, "phone", &secret).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_names_only(&hub, &["phone"]);
        let text = fs::read_to_string(peers_path(&hub)).unwrap();
        assert_eq!(text.matches("\"phone\"").count(), 1, "{text}");
        let paired = *pairing_key(&hub, &*store, APP, "phone").unwrap();
        assert!(
            paired == third || paired == fourth,
            "a key neither thread set"
        );
    }
}

#[test]
fn a_store_without_a_credential_store_gives_a_credentials_error_without_the_key() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = NoStore;
    let secret = key(0xdd);

    // Remembering: the key is not set, so no names file is written either, and the error is
    // the store's own, without the key.
    match remember_peer(&hub, &store, APP, "phone", &secret) {
        Err(Error::Credentials(message)) => assert_no_key_text(&message, &secret),
        other => panic!("{other:?}"),
    }
    assert!(!peers_path(&hub).exists());

    // A name already in the file reads through the failing store the same way.
    let working = MemoryStore::new();
    remember_peer(&hub, &working, APP, "phone", &secret).unwrap();
    match pairing_key(&hub, &store, APP, "phone") {
        Err(Error::Credentials(message)) => assert_no_key_text(&message, &secret),
        other => panic!("{other:?}"),
    }

    // Forgetting removes the name first, then deletes the key: the delete fails, the name is
    // already gone, and the error carries no key.
    match forget_peer(&hub, &store, APP, "phone") {
        Err(Error::Credentials(message)) => assert_no_key_text(&message, &secret),
        other => panic!("{other:?}"),
    }
    let text = fs::read_to_string(peers_path(&hub)).unwrap();
    assert!(!text.contains("phone"), "{text}");
}

#[test]
fn an_app_id_or_peer_name_that_could_leave_the_folder_is_refused() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = MemoryStore::new();
    let bad = [
        "/",
        "\\",
        "..",
        "a/b",
        "a\\b",
        "../escape",
        "x/..",
        "a\0b",
        "\0name",
    ];
    for value in bad {
        assert!(
            remember_peer(&hub, &store, value, "phone", &key(1)).is_err(),
            "app id {value:?} was accepted"
        );
        assert!(
            remember_peer(&hub, &store, APP, value, &key(2)).is_err(),
            "peer name {value:?} was accepted"
        );
        assert!(
            forget_peer(&hub, &store, value, "phone").is_err(),
            "app id {value:?} was accepted"
        );
        assert!(
            forget_peer(&hub, &store, APP, value).is_err(),
            "peer name {value:?} was accepted"
        );
        assert!(
            pairing_key(&hub, &store, APP, value).is_err(),
            "peer name {value:?} was accepted"
        );
        assert!(
            pairing_key(&hub, &store, value, "phone").is_err(),
            "app id {value:?} was accepted"
        );
    }
    // Nothing was written: no names file and no key under any of those names.
    assert!(!peers_path(&hub).exists());
    assert!(store.get(&hub_account(APP, "phone")).unwrap().is_none());
}

#[test]
fn hub_json_holds_the_remembered_hub_name_and_address() {
    let folders = Folders::new();
    let hub = folders.dir("hub");
    let store = MemoryStore::new();
    remember_peer(&hub, &store, APP, "phone", &key(0xee)).unwrap();
    remember_hub(&hub, "studio", "192.168.1.20:8420").unwrap();

    // hub.json sits beside peers.json in the app's hub folder.
    assert!(peers_path(&hub).exists());
    let path = hub.join("hub.json");
    assert!(path.exists(), "no hub.json beside peers.json");
    let text = fs::read_to_string(&path).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap();
    assert!(text.contains("studio"), "{text}");
    assert!(text.contains("192.168.1.20:8420"), "{text}");

    // The last address is the one kept.
    remember_hub(&hub, "studio", "192.168.1.30:9000").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap();
    assert!(text.contains("studio"), "{text}");
    assert!(text.contains("192.168.1.30:9000"), "{text}");
    assert!(
        !text.contains("192.168.1.20"),
        "the old address was kept: {text}"
    );
    // The remembered hub sits beside the names and never touches them.
    assert_names_only(&hub, &["phone"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "hub.json is not private");
    }
}

#[test]
fn the_code_map_row_names_remember_peer_and_hub_json() {
    let map = include_str!("../docs/code-map.md");
    let row = map
        .lines()
        .find(|line| line.starts_with("| `src/hub.rs`"))
        .expect("the code map has the hub row");
    for name in [
        "remember_peer",
        "pairing_key",
        "forget_peer",
        "remember_hub",
        "hub.json",
    ] {
        assert!(row.contains(name), "the hub row does not name {name}");
    }
}

mod paired_hub_tests {
    use super::*;
    use save_relay::gamefiles::HostOs;
    use save_relay::hub::discover::Found;
    use save_relay::hub::peers::{
        find_paired, find_paired_with, read_hub, read_paired_state, PairedChoice, PairedState,
        RememberedHub, HUB_FILE,
    };

    fn found_hub(name: &str, ip: &str, port: u16, targets: &[HostOs]) -> Found {
        Found {
            hub: name.into(),
            addr: ip.parse().unwrap(),
            port,
            targets: targets.to_vec(),
        }
    }

    #[test]
    fn discovered_paired_hub_wins_over_remembered_address_without_rewriting_hub_json() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x10)).unwrap();
        remember_hub(&hub, "studio", "192.168.1.10:8420").unwrap();
        let hub_json_before = fs::read(hub.join(HUB_FILE)).unwrap();

        let choice = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|ms| {
            assert_eq!(ms, 500);
            Ok(vec![found_hub(
                "studio",
                "192.168.1.99",
                9000,
                &[HostOs::Linux, HostOs::Android],
            )])
        })
        .unwrap();

        assert_eq!(
            choice,
            PairedChoice {
                hub_name: "studio".into(),
                hub_address: "192.168.1.99:9000".parse().unwrap(),
                peers: vec!["studio".into()],
            }
        );
        // Discovery must never rewrite hub.json on disk.
        assert_eq!(fs::read(hub.join(HUB_FILE)).unwrap(), hub_json_before);
        assert_eq!(
            read_hub(&hub).unwrap(),
            Some(RememberedHub {
                name: "studio".into(),
                address: "192.168.1.10:8420".into(),
            })
        );
    }

    #[test]
    fn unpaired_discovered_hub_is_ignored() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x11)).unwrap();

        let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "stranger",
                "192.168.1.50",
                8420,
                &[HostOs::Linux],
            )])
        })
        .unwrap_err();
        assert_eq!(err, Error::Hub("No paired hub found".into()));
        assert_eq!(err.code(), "hub");
    }

    #[test]
    fn nothing_discovered_uses_the_remembered_address() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x12)).unwrap();
        remember_hub(&hub, "studio", "192.168.1.10:8420").unwrap();

        let expected = PairedChoice {
            hub_name: "studio".into(),
            hub_address: "192.168.1.10:8420".parse().unwrap(),
            peers: vec!["studio".into()],
        };

        let empty =
            find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| Ok(Vec::new())).unwrap();
        assert_eq!(empty, expected);

        // Even when mDNS returns an error, fallback to a valid remembered hub succeeds.
        let mdns_err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Err(Error::Hub("mDNS unavailable".into()))
        })
        .unwrap();
        assert_eq!(mdns_err, expected);

        // `find_paired` with wait_ms = 0 performs zero mDNS wait and falls back to remembered.
        let zero_wait = find_paired(&hub, &store, APP, HostOs::Linux, 0).unwrap();
        assert_eq!(zero_wait, expected);
    }

    #[test]
    fn discovered_hub_serving_another_os_is_ignored() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x13)).unwrap();

        let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "studio",
                "192.168.1.50",
                8420,
                &[HostOs::Macos, HostOs::Ios],
            )])
        })
        .unwrap_err();
        assert_eq!(err, Error::Hub("No paired hub found".into()));

        // With a remembered address present, wrong-OS discovery falls back to remembered.
        remember_hub(&hub, "studio", "192.168.1.10:8420").unwrap();
        let choice = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "studio",
                "192.168.1.50",
                8420,
                &[HostOs::Macos],
            )])
        })
        .unwrap();
        assert_eq!(
            choice.hub_address,
            "192.168.1.10:8420".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    #[test]
    fn remembered_address_is_ignored_when_its_hub_is_no_longer_a_peer() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x14)).unwrap();
        remember_hub(&hub, "studio", "192.168.1.10:8420").unwrap();

        assert!(forget_peer(&hub, &store, APP, "studio").unwrap());
        // hub.json still holds the forgotten name, but `studio` is no longer in peers.json.
        assert!(read_hub(&hub).unwrap().is_some());
        assert_eq!(
            read_paired_state(&hub, &store, APP).unwrap(),
            PairedState {
                hub: None,
                peers: Vec::new(),
            }
        );

        let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| Ok(Vec::new()))
            .unwrap_err();
        assert_eq!(err, Error::Hub("No paired hub found".into()));
    }

    #[test]
    fn with_a_hub_chosen_a_discovered_hub_of_another_paired_name_is_ignored() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x15)).unwrap();
        remember_peer(&hub, &store, APP, "laptop", &key(0x16)).unwrap();
        remember_hub(&hub, "studio", "192.168.1.10:8420").unwrap();

        let choice = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "laptop",
                "192.168.1.77",
                8420,
                &[HostOs::Linux],
            )])
        })
        .unwrap();
        assert_eq!(choice.hub_name, "studio");
        assert_eq!(choice.hub_address, "192.168.1.10:8420".parse().unwrap());
        assert_eq!(choice.peers, vec!["studio", "laptop"]);

        // Even when the chosen hub's remembered address is unusable, another paired hub name does
        // not hijack the chosen hub.
        remember_hub(&hub, "studio", "").unwrap();
        let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "laptop",
                "192.168.1.77",
                8420,
                &[HostOs::Linux],
            )])
        })
        .unwrap_err();
        assert_eq!(err, Error::Hub("No paired hub found".into()));
    }

    #[test]
    fn nothing_paired_and_nothing_discovered_returns_no_paired_hub_found() {
        let folders = Folders::new();
        let hub = folders.dir("empty-hub");
        let store = MemoryStore::new();

        assert_eq!(read_hub(&hub).unwrap(), None);
        let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| Ok(Vec::new()))
            .unwrap_err();
        assert_eq!(err, Error::Hub("No paired hub found".into()));
        assert_eq!(err.code(), "hub");

        // Non-home-network or zero-port addresses are refused for both discovered and remembered.
        remember_peer(&hub, &store, APP, "studio", &key(0x17)).unwrap();
        for bad_addr in ["8.8.8.8:8420", "0.0.0.0:8420", "192.168.1.10:0"] {
            remember_hub(&hub, "studio", bad_addr).unwrap();
            let err = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
                Ok(vec![
                    found_hub("studio", "8.8.8.8", 8420, &[HostOs::Linux]),
                    found_hub("studio", "192.168.1.10", 0, &[HostOs::Linux]),
                ])
            })
            .unwrap_err();
            assert_eq!(err, Error::Hub("No paired hub found".into()), "{bad_addr}");
        }

        // Corrupt hub.json returns Error::Hub without echoing its contents.
        fs::write(hub.join(HUB_FILE), b"{not-json-secret-value").unwrap();
        let corrupt = read_hub(&hub).unwrap_err();
        assert_eq!(corrupt.code(), "hub");
        assert!(!corrupt.to_string().contains("secret-value"));
    }

    #[test]
    fn lan_address_is_preferred_over_tailnet_when_both_are_discovered() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x18)).unwrap();

        // Tailnet 100.80.1.2 sorts before 192.168.1.20 numerically, yet LAN wins; when LAN is
        // absent, tailnet is accepted as fallback.
        let both = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![
                found_hub("studio", "100.80.1.2", 8420, &[HostOs::Linux]),
                found_hub("studio", "192.168.1.20", 8420, &[HostOs::Linux]),
            ])
        })
        .unwrap();
        assert_eq!(both.hub_address, "192.168.1.20:8420".parse().unwrap());

        let tailnet_only = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "studio",
                "100.80.1.2",
                8420,
                &[HostOs::Linux],
            )])
        })
        .unwrap();
        assert_eq!(tailnet_only.hub_address, "100.80.1.2:8420".parse().unwrap());
    }

    #[test]
    fn canonical_peer_casing_from_peers_json_is_returned_so_find_peer_succeeds() {
        let folders = Folders::new();
        let hub = folders.dir("hub");
        let store = MemoryStore::new();
        remember_peer(&hub, &store, APP, "studio", &key(0x21)).unwrap();
        remember_hub(&hub, "STUDIO", "192.168.1.50:8420").unwrap();

        let state = read_paired_state(&hub, &store, APP).unwrap();
        assert_eq!(
            state.hub,
            Some(("studio".into(), "192.168.1.50:8420".parse().unwrap()))
        );

        // Discovered mDNS hub with differing ASCII case still resolves to `"studio"` in peers.json.
        let discovered = find_paired_with(&hub, &store, APP, HostOs::Linux, 500, &|_| {
            Ok(vec![found_hub(
                "Studio",
                "192.168.1.77",
                8420,
                &[HostOs::Linux],
            )])
        })
        .unwrap();
        assert_eq!(discovered.hub_name, "studio");
        assert!(
            save_relay::hub::peers::find_peer(&hub, &store, APP, &discovered.hub_name)
                .unwrap()
                .is_some()
        );

        // Fallback to hub.json with differing ASCII case also resolves to `"studio"`.
        let fallback =
            find_paired_with(&hub, &store, APP, HostOs::Linux, 0, &|_| Ok(vec![])).unwrap();
        assert_eq!(fallback.hub_name, "studio");
        assert!(
            save_relay::hub::peers::find_peer(&hub, &store, APP, &fallback.hub_name)
                .unwrap()
                .is_some()
        );
    }
}
