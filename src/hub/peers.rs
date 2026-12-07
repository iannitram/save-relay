// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub.rs (`Peer`,
// `read_peers`, `remove_peer`, `write_peers`, `pairing_key`), whose peers-file handling came
// from iannitram/totk-universal at 80148e16. See NOTICE. Changes here: the file lives in a
// folder the app names (`peers_path`), not ACNH's own config folder; it is written private
// (`0600`) and its bytes, and every key, are wiped from memory once used (K8); `add_peer` is new.
//! The devices this one has paired with, kept in `peers.json` in the app's hub folder. Each peer
//! is the name the other side gave and the 32-byte key both sides derived when they paired.

use crate::error::{Error, Result};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zeroize::{Zeroize, Zeroizing};

/// The file name in the app's hub folder.
pub const PEERS_FILE: &str = "peers.json";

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
        let mut key_hex = String::with_capacity(64);
        for byte in key {
            key_hex.push(char::from(HEX[usize::from(byte >> 4)]));
            key_hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        Peer {
            device: device.to_string(),
            key_hex,
        }
    }

    /// The pairing key. A record whose key is not 64 lowercase hex digits is `Error::Hub`
    /// ("this device is not paired"), naming nothing of the key.
    pub fn key(&self) -> Result<Zeroizing<[u8; 32]>> {
        let not_paired = || Error::Hub("this device is not paired".into());
        if !valid_key_hex(&self.key_hex) {
            return Err(not_paired());
        }
        let mut key = Zeroizing::new([0u8; 32]);
        for (out, pair) in key
            .iter_mut()
            .zip(self.key_hex.as_bytes().as_chunks::<2>().0)
        {
            *out = (digit(pair[0]) << 4) | digit(pair[1]);
        }
        Ok(key)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.key_hex.zeroize();
    }
}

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

/// `peers.json` in `hub_dir`, the folder the app keeps its hub state in.
pub fn peers_path(hub_dir: &Path) -> PathBuf {
    hub_dir.join(PEERS_FILE)
}

/// Every change to a peers file goes through this lock, so two pairings in one process cannot
/// lose each other's record.
static PEERS_LOCK: Mutex<()> = Mutex::new(());

fn invalid() -> Error {
    Error::Hub("the paired-devices file is not valid".into())
}

/// The remembered peers in `hub_dir`. No file is no peers. A file that does not parse, or a
/// record whose key is not 64 lowercase hex digits, is `Error::Hub`; an error never carries the
/// file's contents.
pub fn read_peers(hub_dir: &Path) -> Result<Vec<Peer>> {
    let mut file = match std::fs::File::open(peers_path(hub_dir)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    // Sized from the file, wiped when dropped, so no copy of the keys is freed unwiped (K8).
    let length = usize::try_from(file.metadata()?.len()).map_err(|_| invalid())?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(length));
    file.read_to_end(&mut bytes)?;
    let peers: Vec<Peer> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if peers.iter().any(|peer| !valid_key_hex(&peer.key_hex)) {
        return Err(invalid());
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
/// its new key).
pub fn add_peer(hub_dir: &Path, peer: Peer) -> Result<()> {
    let _guard = lock()?;
    let mut peers = read_peers(hub_dir)?;
    peers.retain(|known| known.device != peer.device);
    peers.push(peer);
    write_peers(hub_dir, &peers)
}

/// Forget `device`; whether it was remembered.
pub fn remove_peer(hub_dir: &Path, device: &str) -> Result<bool> {
    let _guard = lock()?;
    let mut peers = read_peers(hub_dir)?;
    let before = peers.len();
    peers.retain(|peer| peer.device != device);
    if peers.len() == before {
        return Ok(false);
    }
    write_peers(hub_dir, &peers)?;
    Ok(true)
}

fn lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    PEERS_LOCK
        .lock()
        .map_err(|_| Error::Hub("the paired-devices file is busy".into()))
}

/// Write `peers` to `hub_dir/peers.json` in one atomic step, private to this account (`0600` on
/// Unix; the folder `0700` when it is made here).
fn write_peers(hub_dir: &Path, peers: &[Peer]) -> Result<()> {
    create_private_dir(hub_dir)?;
    let bytes = Zeroizing::new(
        serde_json::to_vec(peers)
            .map_err(|_| Error::Hub("the paired-devices file could not be written".into()))?,
    );
    let path = peers_path(hub_dir);
    // `craft_atomic` copies an existing file's mode onto its staging file, so a file left
    // looser by something else is tightened first, before any key is written beside it.
    if path.exists() {
        make_private(&path)?;
    }
    craft_atomic::WriteOptions::default()
        .with_new_file_permissions(craft_atomic::NewFilePermissions::Private)
        .atomic_write(&path, &bytes)?;
    make_private(&path)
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
