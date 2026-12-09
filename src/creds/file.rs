//! The logins as one private file, for a host that chooses it over the system's credential store,
//! and the one-time move out of that store.
//!
//! Why: a Mac app signed ad hoc or with a self-signed certificate is a new code identity with
//! every build, and macOS ties a login keychain item to the identity of the program that wrote
//! it, so `KeyringStore` asks for the login password again after each update. A port in that
//! position picks `MigratingStore::new(FileStore::new(<its data folder>/<name>), KeyringStore::new())`.
//! save-relay's own CLI keeps `KeyringStore`. SPEC.md M6 allows a game to opt in to this file
//! (owner ruling 2026-12-05).
//!
//! Ported from ACNH-Universal (MIT, same owner), issue #431:
//! https://github.com/iannitram/ACNH-Universal/commit/1a3bbc63d2b67368767b3b48d889effa012a4577
//! and https://github.com/iannitram/ACNH-Universal/commit/c56e4a80e99c6474d41fcd0ef3280f2517f27f7b
//! (`crates/core/src/relay/file_store.rs`). Here the atomic write is `craft_atomic`'s, and the
//! file is made `0600` even when an older, looser file was there before.
//!
//! The file is a JSON object `{ "<account>": "<secret>", ... }`. Every change replaces it
//! atomically (a private temp file beside it, synced, renamed over it), so a crash leaves the old
//! file or the new one, never half a secret. A folder it has to make is `0700` on Unix. A file
//! that does not read is an error that never carries its bytes.

use super::{json_str, read_whole, to_json, CredentialStore, Secret};
use crate::error::{Error, Result};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use zeroize::Zeroize;

/// One change at a time within the process (a sign-in on one thread, a push on another).
static FILE_STORE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    FILE_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// An error from what failed only: never the file's bytes or a secret.
fn store_error(what: &str) -> Error {
    Error::Credentials(format!("the login file {what}"))
}

/// The file's logins in memory. Every secret in it is wiped when it is dropped (K8).
struct Logins(BTreeMap<String, String>);

impl Drop for Logins {
    fn drop(&mut self) {
        for secret in self.0.values_mut() {
            secret.zeroize();
        }
    }
}

/// The logins in one private file. `Debug` shows the path only.
pub struct FileStore {
    path: PathBuf,
}

impl fmt::Debug for FileStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileStore")
            .field("path", &self.path)
            .finish()
    }
}

impl FileStore {
    /// The store at `path`, a file in a folder only this user reads (on a Mac, under
    /// `~/Library/Application Support/<app>`). Nothing is read or written until it is used.
    pub fn new(path: impl Into<PathBuf>) -> FileStore {
        FileStore { path: path.into() }
    }

    /// The file this store reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's logins. Every copy of a secret on the way is wiped (K8): the file is read into
    /// one buffer of its size, and each secret is unescaped from that buffer straight into its
    /// own exact-size string (`json_str`), never through serde_json's scratch buffer.
    fn load(&self) -> Result<Logins> {
        let Some(bytes) = read_whole(&self.path).map_err(|_| store_error("cannot be read"))? else {
            return Ok(Logins(BTreeMap::new()));
        };
        let raw: BTreeMap<String, &RawValue> =
            serde_json::from_slice(&bytes).map_err(|_| store_error("does not read"))?;
        let mut all = Logins(BTreeMap::new());
        for (account, value) in raw {
            let mut secret = json_str(value).ok_or_else(|| store_error("does not read"))?;
            all.0.insert(account, std::mem::take(&mut *secret));
        }
        Ok(all)
    }

    fn save(&self, all: &Logins) -> Result<()> {
        let parent = match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        create_private_dir(parent)?;
        tighten_existing(&self.path)?;
        // One buffer of the exact length, wiped on drop: `to_vec` would grow it and free each
        // smaller copy of the secrets unwiped (K8).
        let bytes = to_json(&all.0).map_err(|_| store_error("cannot be written"))?;
        craft_atomic::WriteOptions::default()
            .with_new_file_permissions(craft_atomic::NewFilePermissions::Private)
            .atomic_write(&self.path, &bytes)
            .map_err(|_| store_error("cannot be written"))?;
        make_private(&self.path)
    }

    /// Keep only `accounts`, for "turn off save sync" over a file whose delete left something:
    /// the game-files account stays. A removed secret is wiped (K8) before it drops, and a file
    /// left empty is removed, as `delete` does. A file that does not read is an error here,
    /// for the caller to remove (`FileStore::remove`).
    pub fn retain(&self, accounts: &[&str]) -> Result<()> {
        let _one = lock();
        let mut all = self.load()?;
        let before = all.0.len();
        all.0.retain(|account, secret| {
            if accounts.contains(&account.as_str()) {
                true
            } else {
                secret.zeroize();
                false
            }
        });
        if all.0.len() == before {
            return Ok(());
        }
        if all.0.is_empty() {
            match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(store_error("cannot be removed")),
            }
        } else {
            self.save(&all)
        }
    }

    /// Remove the whole file (every secret in it); a missing file is fine. "Turn off save sync"
    /// uses this when the file does not read, because a damaged file serves neither save sync
    /// nor the game installs.
    pub fn remove(&self) -> Result<()> {
        let _one = lock();
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(store_error("cannot be removed")),
        }
    }
}

/// Strip group, other, execute, and special bits on an existing file before `craft_atomic`
/// reads its mode, so `craft_atomic` never copies a looser mode onto the staging file carrying
/// secrets. Owner read/write bits are kept so a read-only file (`0400`) is still refused.
#[cfg(unix)]
fn tighten_existing(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o7777;
            let private = mode & 0o600;
            if mode != private {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(private))
                    .map_err(|_| store_error("cannot be made private"))?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(store_error("cannot be made private")),
    }
}

#[cfg(not(unix))]
fn tighten_existing(_path: &Path) -> Result<()> {
    Ok(())
}

/// `0600` on Unix. `craft_atomic` keeps an existing file's mode, so a file left looser by
/// something else is tightened here.
#[cfg(unix)]
fn make_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| store_error("cannot be made private"))
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> Result<()> {
    Ok(())
}

/// Make `dir` if it is missing, `0700` on Unix. An existing folder is left as it is.
fn create_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|_| store_error("folder cannot be made"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| store_error("folder cannot be made"))?;
    }
    Ok(())
}

impl CredentialStore for FileStore {
    fn get(&self, account: &str) -> Result<Option<Secret>> {
        let _one = lock();
        let mut all = self.load()?;
        Ok(all.0.remove(account).map(Secret::new))
    }

    fn set(&self, account: &str, secret: &Secret) -> Result<()> {
        let _one = lock();
        let mut all = self.load()?;
        if let Some(mut old) = all.0.insert(account.to_owned(), secret.expose().to_owned()) {
            old.zeroize();
        }
        self.save(&all)
    }

    /// Removing the last login removes the file.
    fn delete(&self, account: &str) -> Result<()> {
        let _one = lock();
        let mut all = self.load()?;
        match all.0.remove(account) {
            Some(mut old) => old.zeroize(),
            None => return Ok(()),
        }
        if all.0.is_empty() {
            match std::fs::remove_file(&self.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(store_error("cannot be removed")),
            }
        } else {
            self.save(&all)
        }
    }

    fn kind(&self) -> &'static str {
        "file"
    }

    fn retain(&self, accounts: &[&str]) -> Result<()> {
        FileStore::retain(self, accounts)
    }

    fn remove_file(&self) -> Result<()> {
        FileStore::remove(self)
    }
}

/// A `FileStore` over an older store (usually `KeyringStore`). A read looks in the file first; a
/// login found only in the older store is copied into the file and then deleted there (best
/// effort; on a Mac that read is the last keychain prompt). Writes go to the file only; a delete
/// goes to both, and a failure in the older store is ignored. `kind()` is `"file"`.
pub struct MigratingStore<K: CredentialStore> {
    file: FileStore,
    older: K,
}

impl<K: CredentialStore> MigratingStore<K> {
    pub fn new(file: FileStore, older: K) -> MigratingStore<K> {
        MigratingStore { file, older }
    }
}

impl<K: CredentialStore> fmt::Debug for MigratingStore<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigratingStore")
            .field("file", &self.file)
            .field("older", &self.older.kind())
            .finish()
    }
}

impl<K: CredentialStore> CredentialStore for MigratingStore<K> {
    fn get(&self, account: &str) -> Result<Option<Secret>> {
        if let Some(secret) = self.file.get(account)? {
            return Ok(Some(secret));
        }
        let Some(secret) = self.older.get(account)? else {
            return Ok(None);
        };
        self.file.set(account, &secret)?;
        // Best effort: the login is in the file now, and the file is read first.
        let _ = self.older.delete(account);
        Ok(Some(secret))
    }

    fn set(&self, account: &str, secret: &Secret) -> Result<()> {
        self.file.set(account, secret)
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.file.delete(account)?;
        let _ = self.older.delete(account);
        Ok(())
    }

    fn retain(&self, accounts: &[&str]) -> Result<()> {
        self.file.retain(accounts)
    }

    fn remove_file(&self) -> Result<()> {
        self.file.remove_file()
    }

    fn kind(&self) -> &'static str {
        "file"
    }
}
