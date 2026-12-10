// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub.rs (`Peer`,
// `read_peers`, `remove_peer`, `write_peers`, `pairing_key`), whose peers-file handling came
// from iannitram/totk-universal at 80148e16. Also adapted from iannitram/ACNH-Universal at
// d088071a (the hub files there are identical to 5d403cb8): crates/core/src/hub/pair.rs
// 387-400 (`remember`, as `remember_peer`), crates/core/src/hub.rs 427-434 and 479-496 (the
// hex check and `pairing_key`), and crates/runtime/src/hub_android.rs 43-56
// (`save_hub_config`, the remembered hub's idea only, as `remember_hub`). See NOTICE. Changes
// here: the file lives in a folder the app names (`peers_path`), not ACNH's own config folder;
// it is written private (`0600`) and its bytes, and every key, are wiped from memory once used
// (K8); `add_peer` is new; since #510 a pairing key sits in the credential store
// (`remember_peer`, `pairing_key`, `forget_peer`) and `peers.json` holds names only.
//! The devices this one has paired with, kept in `peers.json` in the app's hub folder. The
//! older `Peer` records (the name and the 32-byte key both sides derived when they paired, in
//! the file) are what `add_peer` and the pairing exchange still use. Since #510 a pairing key
//! never sits in a plain file on the newer path: `remember_peer` files it in the credential
//! store under `hub/<app>/<peer>` and `peers.json` holds names only, read back with
//! `pairing_key` and removed with `forget_peer`. The hub this device remembers (name and last
//! address) is a small `hub.json` beside `peers.json` (`remember_hub`).

use crate::creds::{hub_account, json_str, read_whole, to_json, CredentialStore, Secret};
use crate::error::{Error, Result};
use serde_json::value::RawValue;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// The file name in the app's hub folder.
pub const PEERS_FILE: &str = "peers.json";

/// The file name of the remembered hub, beside `PEERS_FILE` (#510).
pub const HUB_FILE: &str = "hub.json";

/// A device paired with this one.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Peer {
    /// The name the other side gave when it paired.
    pub device: String,
    /// Lowercase hex of the 32-byte key both sides derived at pairing. Wiped when dropped.
    pub key_hex: String,
}

impl Peer {
    /// A peer with this `device` name and `key`.
    pub fn new(device: &str, key: &[u8; 32]) -> Peer {
        Peer {
            device: device.to_string(),
            key_hex: key_to_hex(key),
        }
    }

    /// The pairing key. A record whose key is not 64 lowercase hex digits is `Error::Hub`
    /// ("this device is not paired"), naming nothing of the key.
    pub fn key(&self) -> Result<Zeroizing<[u8; 32]>> {
        key_from_hex(&self.key_hex).ok_or_else(not_paired)
    }
    /// Overwrite every byte of the key allocation with zeros (what `Drop` does).
    fn wipe(&mut self) {
        self.key_hex.zeroize();
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.wipe();
    }
}

/// A marker the tests check: `Peer` wipes its key when dropped.
impl ZeroizeOnDrop for Peer {}

impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Peer")
            .field("device", &self.device)
            .field("key_hex", &"[redacted]")
            .finish()
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn valid_key_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| HEX.contains(&b))
}

/// The value of one lowercase hex digit (checked by `valid_key_hex` first).
fn digit(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        _ => byte - b'a' + 10,
    }
}

/// `key` as 64 lowercase hex digits, in one exact allocation. It moves into a `Secret`, which
/// wipes it when dropped (K8).
fn key_to_hex(key: &[u8; 32]) -> String {
    let mut text = String::with_capacity(64);
    for byte in key {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    text
}

/// `text` as a 64-digit lowercase hex key: the 32 bytes, or `None` when `text` is not that.
fn key_from_hex(text: &str) -> Option<Zeroizing<[u8; 32]>> {
    if !valid_key_hex(text) {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    for (out, pair) in key.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *out = (digit(pair[0]) << 4) | digit(pair[1]);
    }
    Some(key)
}

/// The error for a device that is not paired: no name, no key, or a key that is not 64 lowercase
/// hex digits. Never carries anything of the key.
fn not_paired() -> Error {
    Error::Hub("this device is not paired".into())
}

/// The app id and the peer name may not carry `/`, `\`, `..` or NUL, so neither can leave the
/// folder it names or file a key under a broken account (`Error::Hub`, naming nothing of the
/// key). Checked by `remember_peer`, `pairing_key` and `forget_peer`.
fn checked(app: &str, name: &str) -> Result<()> {
    let leaves = |value: &str| {
        value.contains('/') || value.contains('\\') || value.contains("..") || value.contains('\0')
    };
    if leaves(app) || leaves(name) {
        return Err(Error::Hub(
            "the app id and the peer name may not hold `/`, `\\`, `..` or NUL".into(),
        ));
    }
    Ok(())
}

/// `peers.json` in `hub_dir`, the folder the app keeps its hub state in.
pub fn peers_path(hub_dir: &Path) -> PathBuf {
    hub_dir.join(PEERS_FILE)
}

/// Every read and write of a peers file goes through this lock, so two pairings in one process
/// cannot lose each other's record and a concurrent read never holds the file open across an
/// atomic replace (Windows).
static PEERS_LOCK: Mutex<()> = Mutex::new(());

fn invalid() -> Error {
    Error::Hub("the paired-devices file is not valid".into())
}

/// The remembered peers in `hub_dir`. No file is no peers. A file that does not parse, or a
/// record whose key is not 64 lowercase hex digits, is `Error::Hub`; an error never carries the
/// file's contents.
pub fn read_peers(hub_dir: &Path) -> Result<Vec<Peer>> {
    let _guard = lock()?;
    read_peers_unlocked(hub_dir)
}

/// Read `peers.json` without acquiring `PEERS_LOCK` (the caller holds it). Every copy of a key on
/// the way is wiped (K8): the file is read into one buffer of its size, and each `key_hex` is
/// unescaped straight from that buffer via `json_str`, never through serde_json's scratch buffer.
fn read_peers_unlocked(hub_dir: &Path) -> Result<Vec<Peer>> {
    #[derive(serde::Deserialize)]
    struct RawPeer<'a> {
        device: String,
        #[serde(borrow)]
        key_hex: &'a RawValue,
    }

    let Some(bytes) = read_whole(&peers_path(hub_dir))? else {
        return Ok(Vec::new());
    };
    let raw: Vec<RawPeer<'_>> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let mut peers = Vec::with_capacity(raw.len());
    for entry in raw {
        let mut key_hex = json_str(entry.key_hex).ok_or_else(invalid)?;
        if !valid_key_hex(&key_hex) {
            return Err(invalid());
        }
        peers.push(Peer {
            device: entry.device,
            key_hex: std::mem::take(&mut *key_hex),
        });
    }
    Ok(peers)
}

/// The peer called `device` in `hub_dir`, if it is remembered.
pub fn find_peer(hub_dir: &Path, device: &str) -> Result<Option<Peer>> {
    Ok(read_peers(hub_dir)?
        .into_iter()
        .find(|peer| peer.device == device))
}

/// Remember `peer`, replacing any record with its device name (a device that pairs again gets
/// its new key). Refuses a peer whose key is not 64 lowercase hex digits (`Error::Hub`) and
/// writes nothing.
pub fn add_peer(hub_dir: &Path, peer: Peer) -> Result<()> {
    if !valid_key_hex(&peer.key_hex) {
        return Err(Error::Hub("the pairing key is not valid".into()));
    }
    let _guard = lock()?;
    let mut peers = read_peers_unlocked(hub_dir)?;
    peers.retain(|known| known.device != peer.device);
    peers.push(peer);
    write_peers(hub_dir, &peers)
}

/// Forget `device`; whether it was remembered.
pub fn remove_peer(hub_dir: &Path, device: &str) -> Result<bool> {
    let _guard = lock()?;
    let mut peers = read_peers_unlocked(hub_dir)?;
    let before = peers.len();
    peers.retain(|peer| peer.device != device);
    if peers.len() == before {
        return Ok(false);
    }
    write_peers(hub_dir, &peers)?;
    Ok(true)
}

/// The peer names in `hub_dir/peers.json` (names only: no key in any encoding). No file is no
/// names. A file that does not parse is `Error::Hub`; an error never carries the file's contents.
fn read_names_unlocked(hub_dir: &Path) -> Result<Vec<String>> {
    let Some(bytes) = read_whole(&peers_path(hub_dir))? else {
        return Ok(Vec::new());
    };
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

/// Write the peer `names` (names only) to `hub_dir/peers.json` in one atomic step, private
/// (`0600` on Unix).
fn write_names(hub_dir: &Path, names: &[String]) -> Result<()> {
    // One buffer of the exact length, wiped on drop (K8).
    let bytes = to_json(names)
        .map_err(|_| Error::Hub("the paired-devices file could not be written".into()))?;
    write_private(&peers_path(hub_dir), &bytes, hub_dir)
}

/// Remember the peer `name` of the app `app` (issue #510, ported from ACNH's `remember`): its
/// 32-byte key goes into `store` under the namespaced account `hub/<app>/<name>` and never into
/// a file, and its name goes into `peers.json`, which holds names only. Pairing the same device
/// again drops its old entry and sets the new key; a leftover key with no name is harmless and is
/// replaced here. One lock covers the names file and the store, and the key is set before the
/// file is written, so a store that fails leaves no names file. The app id and the peer name are
/// checked as in `forget_peer`.
pub fn remember_peer(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    name: &str,
    key: &[u8; 32],
) -> Result<()> {
    checked(app, name)?;
    let account = hub_account(app, name);
    let _guard = lock()?;
    let mut names = read_names_unlocked(hub_dir)?;
    names.retain(|known| known != name);
    names.push(name.to_string());
    store.set(&account, &Secret::new(key_to_hex(key)))?;
    write_names(hub_dir, &names)
}

/// The 32-byte pairing key of the peer `name` of the app `app`, read back through `store` and
/// wiped when dropped. A name whose key is missing, a stored secret that is not 64 lowercase hex
/// digits (the hex check ported from ACNH's `read_peers`), or a key with no name all read as
/// `Error::Hub` ("this device is not paired"), naming nothing of the key.
pub fn pairing_key(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    name: &str,
) -> Result<Zeroizing<[u8; 32]>> {
    checked(app, name)?;
    let _guard = lock()?;
    if !read_names_unlocked(hub_dir)?
        .iter()
        .any(|known| known == name)
    {
        return Err(not_paired());
    }
    let Some(secret) = store.get(&hub_account(app, name))? else {
        return Err(not_paired());
    };
    key_from_hex(secret.expose()).ok_or_else(not_paired)
}

/// Forget the peer `name` of the app `app`: the name comes out of `peers.json` first, then the
/// key out of `store`. Whether the name was remembered. A store that fails leaves the name gone,
/// and its error carries no key.
pub fn forget_peer(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    name: &str,
) -> Result<bool> {
    checked(app, name)?;
    let account = hub_account(app, name);
    let _guard = lock()?;
    let mut names = read_names_unlocked(hub_dir)?;
    let before = names.len();
    names.retain(|known| known != name);
    if names.len() != before {
        write_names(hub_dir, &names)?;
    }
    store.delete(&account)?;
    Ok(names.len() != before)
}

/// The remembered hub in `hub.json` (#510): this device's hub by name and its last address.
#[derive(serde::Serialize)]
struct Hub {
    /// The hub's name.
    name: String,
    /// The hub's last known address.
    address: String,
}

/// Remember the hub this device paired with (the idea of ACNH's `save_hub_config`, which keeps
/// it in its game's launcher.ini): its `name` and its last `address` in `hub.json` beside
/// `peers.json`, written private (`0600` on Unix) in one atomic step. The last address is the one
/// kept.
pub fn remember_hub(hub_dir: &Path, name: &str, address: &str) -> Result<()> {
    let hub = Hub {
        name: name.to_string(),
        address: address.to_string(),
    };
    // One buffer of the exact length, wiped on drop (K8).
    let bytes =
        to_json(&hub).map_err(|_| Error::Hub("the hub record could not be written".into()))?;
    write_private(&hub_dir.join(HUB_FILE), &bytes, hub_dir)
}

fn lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    PEERS_LOCK
        .lock()
        .map_err(|_| Error::Hub("the paired-devices file is busy".into()))
}

/// Write `peers` to `hub_dir/peers.json` in one atomic step, private to this account (`0600` on
/// Unix; the folder `0700` when it is made here).
fn write_peers(hub_dir: &Path, peers: &[Peer]) -> Result<()> {
    // One buffer of the exact length, wiped on drop: `to_vec` would grow it and free each
    // smaller copy of the keys unwiped (K8).
    let bytes = to_json(peers)
        .map_err(|_| Error::Hub("the paired-devices file could not be written".into()))?;
    write_private(&peers_path(hub_dir), &bytes, hub_dir)
}

/// Write `bytes` to `path` (making its folder `dir`, `0700` on Unix when it is made here) in one
/// atomic step, private to this account (`0600` on Unix): a crash leaves the old file or the new
/// one, never half a record.
fn write_private(path: &Path, bytes: &[u8], dir: &Path) -> Result<()> {
    create_private_dir(dir)?;
    tighten_existing(path)?;
    craft_atomic::WriteOptions::default()
        .with_new_file_permissions(craft_atomic::NewFilePermissions::Private)
        .atomic_write(path, bytes)?;
    make_private(path)
}

/// Strip group, other, execute, and special bits on an existing file before `craft_atomic`
/// reads its mode, so `craft_atomic` never copies a looser mode onto the staging file carrying
/// keys. Owner read/write bits are kept so a read-only file (`0400`) is still refused.
#[cfg(unix)]
fn tighten_existing(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o7777;
            let private = mode & 0o600;
            if mode != private {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(private))?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
fn tighten_existing(_path: &Path) -> Result<()> {
    Ok(())
}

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
    builder.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(unix)]
fn make_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn make_private(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "save-relay-hub-peers-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn key(byte: u8) -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, out) in key.iter_mut().enumerate() {
            *out = byte.wrapping_add(i as u8);
        }
        key
    }

    #[test]
    fn no_file_is_no_peers() {
        let dir = folder("none");
        assert!(read_peers(&dir).unwrap().is_empty());
        assert_eq!(find_peer(&dir, "phone").unwrap(), None);
        assert!(!remove_peer(&dir, "phone").unwrap());
    }

    #[test]
    fn peers_are_added_found_replaced_and_removed() {
        let dir = folder("cycle");
        add_peer(&dir, Peer::new("phone", &key(1))).unwrap();
        add_peer(&dir, Peer::new("tablet", &key(2))).unwrap();
        assert_eq!(read_peers(&dir).unwrap().len(), 2);
        let phone = find_peer(&dir, "phone").unwrap().unwrap();
        assert_eq!(*phone.key().unwrap(), key(1));
        // Pairing again replaces the key.
        add_peer(&dir, Peer::new("phone", &key(9))).unwrap();
        let peers = read_peers(&dir).unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(
            *find_peer(&dir, "phone").unwrap().unwrap().key().unwrap(),
            key(9)
        );
        assert!(remove_peer(&dir, "phone").unwrap());
        assert!(!remove_peer(&dir, "phone").unwrap());
        let left = read_peers(&dir).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].device, "tablet");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_round_trips_through_hex() {
        let peer = Peer::new("phone", &key(0xf0));
        assert_eq!(peer.key_hex.len(), 64);
        assert!(peer.key_hex.bytes().all(|b| HEX.contains(&b)));
        assert_eq!(*peer.key().unwrap(), key(0xf0));
        assert_eq!(
            Peer::new("x", &[0xab; 32]).key_hex,
            "ab".repeat(32),
            "lowercase, two digits a byte"
        );
    }

    #[test]
    fn a_bad_key_is_not_paired_and_never_echoed() {
        for bad in [
            "",
            "abc",
            &"g".repeat(64),
            &"AB".repeat(32),
            &"a".repeat(66),
        ] {
            let peer = Peer {
                device: "phone".into(),
                key_hex: bad.to_string(),
            };
            match peer.key() {
                Err(Error::Hub(message)) => {
                    assert_eq!(message, "this device is not paired");
                }
                other => panic!("{bad:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_invalid_file_is_an_error_without_its_contents() {
        let dir = folder("invalid");
        std::fs::create_dir_all(&dir).unwrap();
        let secret = "s3cr3t-key-material";
        for text in [
            format!("not json {secret}"),
            format!(r#"[{{"device":"phone","key_hex":"{secret}"}}]"#),
            format!(r#"[{{"device":"phone","key_hex":"{}"}}]"#, "A".repeat(64)),
        ] {
            std::fs::write(peers_path(&dir), &text).unwrap();
            match read_peers(&dir) {
                Err(Error::Hub(message)) => {
                    assert!(!message.contains(secret), "{message}");
                    assert!(!message.contains("AAAA"), "{message}");
                }
                other => panic!("{other:?}"),
            }
            // A change refuses to rewrite a file it cannot read.
            assert!(add_peer(&dir, Peer::new("tablet", &key(3))).is_err());
            assert!(remove_peer(&dir, "phone").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_hides_the_key() {
        let peer = Peer::new("phone", &[0x5a; 32]);
        let text = format!("{peer:?}");
        assert!(text.contains("phone"));
        assert!(text.contains("[redacted]"));
        assert!(!text.contains("5a5a"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_a_new_folder_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder("private");
        add_peer(&dir, Peer::new("phone", &key(1))).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&peers_path(&dir)), 0o600);
        assert_eq!(mode(&dir), 0o700);
        // A file left looser by something else is tightened on the next write.
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o644)).unwrap();
        add_peer(&dir, Peer::new("tablet", &key(2))).unwrap();
        assert_eq!(mode(&peers_path(&dir)), 0o600);
        // Tightening a read-only file strips group/other without adding owner write.
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o444)).unwrap();
        tighten_existing(&peers_path(&dir)).unwrap();
        assert_eq!(mode(&peers_path(&dir)), 0o400);
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_peer_refuses_an_invalid_key_and_writes_nothing() {
        let dir = folder("bad-add");
        for bad in [
            "",
            "abc",
            &"g".repeat(64),
            &"AB".repeat(32),
            &"a".repeat(66),
        ] {
            let peer = Peer {
                device: "phone".into(),
                key_hex: bad.to_string(),
            };
            match add_peer(&dir, peer) {
                Err(Error::Hub(message)) => {
                    assert!(!message.contains("ABAB"), "{message}");
                    assert!(!message.contains("gggg"), "{message}");
                }
                other => panic!("{bad:?}: {other:?}"),
            }
            assert!(!peers_path(&dir).exists());
            assert!(!dir.exists());
        }
        // An existing valid file is left untouched when an invalid peer is refused.
        add_peer(&dir, Peer::new("phone", &key(1))).unwrap();
        let before = std::fs::read(peers_path(&dir)).unwrap();
        assert!(add_peer(
            &dir,
            Peer {
                device: "tablet".into(),
                key_hex: "AB".repeat(32),
            }
        )
        .is_err());
        assert_eq!(std::fs::read(peers_path(&dir)).unwrap(), before);
        assert_eq!(read_peers(&dir).unwrap(), vec![Peer::new("phone", &key(1))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_json_escaped_key_hex_is_read_correctly() {
        let dir = folder("escaped");
        std::fs::create_dir_all(&dir).unwrap();
        let escaped = format!(r#"\u0061\u0062{}"#, "cd".repeat(31));
        std::fs::write(
            peers_path(&dir),
            format!(r#"[{{"device":"phone","key_hex":"{escaped}"}}]"#),
        )
        .unwrap();
        let peers = read_peers(&dir).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].device, "phone");
        assert_eq!(peers[0].key_hex, format!("ab{}", "cd".repeat(31)));
        let mut expected = [0xcd; 32];
        expected[0] = 0xab;
        assert_eq!(*peers[0].key().unwrap(), expected);
        assert_eq!(
            *find_peer(&dir, "phone").unwrap().unwrap().key().unwrap(),
            expected
        );
        // A non-string key_hex is still rejected without leaking bytes.
        std::fs::write(peers_path(&dir), r#"[{"device":"phone","key_hex":7}]"#).unwrap();
        assert!(matches!(read_peers(&dir), Err(Error::Hub(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_waits_for_a_write_in_progress() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = folder("read-during-write");
        add_peer(&dir, Peer::new("before", &key(1))).unwrap();

        let guard = lock().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let reader_dir = dir.clone();
        let reader = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = read_peers(&reader_dir);
            done_tx.send(result).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "read must wait while PEERS_LOCK is held"
        );
        write_peers(&dir, &[Peer::new("after", &key(2))]).unwrap();
        drop(guard);

        let peers = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(peers, vec![Peer::new("after", &key(2))]);
        reader.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wipes_on_drop<T: ZeroizeOnDrop>() {}

    #[test]
    fn a_peer_key_is_wiped_when_dropped() {
        wipes_on_drop::<Peer>();
        let mut peer = Peer::new("phone", &[0xab; 32]);
        let (pointer, capacity) = (peer.key_hex.as_ptr(), peer.key_hex.capacity());
        assert!(capacity >= 64);
        peer.wipe();
        // SAFETY: the allocation is still owned by `peer` (wiping keeps the capacity), and
        // `zeroize` wrote every byte of it, so all `capacity` bytes are initialised.
        let bytes = unsafe { std::slice::from_raw_parts(pointer, capacity) };
        assert_eq!(peer.key_hex.as_ptr(), pointer, "the same allocation");
        assert!(bytes.iter().all(|&b| b == 0), "{bytes:?}");
        assert_eq!(peer.key_hex, "");
    }

    #[test]
    fn concurrent_add_remove_and_read_keep_every_record_intact() {
        use std::sync::{Arc, Barrier};

        let dir = folder("concurrent");
        for i in 0..4u8 {
            add_peer(&dir, Peer::new(&format!("keep-{i}"), &key(i))).unwrap();
        }
        for i in 0..8u8 {
            add_peer(&dir, Peer::new(&format!("drop-{i}"), &key(10 + i))).unwrap();
        }

        let total_threads = 8 + 8 + 4;
        let barrier = Arc::new(Barrier::new(total_threads));
        let mut handles = Vec::with_capacity(total_threads);

        for i in 0..8u8 {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                add_peer(&dir, Peer::new(&format!("added-{i}"), &key(100 + i))).unwrap();
            }));
        }
        for i in 0..8u8 {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                assert!(remove_peer(&dir, &format!("drop-{i}")).unwrap());
            }));
        }
        for _ in 0..4 {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..20 {
                    let peers = read_peers(&dir).unwrap();
                    assert!(peers.iter().all(|p| p.key().is_ok()));
                    assert!(find_peer(&dir, "keep-0").unwrap().is_some());
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let peers = read_peers(&dir).unwrap();
        assert_eq!(peers.len(), 12);
        for i in 0..4u8 {
            let found = find_peer(&dir, &format!("keep-{i}")).unwrap().unwrap();
            assert_eq!(*found.key().unwrap(), key(i));
        }
        for i in 0..8u8 {
            let found = find_peer(&dir, &format!("added-{i}")).unwrap().unwrap();
            assert_eq!(*found.key().unwrap(), key(100 + i));
            assert!(find_peer(&dir, &format!("drop-{i}")).unwrap().is_none());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
