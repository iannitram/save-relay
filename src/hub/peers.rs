// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub.rs (`Peer`,
// `read_peers`, `remove_peer`, `write_peers`, `pairing_key`), whose peers-file handling came
// from iannitram/totk-universal at 80148e16. Also adapted from iannitram/ACNH-Universal at
// d088071a (the hub files there are identical to 5d403cb8): crates/core/src/hub/pair.rs
// 387-400 (`remember`, as `remember_peer`), crates/core/src/hub.rs 427-434 and 479-496 (the
// hex check and `pairing_key`), crates/runtime/src/hub_android.rs 43-56 and 99-125
// (`save_hub_config` as `remember_hub`; `acnh_hub_android_paired` fields for `PairedChoice`),
// and app/src/build_actions.rs 236-260 (paired-hub selection as `find_paired_with` /
// `find_paired`). See NOTICE. Changes
// here: the file lives in a folder the app names (`peers_path`), not ACNH's own config folder;
// it is written private (`0600`) and its bytes, and every key, are wiped from memory once used
// (K8); since #510 a pairing key sits in the credential store (`remember_peer`, `pairing_key`,
// `forget_peer`), `peers.json` holds names only, and an older file with keys is moved over.
//! The devices this one has paired with. Their names are in `peers.json` in the app's hub
//! folder; each 32-byte pairing key is in the host's credential store under `hub/<app>/<peer>`
//! and never in a file of this module's (`remember_peer`, `pairing_key`, `find_peer`,
//! `forget_peer`). The hub this device remembers (name and last address) is a small `hub.json`
//! beside `peers.json` (`remember_hub`).
//!
//! A `peers.json` written before #510 holds `device` and `key_hex` records. The first call here
//! that reads it (`read_peers`, `find_peer`, `pairing_key`, `remember_peer`, `forget_peer` or
//! `remove_peer`, so also a pairing, a handshake or a served request) moves each key into the
//! store and only then rewrites the file as names, in one atomic step. A failure leaves the old
//! file whole, and the next call does the move again. A record whose name could not be filed
//! (it holds `/`, `\`, `..` or NUL) is dropped: that device pairs again.

use super::discover::Found;
use super::net::is_home_network;
use crate::creds::{hub_account, json_str, read_whole, to_json, CredentialStore, Secret};
use crate::error::{Error, Result};
use crate::gamefiles::HostOs;
use serde_json::value::RawValue;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// The file name in the app's hub folder.
pub const PEERS_FILE: &str = "peers.json";

/// The file name of the remembered hub, beside `PEERS_FILE` (#510).
pub const HUB_FILE: &str = "hub.json";

/// A device paired with this one and its key, held in memory only: it cannot be serialized.
#[derive(Clone, PartialEq, Eq)]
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

fn leaves(value: &str) -> bool {
    value.contains('/') || value.contains('\\') || value.contains("..") || value.contains('\0')
}

/// Whether two peer names are one device: some credential stores (Windows) ignore letter case,
/// so names that differ only in case would share one entry there. They are treated as one on
/// every platform.
pub(super) fn same_peer(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// The app id and the peer name may not carry `/`, `\`, `..` or NUL, so neither can leave the
/// folder it names or file a key under a broken account (`Error::Hub`, naming nothing of the
/// key). Checked by every function here that takes them.
fn checked(app: &str, name: &str) -> Result<()> {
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

/// Where one app's paired devices are, as the pairing exchange, the channel handshakes and the
/// request routing take it: the names in `hub_dir`, the keys in the host's `store` under
/// `app`'s accounts.
#[derive(Clone, Copy)]
pub struct HubPeers<'a> {
    /// The app's hub folder, where `peers.json` lives.
    pub hub_dir: &'a Path,
    /// The host's credential store: the keyring, a phone's host store, or `FileStore` where
    /// there is no Secret Service.
    pub store: &'a dyn CredentialStore,
    /// The app id the keys are filed under.
    pub app: &'a str,
}

/// The names of the remembered peers in `hub_dir`. No file is no peers. A file that does not
/// parse is `Error::Hub`; an error never carries the file's contents. A file from before #510
/// is moved to the credential store first (see the module doc).
pub fn read_peers(hub_dir: &Path, store: &dyn CredentialStore, app: &str) -> Result<Vec<String>> {
    checked(app, "")?;
    let _guard = lock()?;
    read_names_unlocked(hub_dir, store, app)
}

/// The peer called `device`, with its key read back through `store`; `None` when it is not
/// paired (no name, no key, or a stored secret that is not a key). A store that fails is its
/// own error.
pub fn find_peer(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    device: &str,
) -> Result<Option<Peer>> {
    checked(app, "")?;
    // A name that cannot be filed was never remembered.
    if leaves(device) {
        return Ok(None);
    }
    let _guard = lock()?;
    Ok(key_unlocked(hub_dir, store, app, device)?.map(|key| Peer::new(device, &key)))
}

/// `forget_peer`, under the name the pairing notes use.
pub fn remove_peer(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    device: &str,
) -> Result<bool> {
    forget_peer(hub_dir, store, app, device)
}

/// The key of `name`, or `None` when it is not paired. The caller holds `PEERS_LOCK`.
fn key_unlocked(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    name: &str,
) -> Result<Option<Zeroizing<[u8; 32]>>> {
    if !read_names_unlocked(hub_dir, store, app)?
        .iter()
        .any(|known| known == name)
    {
        return Ok(None);
    }
    let Some(secret) = store.get(&hub_account(app, name))? else {
        return Ok(None);
    };
    Ok(key_from_hex(secret.expose()))
}

/// The peer names in `hub_dir/peers.json`, moving a file of records to names first. No file is
/// no names. The caller holds `PEERS_LOCK`.
fn read_names_unlocked(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
) -> Result<Vec<String>> {
    let Some(bytes) = read_whole(&peers_path(hub_dir))? else {
        return Ok(Vec::new());
    };
    // A file of records fails at its first `{`, before any key is copied anywhere.
    if let Ok(names) = serde_json::from_slice(&bytes) {
        return Ok(names);
    }
    migrate_unlocked(hub_dir, store, app, parse_records(&bytes)?)
}

/// The records of a `peers.json` written before #510. A record whose key is not 64 lowercase
/// hex digits makes the whole file invalid. Every copy of a key on the way is wiped (K8): each
/// `key_hex` is unescaped straight from the caller's buffer via `json_str`, never through
/// serde_json's scratch buffer.
fn parse_records(bytes: &[u8]) -> Result<Vec<Peer>> {
    #[derive(serde::Deserialize)]
    struct RawPeer<'a> {
        device: String,
        #[serde(borrow)]
        key_hex: &'a RawValue,
    }

    let raw: Vec<RawPeer<'_>> = serde_json::from_slice(bytes).map_err(|_| invalid())?;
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

/// Move the keys of `records` into `store`, then rewrite `peers.json` as names; those names.
/// Every key is set, and read back, before the file is touched, so a failure or a crash at any
/// point leaves the old file whole and a later run does it all again. The caller holds
/// `PEERS_LOCK`.
fn migrate_unlocked(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app: &str,
    records: Vec<Peer>,
) -> Result<Vec<String>> {
    let mut names: Vec<String> = Vec::with_capacity(records.len());
    // The last record of a device wins, as pairing it again would have.
    let later: Vec<String> = records.iter().map(|r| r.device.clone()).collect();
    for (i, mut record) in records.into_iter().enumerate() {
        if leaves(&record.device) || later[i + 1..].iter().any(|n| same_peer(n, &record.device)) {
            continue;
        }
        let account = hub_account(app, &record.device);
        let secret = Secret::new(std::mem::take(&mut record.key_hex));
        store.set(&account, &secret)?;
        // A store that drops what it is given must not cost the only copy.
        if store.get(&account)?.as_ref() != Some(&secret) {
            return Err(Error::Credentials(
                "the credential store did not keep a pairing key".into(),
            ));
        }
        names.push(record.device.clone());
    }
    write_names(hub_dir, &names)?;
    Ok(names)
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
/// again drops its old entry and sets the new key (a name differing only in case is the same
/// device, and its old key is deleted first, see `same_peer`); a leftover key with no name is harmless and is
/// replaced here. One lock covers the names file and the store, and the key is set before the
/// file is written, so a store that fails leaves the names as they were. The app id and the peer
/// name are checked as in `forget_peer`.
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
    let mut names = read_names_unlocked(hub_dir, store, app)?;
    // Before the new key is set: where case is ignored, deleting after would delete it.
    for other in names.iter().filter(|n| *n != name && same_peer(n, name)) {
        store.delete(&hub_account(app, other))?;
    }
    names.retain(|known| !same_peer(known, name));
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
    key_unlocked(hub_dir, store, app, name)?.ok_or_else(not_paired)
}

/// Forget the peer `name` of the app `app`: the name comes out of `peers.json` first, then the
/// key out of `store`, then its line out of the fleet file. Whether the name was remembered. A store that fails leaves the name gone,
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
    let mut names = read_names_unlocked(hub_dir, store, app)?;
    let before = names.len();
    names.retain(|known| known != name);
    if names.len() != before {
        write_names(hub_dir, &names)?;
    }
    // Not the key of a device still paired under the same name in another case.
    if !names.iter().any(|known| same_peer(known, name)) {
        store.delete(&account)?;
        // Its fleet line too (#530). A fleet file that cannot be rewritten must not turn a
        // revocation that happened into a failure.
        let _ = super::fleet::remove_record(hub_dir, name);
    }
    Ok(names.len() != before)
}

/// The remembered hub in `hub.json` (#510, #529): this device's hub by name and its last address.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RememberedHub {
    /// The hub's name.
    pub name: String,
    /// The hub's last known `<ip:port>` address.
    pub address: String,
}

/// Remember the hub this device paired with (the idea of ACNH's `save_hub_config`, which keeps
/// it in its game's launcher.ini): its `name` and its last `address` in `hub.json` beside
/// `peers.json`, written private (`0600` on Unix) in one atomic step. The last address is the one
/// kept.
pub fn remember_hub(hub_dir: &Path, name: &str, address: &str) -> Result<()> {
    let _guard = lock()?;
    let hub = RememberedHub {
        name: name.to_string(),
        address: address.to_string(),
    };
    // One buffer of the exact length, wiped on drop (K8).
    let bytes =
        to_json(&hub).map_err(|_| Error::Hub("the hub record could not be written".into()))?;
    write_private(&hub_dir.join(HUB_FILE), &bytes, hub_dir)
}

/// Read the remembered hub from `hub_dir/hub.json`, or `None` when the file does not exist
/// (#529). Corrupt JSON returns `Error::Hub` without echoing the file's contents.
pub fn read_hub(hub_dir: &Path) -> Result<Option<RememberedHub>> {
    let _guard = lock()?;
    read_hub_unlocked(hub_dir)
}

/// Read and parse `hub_dir/hub.json` while the caller already holds the hub peers lock.
fn read_hub_unlocked(hub_dir: &Path) -> Result<Option<RememberedHub>> {
    let Some(bytes) = read_whole(&hub_dir.join(HUB_FILE))? else {
        return Ok(None);
    };
    let hub: RememberedHub = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Hub("the remembered-hub file is not valid".into()))?;
    Ok(Some(hub))
}

/// True when `addr` has a non-zero port, a concrete IP, and lies on the home network.
fn valid_hub_socket_addr(addr: SocketAddr) -> bool {
    addr.port() != 0 && !addr.ip().is_unspecified() && is_home_network(addr.ip())
}

/// True when `addr` is in the tailnet ranges (`100.64.0.0/10` CGNAT IPv4 or `fc00::/7` ULA IPv6).
fn is_tailnet_ip(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && octets[1] & 0xc0 == 0x40
        }
        IpAddr::V6(v6) => v6.octets()[0] & 0xfe == 0xfc,
    }
}

/// The paired hub chosen for a transfer or status check (#529, #532).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedChoice {
    /// The chosen paired hub's name.
    pub hub_name: String,
    /// The home-network `<ip:port>` address to connect to (discovered address if live, else
    /// remembered address from `hub.json`).
    pub hub_address: SocketAddr,
    /// All paired device names currently recorded in `peers.json`.
    pub peers: Vec<String>,
}

/// Stored paired-device names and the valid remembered hub (when its name is still in `peers`),
/// without running mDNS discovery (#529, #532).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedState {
    /// The remembered hub `(name, address)` if `hub.json` names a current peer with a valid
    /// home-network `SocketAddr`.
    pub hub: Option<(String, SocketAddr)>,
    /// All paired device names currently recorded in `peers.json`.
    pub peers: Vec<String>,
}

/// Read `peers.json` and `hub.json` in `hub_dir`, keeping the remembered hub only when its name
/// is still in `peers` and its address is a valid home-network `SocketAddr`.
pub fn read_paired_state(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app_id: &str,
) -> Result<PairedState> {
    checked(app_id, "")?;
    let (peers, remembered) = {
        let _guard = lock()?;
        let peers = read_names_unlocked(hub_dir, store, app_id)?;
        let remembered = read_hub_unlocked(hub_dir)?;
        (peers, remembered)
    };
    let hub = remembered.and_then(|rem| {
        if rem.name.is_empty() {
            return None;
        }
        let canonical = peers.iter().find(|peer| same_peer(peer, &rem.name))?;
        let addr = rem.address.parse::<SocketAddr>().ok()?;
        valid_hub_socket_addr(addr).then(|| (canonical.clone(), addr))
    });
    Ok(PairedState { hub, peers })
}

/// Pick the paired hub to talk to for `app_id` and `os`, using `discover_fn(wait_ms)` for live
/// mDNS discovery (#529).
///
/// Selection rules (ported from ACNH `build_actions.rs`):
/// - A remembered hub in `hub.json` counts only when its name is still in `peers.json`.
/// - Discovered hubs are kept only when they serve `os`, appear in `peers.json`, match the
///   remembered hub's name whenever a remembered hub is still in `peers.json`, and carry a valid
///   home-network `SocketAddr` (preferring LAN over tailnet when both are discovered).
/// - A live discovered address wins over the remembered address; when discovery finds nothing (or
///   fails), a valid remembered address is used as the fallback; with neither, returns
///   `Error::Hub("No paired hub found")`.
/// - Never rewrites `hub.json`.
pub fn find_paired_with(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app_id: &str,
    os: HostOs,
    wait_ms: u64,
    discover_fn: &dyn Fn(u64) -> Result<Vec<Found>>,
) -> Result<PairedChoice> {
    checked(app_id, "")?;
    let (peers, remembered) = {
        let _guard = lock()?;
        let peers = read_names_unlocked(hub_dir, store, app_id)?;
        let remembered = read_hub_unlocked(hub_dir)?;
        (peers, remembered)
    };

    let chosen_name: Option<&str> = remembered.as_ref().and_then(|rem| {
        if rem.name.is_empty() {
            return None;
        }
        peers
            .iter()
            .find(|peer| same_peer(peer, &rem.name))
            .map(String::as_str)
    });

    let configured: Option<(String, SocketAddr)> = chosen_name.and_then(|name| {
        let rem = remembered.as_ref()?;
        let addr = rem.address.parse::<SocketAddr>().ok()?;
        valid_hub_socket_addr(addr).then(|| (name.to_owned(), addr))
    });

    let candidates: Vec<(String, SocketAddr)> = discover_fn(wait_ms)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|found| {
            let addr = SocketAddr::new(found.addr, found.port);
            let canonical = peers.iter().find(|peer| same_peer(peer, &found.hub))?;
            let qualifies = found.targets.contains(&os)
                && chosen_name.is_none_or(|chosen| same_peer(canonical, chosen))
                && valid_hub_socket_addr(addr);
            qualifies.then(|| (canonical.clone(), addr))
        })
        .collect();

    let discovered = candidates
        .iter()
        .find(|(_, addr)| !is_tailnet_ip(addr.ip()))
        .or_else(|| candidates.first())
        .cloned();

    let (hub_name, hub_address) = discovered
        .or(configured)
        .ok_or_else(|| Error::Hub("No paired hub found".into()))?;

    Ok(PairedChoice {
        hub_name,
        hub_address,
        peers,
    })
}

/// Pick the paired hub to talk to for `app_id` and `os`, discovering over mDNS for up to
/// `wait_ms` milliseconds (#529).
pub fn find_paired(
    hub_dir: &Path,
    store: &dyn CredentialStore,
    app_id: &str,
    os: HostOs,
    wait_ms: u64,
) -> Result<PairedChoice> {
    find_paired_with(hub_dir, store, app_id, os, wait_ms, &|ms| {
        super::discover::discover(app_id, ms)
    })
}

fn lock() -> Result<std::sync::MutexGuard<'static, ()>> {
    PEERS_LOCK
        .lock()
        .map_err(|_| Error::Hub("the paired-devices file is busy".into()))
}

/// Write `bytes` to `path` (making its folder `dir`, `0700` on Unix when it is made here) in one
/// atomic step, private to this account (`0600` on Unix): a crash leaves the old file or the new
/// one, never half a record.
pub(super) fn write_private(path: &Path, bytes: &[u8], dir: &Path) -> Result<()> {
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

pub(super) fn create_private_dir(dir: &Path) -> Result<()> {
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
    use crate::creds::{EnvPasswordStore, MemoryStore};

    const APP: &str = "test-app";

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn folder(name: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!(
            "save-relay-hub-peers-{}-{name}",
            std::process::id()
        ));
        TempDir(dir)
    }

    fn key(byte: u8) -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, out) in key.iter_mut().enumerate() {
            *out = byte.wrapping_add(i as u8);
        }
        key
    }

    fn remember(dir: &Path, store: &MemoryStore, name: &str, byte: u8) {
        remember_peer(dir, store, APP, name, &key(byte)).unwrap();
    }

    fn names(dir: &Path, store: &dyn CredentialStore) -> Result<Vec<String>> {
        read_peers(dir, store, APP)
    }

    fn found(dir: &Path, store: &dyn CredentialStore, name: &str) -> Option<Peer> {
        find_peer(dir, store, APP, name).unwrap()
    }

    /// A `peers.json` as written before #510.
    fn old_file(dir: &Path, records: &[(&str, &str)]) -> Vec<u8> {
        let text = format!(
            "[{}]",
            records
                .iter()
                .map(|(device, key_hex)| format!(
                    r#"{{"device":{},"key_hex":"{key_hex}"}}"#,
                    serde_json::to_string(device).unwrap()
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(peers_path(dir), &text).unwrap();
        text.into_bytes()
    }

    /// A store whose `set` works `sets_left` times and then fails.
    struct FailingStore {
        inner: MemoryStore,
        sets_left: Mutex<usize>,
    }

    impl CredentialStore for FailingStore {
        fn get(&self, account: &str) -> Result<Option<Secret>> {
            self.inner.get(account)
        }
        fn set(&self, account: &str, secret: &Secret) -> Result<()> {
            let mut left = self.sets_left.lock().unwrap();
            if *left == 0 {
                return Err(Error::Credentials(
                    "the credential store refused the request".into(),
                ));
            }
            *left -= 1;
            self.inner.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<()> {
            self.inner.delete(account)
        }
        fn kind(&self) -> &'static str {
            "failing"
        }
    }

    #[test]
    fn an_old_file_of_records_moves_its_keys_to_the_store() {
        let dir = folder("migrate");
        let (one, two) = (key_to_hex(&key(1)), key_to_hex(&key(2)));
        old_file(&dir, &[("phone", &one), ("tablet", &two)]);
        let store = MemoryStore::new();
        assert_eq!(names(&dir, &store).unwrap(), ["phone", "tablet"]);
        let text = std::fs::read_to_string(peers_path(&dir)).unwrap();
        assert_eq!(text, r#"["phone","tablet"]"#);
        for (name, byte) in [("phone", 1), ("tablet", 2)] {
            assert_eq!(
                *pairing_key(&dir, &store, APP, name).unwrap(),
                key(byte),
                "{name}"
            );
        }
    }

    /// A store that ignores letter case in account names, as Windows Credential Manager does.
    #[derive(Default)]
    struct CaseBlindStore(MemoryStore);

    impl CredentialStore for CaseBlindStore {
        fn get(&self, account: &str) -> Result<Option<Secret>> {
            self.0.get(&account.to_lowercase())
        }
        fn set(&self, account: &str, secret: &Secret) -> Result<()> {
            self.0.set(&account.to_lowercase(), secret)
        }
        fn delete(&self, account: &str) -> Result<()> {
            self.0.delete(&account.to_lowercase())
        }
        fn kind(&self) -> &'static str {
            "case-blind"
        }
    }

    #[test]
    fn names_differing_only_in_case_are_one_device() {
        let (sensitive, blind) = (MemoryStore::new(), CaseBlindStore::default());
        let stores: [(&str, &dyn CredentialStore); 2] =
            [("case-kept", &sensitive), ("case-blind", &blind)];
        for (kind, store) in stores {
            let dir = folder(kind);
            remember_peer(&dir, store, APP, "phone", &key(1)).unwrap();
            remember_peer(&dir, store, APP, "Phone", &key(2)).unwrap();
            assert_eq!(names(&dir, store).unwrap(), ["Phone"], "{kind}");
            assert_eq!(found(&dir, store, "phone"), None, "{kind}");
            assert_eq!(*pairing_key(&dir, store, APP, "Phone").unwrap(), key(2));
            // Forgetting another spelling removes nothing, the key included.
            assert!(!forget_peer(&dir, store, APP, "PHONE").unwrap(), "{kind}");
            assert_eq!(*pairing_key(&dir, store, APP, "Phone").unwrap(), key(2));
            assert!(forget_peer(&dir, store, APP, "Phone").unwrap(), "{kind}");
            assert!(store.get(&hub_account(APP, "Phone")).unwrap().is_none());
            assert!(store.get(&hub_account(APP, "phone")).unwrap().is_none());
        }
    }

    #[test]
    fn an_old_file_with_names_differing_only_in_case_keeps_the_last() {
        let dir = folder("migrate-case");
        let (one, two) = (key_to_hex(&key(1)), key_to_hex(&key(2)));
        old_file(&dir, &[("phone", &one), ("Phone", &two)]);
        let store = CaseBlindStore::default();
        assert_eq!(names(&dir, &store).unwrap(), ["Phone"]);
        assert_eq!(*pairing_key(&dir, &store, APP, "Phone").unwrap(), key(2));
    }

    #[test]
    fn every_reader_moves_an_old_file() {
        type Call = fn(&Path, &MemoryStore);
        let calls: [Call; 5] = [
            |dir, store| drop(names(dir, store).unwrap()),
            |dir, store| drop(found(dir, store, "phone")),
            |dir, store| drop(pairing_key(dir, store, APP, "phone").unwrap()),
            |dir, store| remember(dir, store, "tablet", 2),
            |dir, store| assert!(!forget_peer(dir, store, APP, "absent").unwrap()),
        ];
        for (n, call) in calls.into_iter().enumerate() {
            let dir = folder(&format!("migrate-from-{n}"));
            let old = key_to_hex(&key(1));
            old_file(&dir, &[("phone", &old)]);
            let store = MemoryStore::new();
            call(&dir, &store);
            let text = std::fs::read_to_string(peers_path(&dir)).unwrap();
            assert!(!text.contains(&old), "call {n}: {text}");
            assert_eq!(*pairing_key(&dir, &store, APP, "phone").unwrap(), key(1));
        }
    }

    #[test]
    fn a_store_that_fails_part_way_leaves_the_old_file_whole() {
        let hex: Vec<String> = (1..=3).map(|byte| key_to_hex(&key(byte))).collect();
        let records = [("a", &*hex[0]), ("b", &*hex[1]), ("c", &*hex[2])];
        for works in 0..3 {
            let dir = folder(&format!("migrate-fails-{works}"));
            let before = old_file(&dir, &records);
            let failing = FailingStore {
                inner: MemoryStore::new(),
                sets_left: Mutex::new(works),
            };
            match names(&dir, &failing) {
                Err(Error::Credentials(message)) => {
                    assert!(hex.iter().all(|key| !message.contains(key)), "{message}");
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(std::fs::read(peers_path(&dir)).unwrap(), before);
            // A later run finishes the job.
            *failing.sets_left.lock().unwrap() = 3;
            assert_eq!(names(&dir, &failing).unwrap(), ["a", "b", "c"]);
            for (name, byte) in [("a", 1), ("b", 2), ("c", 3)] {
                assert_eq!(*pairing_key(&dir, &failing, APP, name).unwrap(), key(byte));
            }
            let text = std::fs::read_to_string(peers_path(&dir)).unwrap();
            assert!(hex.iter().all(|key| !text.contains(key)), "{text}");
        }
    }

    #[test]
    fn a_store_that_does_not_keep_a_key_leaves_the_old_file_whole() {
        let dir = folder("migrate-dropped");
        let before = old_file(&dir, &[("phone", &key_to_hex(&key(1)))]);
        // Its `set` writes nothing.
        let store = EnvPasswordStore::new(Secret::new("something else"));
        assert!(matches!(names(&dir, &store), Err(Error::Credentials(_))));
        assert_eq!(std::fs::read(peers_path(&dir)).unwrap(), before);
    }

    #[test]
    fn an_old_record_whose_name_cannot_be_filed_is_dropped() {
        let dir = folder("migrate-bad-name");
        let (one, two) = (key_to_hex(&key(1)), key_to_hex(&key(2)));
        old_file(&dir, &[("a/b", &one), ("phone", &two)]);
        let store = MemoryStore::new();
        assert_eq!(names(&dir, &store).unwrap(), ["phone"]);
        assert_eq!(found(&dir, &store, "a/b"), None);
        assert!(store.get(&hub_account(APP, "a/b")).unwrap().is_none());
        let text = std::fs::read_to_string(peers_path(&dir)).unwrap();
        assert!(!text.contains(&one) && !text.contains(&two), "{text}");
    }

    #[test]
    fn no_file_is_no_peers() {
        let dir = folder("none");
        let store = MemoryStore::new();
        assert!(names(&dir, &store).unwrap().is_empty());
        assert_eq!(found(&dir, &store, "phone"), None);
        assert!(!remove_peer(&dir, &store, APP, "phone").unwrap());
    }

    #[test]
    fn peers_are_added_found_replaced_and_removed() {
        let dir = folder("cycle");
        let store = MemoryStore::new();
        remember(&dir, &store, "phone", 1);
        remember(&dir, &store, "tablet", 2);
        assert_eq!(names(&dir, &store).unwrap().len(), 2);
        let phone = found(&dir, &store, "phone").unwrap();
        assert_eq!(*phone.key().unwrap(), key(1));
        // Pairing again replaces the key.
        remember(&dir, &store, "phone", 9);
        let peers = names(&dir, &store).unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(
            *found(&dir, &store, "phone").unwrap().key().unwrap(),
            key(9)
        );
        assert!(remove_peer(&dir, &store, APP, "phone").unwrap());
        assert!(!remove_peer(&dir, &store, APP, "phone").unwrap());
        let left = names(&dir, &store).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0], "tablet");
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
            let store = MemoryStore::new();
            match names(&dir, &store) {
                Err(Error::Hub(message)) => {
                    assert!(!message.contains(secret), "{message}");
                    assert!(!message.contains("AAAA"), "{message}");
                }
                other => panic!("{other:?}"),
            }
            // A change refuses to rewrite a file it cannot read.
            assert!(remember_peer(&dir, &store, APP, "tablet", &key(3)).is_err());
            assert!(remove_peer(&dir, &store, APP, "phone").is_err());
        }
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
        let store = MemoryStore::new();
        remember(&dir, &store, "phone", 1);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&peers_path(&dir)), 0o600);
        assert_eq!(mode(&dir), 0o700);
        // A file left looser by something else is tightened on the next write.
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o644)).unwrap();
        remember(&dir, &store, "tablet", 2);
        assert_eq!(mode(&peers_path(&dir)), 0o600);
        // Tightening a read-only file strips group/other without adding owner write.
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o444)).unwrap();
        tighten_existing(&peers_path(&dir)).unwrap();
        assert_eq!(mode(&peers_path(&dir)), 0o400);
        std::fs::set_permissions(peers_path(&dir), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn an_invalid_key_is_refused_and_writes_nothing() {
        let dir = folder("bad-add");
        let store = MemoryStore::new();
        // A name that cannot be filed makes no folder, no file and no entry.
        assert!(remember_peer(&dir, &store, APP, "a/b", &key(1)).is_err());
        assert!(!peers_path(&dir).exists());
        assert!(!dir.exists());
        // A key that is not 64 lowercase hex digits can only come from an old file.
        for bad in [
            "",
            "abc",
            &"g".repeat(64),
            &"AB".repeat(32),
            &"a".repeat(66),
        ] {
            let before = old_file(&dir, &[("phone", bad)]);
            match remember_peer(&dir, &store, APP, "tablet", &key(1)) {
                Err(Error::Hub(message)) => {
                    assert!(!message.contains("ABAB"), "{message}");
                    assert!(!message.contains("gggg"), "{message}");
                }
                other => panic!("{bad:?}: {other:?}"),
            }
            assert_eq!(std::fs::read(peers_path(&dir)).unwrap(), before);
            for name in ["phone", "tablet"] {
                assert!(store.get(&hub_account(APP, name)).unwrap().is_none());
            }
        }
        // One bad record refuses the whole file, the good one before it included.
        let before = old_file(
            &dir,
            &[
                ("phone", &key_to_hex(&key(1))),
                ("tablet", &"AB".repeat(32)),
            ],
        );
        assert!(names(&dir, &store).is_err());
        assert_eq!(std::fs::read(peers_path(&dir)).unwrap(), before);
        assert!(store.get(&hub_account(APP, "phone")).unwrap().is_none());
    }

    #[test]
    fn a_json_escaped_key_hex_is_read_correctly() {
        let dir = folder("escaped");
        let escaped = format!(r#"\u0061\u0062{}"#, "cd".repeat(31));
        old_file(&dir, &[("phone", &escaped)]);
        let store = MemoryStore::new();
        let peers = names(&dir, &store).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0], "phone");
        let peer = found(&dir, &store, "phone").unwrap();
        assert_eq!(peer.key_hex, format!("ab{}", "cd".repeat(31)));
        let mut expected = [0xcd; 32];
        expected[0] = 0xab;
        assert_eq!(*peer.key().unwrap(), expected);
        assert_eq!(*pairing_key(&dir, &store, APP, "phone").unwrap(), expected);
        // A non-string key_hex is still rejected without leaking bytes.
        std::fs::write(peers_path(&dir), r#"[{"device":"phone","key_hex":7}]"#).unwrap();
        assert!(matches!(names(&dir, &store), Err(Error::Hub(_))));
    }

    #[test]
    fn read_waits_for_a_write_in_progress() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = folder("read-during-write");
        remember(&dir, &MemoryStore::new(), "before", 1);

        let guard = lock().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let reader_dir = dir.to_path_buf();
        let reader = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = names(&reader_dir, &MemoryStore::new());
            done_tx.send(result).unwrap();
        });

        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(30)).is_err(),
            "read must wait while PEERS_LOCK is held"
        );
        write_names(&dir, &["after".to_string()]).unwrap();
        drop(guard);

        let peers = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(peers, ["after"]);
        reader.join().unwrap();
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
        let store = Arc::new(MemoryStore::new());
        for i in 0..4u8 {
            remember(&dir, &store, &format!("keep-{i}"), i);
        }
        for i in 0..8u8 {
            remember(&dir, &store, &format!("drop-{i}"), 10 + i);
        }

        let total_threads = 8 + 8 + 4;
        let barrier = Arc::new(Barrier::new(total_threads));
        let mut handles = Vec::with_capacity(total_threads);

        for i in 0..8u8 {
            let (dir, store) = (dir.to_path_buf(), Arc::clone(&store));
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                remember(&dir, &store, &format!("added-{i}"), 100 + i);
            }));
        }
        for i in 0..8u8 {
            let (dir, store) = (dir.to_path_buf(), Arc::clone(&store));
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                assert!(remove_peer(&dir, &*store, APP, &format!("drop-{i}")).unwrap());
            }));
        }
        for _ in 0..4 {
            let (dir, store) = (dir.to_path_buf(), Arc::clone(&store));
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..20 {
                    for name in names(&dir, &*store).unwrap() {
                        // A `drop-` name may be removed between the two reads.
                        let peer = found(&dir, &*store, &name);
                        match peer {
                            Some(peer) => assert!(peer.key().is_ok()),
                            None => assert!(name.starts_with("drop-"), "{name}"),
                        }
                    }
                    assert!(found(&dir, &*store, "keep-0").is_some());
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let peers = names(&dir, &*store).unwrap();
        assert_eq!(peers.len(), 12);
        for i in 0..4u8 {
            let peer = found(&dir, &*store, &format!("keep-{i}")).unwrap();
            assert_eq!(*peer.key().unwrap(), key(i));
        }
        for i in 0..8u8 {
            let peer = found(&dir, &*store, &format!("added-{i}")).unwrap();
            assert_eq!(*peer.key().unwrap(), key(100 + i));
            assert!(found(&dir, &*store, &format!("drop-{i}")).is_none());
        }
    }
}
