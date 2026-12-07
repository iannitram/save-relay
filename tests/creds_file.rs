//! The private login file and the one-time move out of an older store (issue #342; ported from
//! ACNH-Universal's `crates/core/tests/relay_file_store.rs`, its #431). Temp folders only, and
//! `MemoryStore` in place of the keychain.

use save_relay::creds::{CredentialStore, FileStore, MemoryStore, MigratingStore, Secret};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// A fresh folder for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "save-relay-creds-file-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join("logins.json")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn secret(value: &str) -> Secret {
    Secret::new(value)
}

fn text(store: &dyn CredentialStore, account: &str) -> Option<String> {
    store
        .get(account)
        .unwrap()
        .map(|secret| secret.expose().to_owned())
}

#[test]
fn set_then_get_two_accounts_and_overwrite() {
    let dir = Scratch::new("two");
    let store = FileStore::new(dir.file());
    store.set("me@cloud.test", &secret("one")).unwrap();
    store.set("you@cloud.test", &secret("two")).unwrap();
    assert_eq!(text(&store, "me@cloud.test").as_deref(), Some("one"));
    assert_eq!(text(&store, "you@cloud.test").as_deref(), Some("two"));
    store.set("me@cloud.test", &secret("one-again")).unwrap();
    assert_eq!(text(&store, "me@cloud.test").as_deref(), Some("one-again"));
    assert_eq!(text(&store, "you@cloud.test").as_deref(), Some("two"));
    assert_eq!(text(&store, "nobody@cloud.test"), None);
    assert_eq!(store.kind(), "file");
}

#[test]
fn a_new_store_sees_what_another_wrote() {
    let dir = Scratch::new("reopen");
    FileStore::new(dir.file())
        .set("me@cloud.test", &secret("kept"))
        .unwrap();
    assert_eq!(
        text(&FileStore::new(dir.file()), "me@cloud.test").as_deref(),
        Some("kept")
    );
}

#[test]
fn delete_one_keeps_the_file_and_deleting_the_last_removes_it() {
    let dir = Scratch::new("delete");
    let file = dir.file();
    let store = FileStore::new(&file);
    store.set("me@cloud.test", &secret("one")).unwrap();
    store.set("you@cloud.test", &secret("two")).unwrap();
    store.delete("me@cloud.test").unwrap();
    assert!(file.is_file());
    assert_eq!(text(&store, "me@cloud.test"), None);
    assert_eq!(text(&store, "you@cloud.test").as_deref(), Some("two"));
    store.delete("you@cloud.test").unwrap();
    assert!(!file.exists());
}

#[test]
fn deleting_a_missing_account_or_file_is_ok() {
    let dir = Scratch::new("missing");
    let store = FileStore::new(dir.file());
    store.delete("missing@cloud.test").unwrap();
    store.set("me@cloud.test", &secret("one")).unwrap();
    store.delete("missing@cloud.test").unwrap();
    assert_eq!(text(&store, "missing@cloud.test"), None);
    assert_eq!(text(&store, "me@cloud.test").as_deref(), Some("one"));
}

#[test]
fn get_on_a_missing_file_is_none_and_writes_nothing() {
    let dir = Scratch::new("none");
    let store = FileStore::new(dir.file());
    assert_eq!(text(&store, "me@cloud.test"), None);
    assert!(!dir.file().exists());
}

#[test]
fn a_missing_folder_is_made() {
    let dir = Scratch::new("folder");
    let file = dir.0.join("nested").join("app").join("logins.json");
    let store = FileStore::new(&file);
    store.set("me@cloud.test", &secret("one")).unwrap();
    assert!(file.is_file());
}

#[test]
fn an_unreadable_file_is_an_error_without_its_bytes() {
    let dir = Scratch::new("corrupt");
    let file = dir.file();
    std::fs::write(&file, "this is not json: secret-bytes-9f3a").unwrap();
    let store = FileStore::new(&file);
    for error in [
        store.get("me@cloud.test").unwrap_err(),
        store.set("me@cloud.test", &secret("x")).unwrap_err(),
    ] {
        assert!(!error.to_string().contains("secret-bytes-9f3a"));
        assert!(!format!("{error:?}").contains("secret-bytes-9f3a"));
    }
    // The bad file is left as it was, not replaced by a store with one login in it.
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "this is not json: secret-bytes-9f3a"
    );
}

#[test]
fn debug_shows_no_secret() {
    let dir = Scratch::new("debug");
    let store = FileStore::new(dir.file());
    store
        .set("me@cloud.test", &secret("hunter2-debug"))
        .unwrap();
    assert!(!format!("{store:?}").contains("hunter2-debug"));
    let both = MigratingStore::new(FileStore::new(dir.file()), MemoryStore::new());
    assert!(!format!("{both:?}").contains("hunter2-debug"));
}

#[cfg(unix)]
#[test]
fn the_file_is_0600_and_a_made_folder_0700() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("modes");
    let folder = dir.0.join("app");
    let file = folder.join("logins.json");
    FileStore::new(&file)
        .set("me@cloud.test", &secret("one"))
        .unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&folder), 0o700);
}

#[cfg(unix)]
#[test]
fn a_looser_file_is_tightened_to_0600_by_set() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Scratch::new("tighten");
    let file = dir.file();
    std::fs::write(&file, "{}").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    FileStore::new(&file)
        .set("me@cloud.test", &secret("one"))
        .unwrap();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// A `MemoryStore` the test can still read after it moves into the `MigratingStore`.
#[derive(Clone, Default)]
struct Shared(Arc<MemoryStore>);

impl CredentialStore for Shared {
    fn get(&self, account: &str) -> save_relay::Result<Option<Secret>> {
        self.0.get(account)
    }
    fn set(&self, account: &str, secret: &Secret) -> save_relay::Result<()> {
        self.0.set(account, secret)
    }
    fn delete(&self, account: &str) -> save_relay::Result<()> {
        self.0.delete(account)
    }
    fn kind(&self) -> &'static str {
        self.0.kind()
    }
}

#[test]
fn a_login_only_in_the_older_store_moves_to_the_file() {
    let dir = Scratch::new("move");
    let older = Shared::default();
    older
        .set("me@cloud.test", &secret("from-keychain"))
        .unwrap();
    let store = MigratingStore::new(FileStore::new(dir.file()), older.clone());
    assert_eq!(
        text(&store, "me@cloud.test").as_deref(),
        Some("from-keychain")
    );
    assert_eq!(
        text(&FileStore::new(dir.file()), "me@cloud.test").as_deref(),
        Some("from-keychain")
    );
    assert!(older.get("me@cloud.test").unwrap().is_none());
    assert_eq!(store.kind(), "file");
}

#[test]
fn a_login_in_neither_store_is_none_and_writes_nothing() {
    let dir = Scratch::new("neither");
    let store = MigratingStore::new(FileStore::new(dir.file()), Shared::default());
    assert_eq!(text(&store, "me@cloud.test"), None);
    assert!(!dir.file().exists());
}

/// Counts every call, holds nothing, and fails deletes when asked to.
#[derive(Clone, Default)]
struct Counting {
    calls: Arc<AtomicUsize>,
    fail_delete: bool,
    held: Option<&'static str>,
}

impl CredentialStore for Counting {
    fn get(&self, _: &str) -> save_relay::Result<Option<Secret>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.held.map(Secret::new))
    }
    fn set(&self, _: &str, _: &Secret) -> save_relay::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn delete(&self, _: &str) -> save_relay::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_delete {
            Err(save_relay::Error::Credentials("locked".into()))
        } else {
            Ok(())
        }
    }
    fn kind(&self) -> &'static str {
        "counting"
    }
}

#[test]
fn a_login_in_the_file_never_touches_the_older_store() {
    let dir = Scratch::new("file-first");
    FileStore::new(dir.file())
        .set("me@cloud.test", &secret("from-file"))
        .unwrap();
    let counting = Counting::default();
    let store = MigratingStore::new(FileStore::new(dir.file()), counting.clone());
    assert_eq!(text(&store, "me@cloud.test").as_deref(), Some("from-file"));
    store.set("me@cloud.test", &secret("newer")).unwrap();
    assert_eq!(counting.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_failed_delete_in_the_older_store_still_returns_the_moved_login() {
    let dir = Scratch::new("delete-fails");
    let older = Counting {
        fail_delete: true,
        held: Some("from-keychain"),
        ..Counting::default()
    };
    let store = MigratingStore::new(FileStore::new(dir.file()), older);
    assert_eq!(
        text(&store, "me@cloud.test").as_deref(),
        Some("from-keychain")
    );
    assert_eq!(
        text(&FileStore::new(dir.file()), "me@cloud.test").as_deref(),
        Some("from-keychain")
    );
    // ...and a delete still empties the file.
    store.delete("me@cloud.test").unwrap();
    assert!(!dir.file().exists());
}

#[test]
fn migrating_delete_removes_both_copies() {
    let dir = Scratch::new("delete-both");
    let file = FileStore::new(dir.file());
    file.set("me@cloud.test", &secret("file-copy")).unwrap();
    let older = Shared::default();
    older
        .set("me@cloud.test", &secret("keychain-copy"))
        .unwrap();
    let store = MigratingStore::new(file, older.clone());
    store.delete("me@cloud.test").unwrap();
    assert_eq!(text(&FileStore::new(dir.file()), "me@cloud.test"), None);
    assert!(older.get("me@cloud.test").unwrap().is_none());
}

#[test]
fn migrating_delete_on_an_unreadable_file_keeps_the_older_store() {
    let dir = Scratch::new("delete-corrupt-migrating");
    let file = dir.file();
    std::fs::write(&file, "not json: secret-keep-older").unwrap();
    let older = Shared::default();
    older
        .set("me@cloud.test", &secret("keychain-copy"))
        .unwrap();
    let store = MigratingStore::new(FileStore::new(&file), older.clone());
    let err = store.delete("me@cloud.test").unwrap_err();
    assert!(!err.to_string().contains("secret-keep-older"));
    assert_eq!(
        older.get("me@cloud.test").unwrap().unwrap().expose(),
        "keychain-copy"
    );
}

#[test]
fn secrets_that_need_json_escapes_round_trip_and_the_file_is_plain_json() {
    // K8: reading unescapes each secret itself (not through serde_json's scratch buffer) and
    // writing sizes its buffer once; neither may change what is stored or the file's format.
    let dir = Scratch::new("escapes");
    let store = FileStore::new(dir.file());
    let odd = "p\"a\\s/s\u{1}\n\té✓😀";
    store.set("me@cloud.example.org", &secret(odd)).unwrap();
    store.set("other@x", &secret("plain-token")).unwrap();
    assert_eq!(text(&store, "me@cloud.example.org").as_deref(), Some(odd));
    let written = std::fs::read(dir.file()).unwrap();
    let mut want = std::collections::BTreeMap::new();
    want.insert("me@cloud.example.org", odd);
    want.insert("other@x", "plain-token");
    assert_eq!(written, serde_json::to_vec(&want).unwrap());

    // A file another writer escaped differently (`\/`, `\u` escapes, spaces) reads the same.
    std::fs::write(
        dir.file(),
        br#" { "a@b" : "1\/\/0g\u0041\ud83d\ude00" , "c@d":"x" } "#,
    )
    .unwrap();
    assert_eq!(text(&store, "a@b").as_deref(), Some("1//0gA😀"));
    assert_eq!(text(&store, "c@d").as_deref(), Some("x"));

    // A value that is not a string is an unreadable file, as before.
    std::fs::write(dir.file(), br#"{"a@b": 7}"#).unwrap();
    let error = store.get("a@b").unwrap_err();
    assert_eq!(error.code(), "credentials");
}
