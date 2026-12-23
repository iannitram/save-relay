// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e (MIT):
// crates/core/src/hub/prepared.rs (`Refusal`, `send_refusal`, `refusal_reason`, `parse_have`,
// `serve_prepared`, `sweep_staging`, and `pull_verified_to_stage`), whose framed hub channel came
// from iannitram/totk-universal at 80148e16e60b5ca5d34ca87d3ef3360567490352. See NOTICE. Changes
// here: the wire tag and frame labels come from a per-app `FilesWire`, the served tree is the
// newest valid build from `hub::publish::newest`, every folder and file in that build is opened
// through `gamefiles::fsx::Dir` without following links or reparse points, and the device pulls
// directly into `gamefiles::engine::external::External` (#483) under the engine's OS state lock.
//! Serving and pulling a published game-files tree over a home-network hub (#521, #523, #525).
//!
//! Each transfer runs over a sealed [`Channel`] opened with [`FilesWire`]. Once both sides prove
//! the pairing key for the requested [`HostOs`], the hub looks up the newest valid published build
//! via [`super::publish::newest`], sends the strict v1 `manifest.json` bytes (or a short refusal
//! frame when no build can be served), reads the device's have-list of file indices, and streams
//! only the missing files in [`CHUNK_SIZE`] frames whose associated data binds the manifest
//! digest, the file index, and the chunk index.
//!
//! On the device, [`pull_files`] (and [`pull_hub`] over routed home-network TCP) parses the
//! manifest with [`crate::gamefiles::manifest::parse`], opens [`External::begin`] so the engine's
//! OS state lock is held for each connection of the pull, sweeps any leftover
//! [`.hub-stage`](HUB_STAGE_DIR) subfolder without following links, resumes completed `.part` files, checks free space before
//! writing the first payload byte, reports monotonic `(bytes_done, bytes_total)` progress, honours
//! cancellation between chunks, and publishes through [`External::publish`].

use super::channel::{handshake_peer, transfer_error, Channel, ChannelWire, CHUNK_SIZE};
use super::net::is_home_network;
use super::peers::{find_peer, read_peers, HubPeers, Peer, HUB_FILE};
use super::publish::{is_build_name, newest};
use super::service::{connect, name_ok, Operation, RouteWire};
use super::stream::{Stream, TcpHubStream};
use crate::creds::read_whole;
use crate::error::{Error, Result};
use crate::gamefiles::engine::external::External;
use crate::gamefiles::engine::prepared::PreparedIndex;
use crate::gamefiles::engine::{self, Options};
use crate::gamefiles::fsx::{self, is_not_plain, Dir, FileId, Kind};
use crate::gamefiles::manifest::{self, Entry, Manifest};
use crate::gamefiles::{HostOs, Progress, State, MANIFEST_MAX_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

/// The 8-byte wire tag of [`FilesWire::for_app`].
pub const SAVE_RELAY_FILES_TAG: [u8; 8] = *b"SRLYDAT2";

/// Maximum Unicode scalar count in a refusal reason sent or accepted on the wire (`< 120` chars,
/// leaving room for a short prefix in the device's error message while staying under 120 chars).
pub const MAX_REFUSAL_CHARS: usize = 96;

/// Subfolder name reserved under `state_dir` for any hub-specific temporary staging; swept while
/// holding the engine's state lock at the start of a pull without ever following links (#523).
pub const HUB_STAGE_DIR: &str = ".hub-stage";

const MANIFEST_FILE: &str = "manifest.json";

/// Per-app wire configuration for the hub game-files transfer protocol.
///
/// Separates two apps' handshakes, derived directional keys, and sealed frame associated data so
/// two apps cannot accept each other's game-files streams by mistake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesWire {
    channel: ChannelWire,
    manifest_aad: Vec<u8>,
    have_aad: Vec<u8>,
}

impl FilesWire {
    /// Construct a game-files wire configuration from an explicit [`ChannelWire`] and frame AAD
    /// labels for the manifest and have-list frames.
    pub fn new(
        channel: ChannelWire,
        manifest_aad: impl Into<Vec<u8>>,
        have_aad: impl Into<Vec<u8>>,
    ) -> FilesWire {
        FilesWire {
            channel,
            manifest_aad: manifest_aad.into(),
            have_aad: have_aad.into(),
        }
    }

    /// save-relay's game-files wire configuration for `app_id`: [`SAVE_RELAY_FILES_TAG`] and
    /// domain labels scoped under `save-relay/<app-id>/hub/files/v1`.
    pub fn for_app(app_id: &str) -> FilesWire {
        let prefix = format!("save-relay/{app_id}/hub/files/v1");
        FilesWire::new(
            ChannelWire::new(SAVE_RELAY_FILES_TAG, format!("{prefix}/")),
            format!("{prefix}/manifest").into_bytes(),
            format!("{prefix}/have").into_bytes(),
        )
    }

    /// The underlying [`ChannelWire`] used for the mutual HMAC-SHA256 handshake.
    pub fn channel(&self) -> &ChannelWire {
        &self.channel
    }

    /// Associated data authenticating the initial manifest (or refusal) frame.
    pub fn manifest_aad(&self) -> &[u8] {
        &self.manifest_aad
    }

    /// Associated data authenticating the device's have-list frame.
    pub fn have_aad(&self) -> &[u8] {
        &self.have_aad
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// JSON payload sent in the manifest frame slot when the hub refuses a `files` request.
struct Refusal {
    refused: String,
}

/// Construct an `Error::Hub` from a static or formatted hub message.
fn hub_error(message: &str) -> Error {
    Error::Hub(message.into())
}

/// Reject targets that do not use hub game-files transfers (`HostOs::Threeds`).
fn check_target(target: HostOs) -> Result<()> {
    if target == HostOs::Threeds {
        return Err(hub_error("invalid target"));
    }
    Ok(())
}

/// Strip control characters, cap at `MAX_REFUSAL_CHARS`, and return `None` if nothing printable remains.
fn sanitize_reason(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_REFUSAL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extract a short, printable, single-line refusal reason (`< 120` chars, no control characters)
/// from a manifest-slot frame, or `None` when `bytes` is not a refusal frame.
pub fn refusal_reason(bytes: &[u8]) -> Option<String> {
    let refusal: Refusal = serde_json::from_slice(bytes).ok()?;
    sanitize_reason(&refusal.refused)
}

/// Best-effort send of a sanitized refusal frame in the encrypted manifest slot before closing.
fn send_refusal(stream: &mut dyn Stream, channel: &mut Channel, aad: &[u8], error: &Error) {
    let candidate = match error {
        Error::Hub(message) => message.as_str(),
        _ => "a build file is unavailable",
    };
    let refused =
        sanitize_reason(candidate).unwrap_or_else(|| "a build file is unavailable".to_string());
    if let Ok(payload) = serde_json::to_vec(&Refusal { refused }) {
        let _ = channel.send(stream, aad, payload);
    }
}

/// Build the per-chunk AEAD associated data binding `manifest_digest`, `file_index`, and
/// `chunk_index`.
pub fn chunk_aad(manifest_digest: &str, file_index: usize, chunk_index: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(manifest_digest.len() + 16);
    aad.extend_from_slice(manifest_digest.as_bytes());
    aad.extend_from_slice(&(file_index as u64).to_be_bytes());
    aad.extend_from_slice(&chunk_index.to_be_bytes());
    aad
}

/// Parse and validate the device's JSON list of unique already-present manifest file indices (`< count`).
fn parse_have(bytes: &[u8], count: usize) -> Result<BTreeSet<usize>> {
    let list: Vec<u64> =
        serde_json::from_slice(bytes).map_err(|_| hub_error("invalid file have-list"))?;
    if list.len() > count {
        return Err(hub_error("invalid file have-list"));
    }
    let mut have = BTreeSet::new();
    for index in list {
        let index = usize::try_from(index).map_err(|_| hub_error("invalid file have-list"))?;
        if index >= count || !have.insert(index) {
            return Err(hub_error("invalid file have-list"));
        }
    }
    Ok(have)
}

/// True when `meta` describes a symbolic link or a Windows reparse point.
fn is_link_meta(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || is_reparse_meta(meta)
}

/// True on Windows when `meta` carries `FILE_ATTRIBUTE_REPARSE_POINT` (junctions and symlinks).
#[cfg(windows)]
fn is_reparse_meta(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Always `false` on non-Windows targets where `FileType::is_symlink` covers links.
#[cfg(not(windows))]
fn is_reparse_meta(_meta: &fs::Metadata) -> bool {
    false
}

/// Split a validated `/`-separated relative manifest path into its parent folder segments and leaf name.
fn split_rel(rel: &str) -> (&[&str], Vec<&str>, &str) {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let leaf = parts.pop().unwrap_or(rel);
    (&[], parts, leaf)
}

/// Step from `root` through `folders` via `fsx::Dir` without following symlinks or junctions.
fn walk_parent(root: &Dir, folders: &[&str], on_link_msg: &'static str) -> Result<Dir> {
    let mut current = root
        .try_clone()
        .map_err(|_| hub_error("a build folder is unavailable"))?;
    for folder in folders {
        current = current.sub(folder, false).map_err(|err| {
            if is_not_plain(&err) {
                hub_error(on_link_msg)
            } else {
                hub_error("a build folder is unavailable")
            }
        })?;
    }
    Ok(current)
}

/// Confirm that `entry` inside `build_dir` is a plain file with a stable file ID and matching byte size.
fn check_build_entry(build_dir: &Dir, entry: &Entry) -> Result<()> {
    let (_, folders, leaf) = split_rel(&entry.path);
    let parent = walk_parent(build_dir, &folders, "a build folder is a link")?;
    let meta = parent
        .stat(leaf)
        .map_err(|_| hub_error("a build file is unavailable"))?
        .ok_or_else(|| hub_error("a build file is missing"))?;
    match meta.kind {
        Kind::File => {}
        Kind::Dir => return Err(hub_error("a build file is not a plain file")),
        Kind::Other => return Err(hub_error("a build file is a link")),
    }
    if meta.len != entry.size {
        return Err(hub_error("a build file changed size"));
    }
    if parent
        .file_id(leaf)
        .map_err(|_| hub_error("a build file is unavailable"))?
        .is_none()
    {
        return Err(hub_error("a build file is a link"));
    }
    Ok(())
}

/// Open `<hub_dir>/<app_id>/<os>/<build_name>` as an `fsx::Dir`, refusing links at every segment.
fn open_build_dir(hub_dir: &Path, app_id: &str, target: HostOs, build_name: &str) -> Result<Dir> {
    let meta =
        fs::symlink_metadata(hub_dir).map_err(|_| hub_error("the hub store is unavailable"))?;
    if !meta.is_dir() || is_link_meta(&meta) {
        return Err(hub_error("the hub store is not a plain directory"));
    }
    // Canonicalize the host-chosen root once so OS root symlinks (such as `/var` -> `/private/var`
    // on macOS) resolve cleanly, then step through `<app-id>/<os>/<build>` strictly via `fsx::Dir`
    // (`O_NOFOLLOW` on Unix, reparse-point refusal on Windows).
    let canonical_hub =
        fs::canonicalize(hub_dir).map_err(|_| hub_error("the hub store is unavailable"))?;
    let root = Dir::open(&canonical_hub).map_err(|err| {
        if is_not_plain(&err) {
            hub_error("the hub store is not a plain directory")
        } else {
            hub_error("the hub store is unavailable")
        }
    })?;
    let map_sub = |err: std::io::Error| {
        if is_not_plain(&err) {
            hub_error("a build folder is a link")
        } else {
            hub_error("a build folder is unavailable")
        }
    };
    let app_dir = root.sub(app_id, false).map_err(map_sub)?;
    let os_dir = app_dir.sub(target.token(), false).map_err(map_sub)?;
    os_dir.sub(build_name, false).map_err(map_sub)
}

/// Read, size-bound, identity-check, and parse `manifest.json` from `build_dir`.
fn read_build_manifest(build_dir: &Dir, app_id: &str) -> Result<(Manifest, Vec<u8>)> {
    let meta = build_dir
        .stat(MANIFEST_FILE)
        .map_err(|_| hub_error("cannot read the build manifest"))?
        .ok_or_else(|| hub_error("the build manifest is missing"))?;
    if meta.kind != Kind::File {
        return Err(hub_error("the build manifest is not a plain file"));
    }
    if meta.len > MANIFEST_MAX_BYTES as u64 {
        return Err(hub_error("the build manifest is too large"));
    }
    let before_id: FileId = build_dir
        .file_id(MANIFEST_FILE)
        .map_err(|_| hub_error("cannot read the build manifest"))?
        .ok_or_else(|| hub_error("the build manifest is not a plain file"))?;
    let file = build_dir
        .open_read(MANIFEST_FILE)
        .map_err(|_| hub_error("the build manifest is not a plain file"))?;
    let mut bytes = Vec::with_capacity(meta.len as usize);
    file.take((MANIFEST_MAX_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| hub_error("cannot read the build manifest"))?;
    if bytes.len() > MANIFEST_MAX_BYTES {
        return Err(hub_error("the build manifest is too large"));
    }
    if build_dir
        .file_id(MANIFEST_FILE)
        .map_err(|_| hub_error("cannot read the build manifest"))?
        != Some(before_id)
    {
        return Err(hub_error("the build manifest changed while serving"));
    }
    let manifest =
        manifest::parse(&bytes, app_id).map_err(|_| hub_error("the build manifest is invalid"))?;
    Ok((manifest, bytes))
}

/// Locate the newest published build for `(app_id, target)` under `hub_dir` and pre-validate every entry.
fn load_published_build(
    hub_dir: &Path,
    app_id: &str,
    target: HostOs,
) -> Result<(Dir, Manifest, Vec<u8>)> {
    manifest::check_app_id(app_id).map_err(|_| hub_error("invalid app id"))?;
    check_target(target)?;
    let no_build = || {
        hub_error(&format!(
            "no published build for {app_id} ({})",
            target.token()
        ))
    };
    let build_path = newest(hub_dir, app_id, target)
        .map_err(|_| hub_error("the hub store is unavailable"))?
        .ok_or_else(no_build)?;
    let build_name = build_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_build_name(name))
        .ok_or_else(no_build)?;
    let build_dir = open_build_dir(hub_dir, app_id, target, build_name)?;
    let (manifest, manifest_bytes) = read_build_manifest(&build_dir, app_id)?;
    for entry in &manifest.files {
        check_build_entry(&build_dir, entry)?;
    }
    Ok((build_dir, manifest, manifest_bytes))
}

/// Open payload file `rel` inside `build_dir` for reading while verifying its file ID and `expected_size` did not change.
fn open_build_file(build_dir: &Dir, rel: &str, expected_size: u64) -> Result<File> {
    let changed = || hub_error("a build file changed while serving");
    let (_, folders, leaf) = split_rel(rel);
    let parent = walk_parent(build_dir, &folders, "a build file changed while serving")?;
    let meta = parent
        .stat(leaf)
        .map_err(|_| changed())?
        .ok_or_else(changed)?;
    if meta.kind != Kind::File || meta.len != expected_size {
        return Err(changed());
    }
    let before_id = parent
        .file_id(leaf)
        .map_err(|_| changed())?
        .ok_or_else(changed)?;
    let file = parent.open_read(leaf).map_err(|_| changed())?;
    let after = file.metadata().map_err(|_| changed())?;
    if !after.is_file() || is_link_meta(&after) || after.len() != expected_size {
        return Err(changed());
    }
    if parent.file_id(leaf).map_err(|_| changed())? != Some(before_id) {
        return Err(changed());
    }
    Ok(file)
}

/// Fill `buf` completely from `file`, treating an unexpected early EOF as a concurrent build mutation.
fn read_exact_chunk(file: &mut File, buf: &mut [u8]) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => return Err(hub_error("a build file changed while serving")),
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(transfer_error(err.into())),
        }
    }
    Ok(())
}

/// Serve the newest published game-files build for `(hub_dir, app_id, target)` to an already
/// looked-up paired `peer` over `stream` (#521).
///
/// `hub_dir` is the hub build-store root (`<hub_dir>/<app-id>/<os>/<build>/`, the same root passed
/// to [`super::publish::publish`] and [`super::publish::newest`]).
///
/// Runs the mutual [`Channel`] handshake authenticated with `peer`'s key and `target.token()`,
/// sends a short refusal frame (`< 120` chars) if no valid build can be served, otherwise sends
/// `manifest.json`, reads the device's have-list, and streams only the missing files in
/// [`CHUNK_SIZE`] frames opened exclusively through `gamefiles::fsx::Dir`.
pub fn serve_files(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    peer: &Peer,
    hub_dir: &Path,
    app_id: &str,
    target: HostOs,
) -> Result<()> {
    (|| {
        check_target(target)?;
        let mut channel = handshake_peer(stream, wire.channel(), peer, target.token(), true)?;
        let (build_dir, manifest, manifest_bytes) =
            match load_published_build(hub_dir, app_id, target) {
                Ok(loaded) => loaded,
                Err(error) => {
                    send_refusal(stream, &mut channel, wire.manifest_aad(), &error);
                    return Err(error);
                }
            };
        channel.send(stream, wire.manifest_aad(), manifest_bytes)?;
        let have_bytes = channel.receive(stream, wire.have_aad(), MANIFEST_MAX_BYTES)?;
        let have = parse_have(&have_bytes, manifest.files.len())?;
        for (file_index, entry) in manifest.files.iter().enumerate() {
            if have.contains(&file_index) {
                continue;
            }
            let mut source = open_build_file(&build_dir, &entry.path, entry.size)?;
            let mut remaining = entry.size;
            let mut chunk_index = 0u64;
            while remaining > 0 {
                let len = remaining.min(CHUNK_SIZE as u64) as usize;
                let mut chunk = vec![0u8; len];
                read_exact_chunk(&mut source, &mut chunk)?;
                let aad = chunk_aad(&manifest.digest, file_index, chunk_index);
                channel.send(stream, &aad, chunk)?;
                remaining -= len as u64;
                chunk_index += 1;
            }
            let mut extra = [0u8; 1];
            match source.read(&mut extra) {
                Ok(0) => {}
                Ok(_) => return Err(hub_error("a build file changed while serving")),
                Err(err) => return Err(transfer_error(err.into())),
            }
        }
        let digest_aad = manifest.digest.as_bytes();
        if channel.receive(stream, digest_aad, 1)? != [1] {
            return Err(hub_error("file transfer not confirmed"));
        }
        channel.send(stream, digest_aad, vec![1])?;
        Ok(())
    })()
    .map_err(transfer_error)
}

/// Look up `device` in `peers` first — refusing an unpaired device or invalid `target` before
/// writing a single byte to `stream` — and then call [`serve_files`].
pub fn serve_files_in(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    peers: &HubPeers<'_>,
    device: &str,
    hub_dir: &Path,
    target: HostOs,
) -> Result<()> {
    check_target(target)?;
    let peer = find_peer(peers.hub_dir, peers.store, peers.app, device)
        .map_err(transfer_error)?
        .ok_or_else(|| hub_error("this device is not paired"))?;
    serve_files(stream, wire, &peer, hub_dir, peers.app, target)
}

// -------------------------------------------------------------------------------------------
// Device pull side (#523)
// -------------------------------------------------------------------------------------------

/// Options controlling a device game-files pull from a home-network hub (#523).
pub struct PullOptions<'a> {
    /// Underlying game-files engine options (`free_space`, `protected`, `expect_build_ids`,
    /// `expect_abi`, `crash_at`).
    pub engine: Options,
    /// Checked before and between chunks; when set, stops the pull cleanly, preserving the
    /// existing installation and staged `.part` files for resume.
    pub cancel: &'a AtomicBool,
    /// Called with `(bytes_done, bytes_total)` so `bytes_done` rises monotonically to
    /// `bytes_total`.
    pub progress: &'a mut dyn FnMut(u64, u64),
}

impl<'a> PullOptions<'a> {
    /// Construct [`PullOptions`] with [`Options::default`] and the supplied `cancel` flag and
    /// `progress` observer.
    pub fn new(cancel: &'a AtomicBool, progress: &'a mut dyn FnMut(u64, u64)) -> PullOptions<'a> {
        PullOptions {
            engine: Options::default(),
            cancel,
            progress,
        }
    }
}

/// Summary of a finished or cancelled hub game-files pull (#523).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullReport {
    /// Final engine progress (`State::Complete` or `State::Cancelled`).
    pub progress: Progress,
    /// Optional `build_id` from the hub's manifest.
    pub build_id: Option<String>,
    /// Files fetched over the wire in this pull.
    pub downloaded_files: u64,
    /// Files skipped over the wire (already complete in stage or destination).
    pub skipped_files: u64,
    /// Payload bytes received over the wire in this pull.
    pub bytes_fetched: u64,
}

/// Outcome of a device game-files pull (#523).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    /// Every file in the manifest was verified and published through [`External::publish`].
    Complete(PullReport),
    /// Stopped cleanly on `PullOptions::cancel`; the old install and completed stage files were
    /// kept for resume.
    Cancelled(PullReport),
}

impl PullOutcome {
    /// Whether the pull stopped cleanly on `cancel`.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, PullOutcome::Cancelled(_))
    }

    /// Whether the pull completed and published all files.
    pub fn is_complete(&self) -> bool {
        matches!(self, PullOutcome::Complete(_))
    }

    /// Borrow the underlying [`PullReport`].
    pub fn report(&self) -> &PullReport {
        match self {
            PullOutcome::Complete(report) | PullOutcome::Cancelled(report) => report,
        }
    }

    /// Consume the outcome and return its [`PullReport`].
    pub fn into_report(self) -> PullReport {
        match self {
            PullOutcome::Complete(report) | PullOutcome::Cancelled(report) => report,
        }
    }
}

/// Recursively delete plain directory `name` under `parent` via `fsx::Dir`, unlinking any link entries without following them.
fn remove_plain_dir(parent: &Dir, name: &str) -> Result<()> {
    let dir = parent
        .sub(name, false)
        .map_err(|e| Error::Io(format!("cannot open {name}: {e}")))?;
    for child in dir
        .names()
        .map_err(|e| Error::Io(format!("cannot list {name}: {e}")))?
    {
        let Some(meta) = dir
            .stat(&child)
            .map_err(|e| Error::Io(format!("cannot inspect {child}: {e}")))?
        else {
            continue;
        };
        match meta.kind {
            Kind::Dir => remove_plain_dir(&dir, &child)?,
            Kind::File => dir
                .unlink(&child)
                .map_err(|e| Error::Io(format!("cannot remove {child}: {e}")))?,
            Kind::Other => {
                // Never follow a symlink or Windows junction inside `.hub-stage`: remove only the
                // link/reparse entry itself.
                if let Err(err) = dir.unlink(&child) {
                    if dir.remove_dir(&child).is_err() {
                        return Err(Error::Io(format!("cannot remove link {child}: {err}")));
                    }
                }
            }
        }
    }
    drop(dir);
    parent
        .remove_dir(name)
        .map_err(|e| Error::Io(format!("cannot remove {name}: {e}")))
}

/// Remove a leftover [`HUB_STAGE_DIR`] (`.hub-stage`) directory inside `state_dir` and nothing
/// else, without ever following a symlink or Windows reparse point (#523).
///
/// Call while holding the engine's OS state lock (after [`External::begin`]). Returns `Ok(true)`
/// if a plain `.hub-stage` directory existed and was removed, or `Ok(false)` when absent or when a
/// link or non-directory stood at `.hub-stage` (which is left untouched and never followed).
pub fn sweep_hub_stage(state_dir: &Path) -> Result<bool> {
    let meta = match fs::symlink_metadata(state_dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::Io(format!("cannot inspect state folder: {e}"))),
    };
    if !meta.is_dir() || is_link_meta(&meta) {
        return Ok(false);
    }
    let canonical = fs::canonicalize(state_dir)
        .map_err(|e| Error::Io(format!("cannot resolve state folder: {e}")))?;
    let state =
        Dir::open(&canonical).map_err(|e| Error::Io(format!("cannot open state folder: {e}")))?;
    let Some(stage_meta) = state
        .stat(HUB_STAGE_DIR)
        .map_err(|e| Error::Io(format!("cannot inspect {HUB_STAGE_DIR}: {e}")))?
    else {
        return Ok(false);
    };
    if stage_meta.kind != Kind::Dir {
        return Ok(false);
    }
    remove_plain_dir(&state, HUB_STAGE_DIR)?;
    let _ = state.sync();
    Ok(true)
}

#[derive(Deserialize)]
/// Minimal `hub.json` projection extracting the remembered hub's peer name.
struct RememberedHubRecord {
    name: String,
}

/// Resolve the paired hub [`Peer`] for a device from `peers` (`hub.json` first, falling back to
/// the sole paired peer in `peers.json` when unambiguous).
pub fn hub_peer(peers: &HubPeers<'_>) -> Result<Peer> {
    if let Ok(Some(bytes)) = read_whole(&peers.hub_dir.join(HUB_FILE)) {
        if let Ok(record) = serde_json::from_slice::<RememberedHubRecord>(&bytes) {
            if let Some(peer) = find_peer(peers.hub_dir, peers.store, peers.app, &record.name)? {
                return Ok(peer);
            }
        }
    }
    let names = read_peers(peers.hub_dir, peers.store, peers.app)?;
    match names.as_slice() {
        [] => Err(hub_error("this device is not paired with a hub")),
        [only] => find_peer(peers.hub_dir, peers.store, peers.app, only)?
            .ok_or_else(|| hub_error("this device is not paired with a hub")),
        _ => Err(hub_error(
            "more than one peer is paired; pair with the hub again",
        )),
    }
}

/// Classify a staging write or sync error as `Error::StorageFull` when the volume is full, else `Error::Io`.
fn part_write_error(what: &str, rel: &str, err: std::io::Error) -> Error {
    if fsx::is_full(&err) {
        Error::StorageFull(format!(
            "{what} {rel}: this device is out of space; free some, then run the pull again (what was fetched is kept)"
        ))
    } else {
        Error::Io(format!("{what} {rel}: {err}"))
    }
}

/// Build a `PullOutcome::Cancelled` report preserving progress counters at the moment cancellation was observed.
#[allow(clippy::too_many_arguments)]
fn cancelled_outcome(
    app_id: &str,
    build_id: Option<String>,
    files_done: u64,
    files_total: u64,
    bytes_done: u64,
    bytes_total: u64,
    current: Option<String>,
    downloaded_files: u64,
    skipped_files: u64,
    bytes_fetched: u64,
) -> PullOutcome {
    PullOutcome::Cancelled(PullReport {
        progress: Progress {
            app_id: app_id.to_string(),
            state: State::Cancelled,
            files_done,
            files_total,
            bytes_done,
            bytes_total,
            current,
        },
        build_id,
        downloaded_files,
        skipped_files,
        bytes_fetched,
    })
}

/// Indices of the manifest's files already complete in `dest` or staged as whole parts.
fn on_device(
    manifest: &Manifest,
    ext: &External,
    dest: &Path,
    state_dir: &Path,
) -> Result<BTreeSet<usize>> {
    // Only a hint (#531): `External::publish` hashes every file, whatever was said here.
    let index = PreparedIndex::read(state_dir);
    let (matched, _) =
        engine::matching_in_dest_with_index(manifest, dest, state_dir, index.as_ref())?;
    let mut have: BTreeSet<usize> = matched.into_iter().collect();
    for (i, entry) in manifest.files.iter().enumerate() {
        if have.contains(&i) {
            continue;
        }
        match ext.verify(entry) {
            Ok(()) => {
                have.insert(i);
            }
            // Missing, partial, wrong-size, or wrong-hash `.part` files are cleaned by `ext.verify`
            // and re-fetched from the hub.
            Err(Error::IntegrityFailed(_)) => {}
            Err(other) => return Err(other),
        }
    }
    Ok(have)
}

/// What one connection of a pull found already on this device, kept for a second connection so
/// that it sends its have-list at once.
#[derive(Default)]
struct Hashed {
    /// The manifest `have` was found for.
    digest: String,
    /// Indices of the files already complete on this device.
    have: BTreeSet<usize>,
    /// The connection failed after the hashing and before any payload arrived: the hub may have
    /// stopped waiting for the have-list.
    lost: bool,
}

/// Pull a published game-files build for `(app_id, target)` from an already-connected `stream`
/// authenticated with `hub_peer`, staging and publishing through [`External`] (#523).
///
/// The device hashes what it already has while the hub waits for the have-list. A caller with its
/// own stream cannot open another one here if the hub stops waiting; [`pull_hub`] does.
#[allow(clippy::too_many_arguments)]
pub fn pull_files(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    hub_peer: &Peer,
    app_id: &str,
    target: HostOs,
    dest: &Path,
    state_dir: &Path,
    options: &mut PullOptions<'_>,
) -> Result<PullOutcome> {
    pull_session(
        stream,
        wire,
        hub_peer,
        app_id,
        target,
        dest,
        state_dir,
        options,
        &mut Hashed::default(),
    )
}

/// [`pull_files`] over one connection, reusing and filling `hashed`.
#[allow(clippy::too_many_arguments)]
fn pull_session(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    hub_peer: &Peer,
    app_id: &str,
    target: HostOs,
    dest: &Path,
    state_dir: &Path,
    options: &mut PullOptions<'_>,
    hashed: &mut Hashed,
) -> Result<PullOutcome> {
    hashed.lost = false;
    manifest::check_app_id(app_id)?;
    check_target(target)?;

    let mut channel = handshake_peer(stream, wire.channel(), hub_peer, target.token(), false)?;
    let manifest_bytes = channel.receive(stream, wire.manifest_aad(), MANIFEST_MAX_BYTES)?;
    if let Some(reason) = refusal_reason(&manifest_bytes) {
        return Err(Error::Hub(format!("hub refused: {reason}")));
    }
    let manifest = manifest::parse(&manifest_bytes, app_id)?;

    let mut engine_opts = options.engine.clone();
    if engine_opts.os.is_none() {
        engine_opts.os = Some(target);
    }

    // Acquire and hold the engine's OS state lock for the entire pull, recovering any earlier
    // interrupted update before touching staging or destination.
    let ext = External::begin(&manifest, dest, state_dir, &engine_opts)?;
    let _ = sweep_hub_stage(state_dir)?;

    if hashed.digest != manifest.digest {
        hashed.have = on_device(&manifest, &ext, dest, state_dir)?;
        hashed.digest.clone_from(&manifest.digest);
    }
    let have = hashed.have.clone();
    let already_bytes = have
        .iter()
        .fold(0u64, |sum, &i| sum.saturating_add(manifest.files[i].size));
    let needed = manifest.total_bytes.saturating_sub(already_bytes);
    engine::check_free_space(&engine_opts, state_dir, needed, "the hub pull")?;

    let files_total = manifest.files.len() as u64;
    let bytes_total = manifest.total_bytes;
    let skipped_files = have.len() as u64;
    let mut files_done = skipped_files;
    let mut bytes_done = already_bytes;
    let mut downloaded_files = 0u64;
    let mut bytes_fetched = 0u64;

    if options.cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_outcome(
            app_id,
            manifest.build_id,
            files_done,
            files_total,
            bytes_done,
            bytes_total,
            None,
            downloaded_files,
            skipped_files,
            bytes_fetched,
        ));
    }

    let have_list: Vec<u64> = have.iter().map(|&i| i as u64).collect();
    let have_json =
        serde_json::to_vec(&have_list).map_err(|_| hub_error("could not encode file have-list"))?;
    channel
        .send(stream, wire.have_aad(), have_json)
        .inspect_err(|_| hashed.lost = true)?;

    (options.progress)(bytes_done, bytes_total);

    if options.cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_outcome(
            app_id,
            manifest.build_id,
            files_done,
            files_total,
            bytes_done,
            bytes_total,
            None,
            downloaded_files,
            skipped_files,
            bytes_fetched,
        ));
    }

    // Each received file is checked on a second thread: a hash must never keep the hub waiting.
    let cancel = options.cancel;
    let stopped = std::thread::scope(|scope| -> Result<Option<PullOutcome>> {
        let (to_verify, received) = mpsc::channel::<&Entry>();
        let ext = &ext;
        let verifier = scope.spawn(move || {
            received
                .iter()
                .take_while(|_| !cancel.load(Ordering::SeqCst))
                .try_for_each(|entry| ext.verify(entry))
        });

        for (file_index, entry) in manifest.files.iter().enumerate() {
            if have.contains(&file_index) {
                continue;
            }
            if options.cancel.load(Ordering::SeqCst) {
                return Ok(Some(cancelled_outcome(
                    app_id,
                    manifest.build_id.clone(),
                    files_done,
                    files_total,
                    bytes_done,
                    bytes_total,
                    Some(entry.path.clone()),
                    downloaded_files,
                    skipped_files,
                    bytes_fetched,
                )));
            }

            let part_info = ext.part(entry)?;
            let mut out = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&part_info.path)
                .map_err(|e| part_write_error("cannot open staged part for", &entry.path, e))?;

            let mut remaining = entry.size;
            let mut chunk_index = 0u64;
            while remaining > 0 {
                if options.cancel.load(Ordering::SeqCst) {
                    let _ = out.sync_data();
                    drop(out);
                    return Ok(Some(cancelled_outcome(
                        app_id,
                        manifest.build_id.clone(),
                        files_done,
                        files_total,
                        bytes_done,
                        bytes_total,
                        Some(entry.path.clone()),
                        downloaded_files,
                        skipped_files,
                        bytes_fetched,
                    )));
                }
                let len = remaining.min(CHUNK_SIZE as u64) as usize;
                let aad = chunk_aad(&manifest.digest, file_index, chunk_index);
                let chunk = channel
                    .receive(stream, &aad, len)
                    .inspect_err(|_| hashed.lost = bytes_fetched == 0)?;
                if chunk.len() != len {
                    return Err(hub_error("hub sent a chunk of the wrong size"));
                }
                out.write_all(&chunk)
                    .map_err(|e| part_write_error("cannot write", &entry.path, e))?;
                remaining -= len as u64;
                chunk_index += 1;
                bytes_done += len as u64;
                bytes_fetched += len as u64;
                (options.progress)(bytes_done, bytes_total);
            }
            out.sync_all()
                .map_err(|e| part_write_error("cannot sync", &entry.path, e))?;
            drop(out);

            // The verifier may have stopped on a bad part; its error is returned below.
            let _ = to_verify.send(entry);
            downloaded_files += 1;
            files_done += 1;
        }

        if options.cancel.load(Ordering::SeqCst) {
            return Ok(Some(cancelled_outcome(
                app_id,
                manifest.build_id.clone(),
                files_done,
                files_total,
                bytes_done,
                bytes_total,
                None,
                downloaded_files,
                skipped_files,
                bytes_fetched,
            )));
        }

        let digest_aad = manifest.digest.as_bytes();
        let answer = channel
            .send(stream, digest_aad, vec![1])
            .and_then(|()| channel.receive(stream, digest_aad, 1))
            .inspect_err(|_| hashed.lost = bytes_fetched == 0)?;
        if answer != [1] {
            return Err(hub_error("hub did not finish the file transfer"));
        }

        drop(to_verify);
        verifier
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;

        // A cancel that arrived while the last files were still being checked ended the verifier
        // early. It must stop the pull here, before anything is published.
        if options.cancel.load(Ordering::SeqCst) {
            return Ok(Some(cancelled_outcome(
                app_id,
                manifest.build_id.clone(),
                files_done,
                files_total,
                bytes_done,
                bytes_total,
                None,
                downloaded_files,
                skipped_files,
                bytes_fetched,
            )));
        }
        Ok(None)
    })?;
    if let Some(cancelled) = stopped {
        return Ok(cancelled);
    }

    let published = ext.publish()?;
    Ok(PullOutcome::Complete(PullReport {
        progress: published.progress,
        build_id: manifest.build_id,
        downloaded_files,
        skipped_files,
        bytes_fetched,
    }))
}

/// Alias for [`pull_files`] when pulling over an already-routed [`Stream`].
#[allow(clippy::too_many_arguments)]
pub fn pull_from_stream(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    hub_peer: &Peer,
    app_id: &str,
    target: HostOs,
    dest: &Path,
    state_dir: &Path,
    options: &mut PullOptions<'_>,
) -> Result<PullOutcome> {
    pull_files(
        stream, wire, hub_peer, app_id, target, dest, state_dir, options,
    )
}

/// Look up `hub_name` in `peers` first — refusing an unpaired hub before touching `stream` — and
/// call [`pull_files`].
#[allow(clippy::too_many_arguments)]
pub fn pull_files_in(
    stream: &mut dyn Stream,
    wire: &FilesWire,
    peers: &HubPeers<'_>,
    hub_name: &str,
    target: HostOs,
    dest: &Path,
    state_dir: &Path,
    options: &mut PullOptions<'_>,
) -> Result<PullOutcome> {
    check_target(target)?;
    let peer = find_peer(peers.hub_dir, peers.store, peers.app, hub_name)
        .map_err(transfer_error)?
        .ok_or_else(|| hub_error("this device is not paired with that hub"))?;
    pull_files(
        stream, wire, &peer, peers.app, target, dest, state_dir, options,
    )
}

/// Connect to `addr` on the home network with [`Operation::Files`], authenticate against the
/// paired hub in `peers` (`hub_name` when given, otherwise [`hub_peer`]), and pull the published
/// game files into `dest` staged under `state_dir` (#523).
///
/// Validates `addr` (non-zero port and home-network IP), `device`, `target`, and the paired hub
/// credential before opening any socket. Returns `(hub_name, outcome)`.
///
/// Hashing what the device already has may outlast the hub's wait for the have-list. When the
/// connection fails there, before any payload, a second one is opened and sends the same list at
/// once, so no time limit of the hub ends the pull and no change of the wire is needed.
#[allow(clippy::too_many_arguments)]
pub fn pull_hub(
    addr: SocketAddr,
    route_wire: &RouteWire,
    files_wire: &FilesWire,
    device: &str,
    target: HostOs,
    hub_name: Option<&str>,
    peers: &HubPeers<'_>,
    dest: &Path,
    state_dir: &Path,
    options: &mut PullOptions<'_>,
) -> Result<(String, PullOutcome)> {
    if addr.port() == 0 {
        return Err(hub_error("invalid hub port"));
    }
    if !is_home_network(addr.ip()) {
        return Err(hub_error("hub address is outside the home network"));
    }
    if !name_ok(device) {
        return Err(hub_error("invalid device name"));
    }
    check_target(target)?;
    let peer = match hub_name {
        Some(name) => find_peer(peers.hub_dir, peers.store, peers.app, name)
            .map_err(transfer_error)?
            .ok_or_else(|| hub_error("this device is not paired with that hub"))?,
        None => hub_peer(peers)?,
    };
    let resolved_name = peer.device.clone();
    let dial = || connect(addr, route_wire, Operation::Files, device, target);
    let mut hashed = Hashed::default();
    let mut session = |stream: &mut TcpHubStream, hashed: &mut Hashed| {
        pull_session(
            stream, files_wire, &peer, peers.app, target, dest, state_dir, options, hashed,
        )
    };
    let mut stream = dial()?;
    let outcome = match session(&mut stream, &mut hashed) {
        Err(error) if hashed.lost => {
            drop(stream);
            match dial() {
                Ok(mut again) => session(&mut again, &mut hashed)?,
                Err(_) => return Err(error),
            }
        }
        other => other?,
    };
    Ok((resolved_name, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_wire_for_app_is_scoped_and_distinct() {
        let a = FilesWire::for_app("game-a");
        let b = FilesWire::for_app("game-b");
        assert_eq!(a.channel().tag(), &SAVE_RELAY_FILES_TAG);
        assert_eq!(a.channel().label(), "save-relay/game-a/hub/files/v1/");
        assert_eq!(b.channel().label(), "save-relay/game-b/hub/files/v1/");
        assert_ne!(a.manifest_aad(), b.manifest_aad());
        assert_ne!(a.have_aad(), b.have_aad());
        assert_ne!(a.manifest_aad(), a.have_aad());
    }

    #[test]
    fn parse_have_rejects_malformed_duplicate_oversized_and_out_of_range_indices() {
        assert_eq!(parse_have(b"[]", 0).unwrap(), BTreeSet::new());
        assert_eq!(parse_have(b"[0,2]", 3).unwrap(), BTreeSet::from([0, 2]));
        assert!(parse_have(b"[0,1,2]", 2).is_err());
        assert!(parse_have(b"[3]", 3).is_err());
        assert!(parse_have(b"[0,0]", 3).is_err());
        assert!(parse_have(b"[-1]", 3).is_err());
        assert!(parse_have(b"not json", 3).is_err());
    }

    #[test]
    fn refusal_reason_strips_control_chars_and_stays_under_120_chars() {
        let raw = serde_json::to_vec(&Refusal {
            refused: format!("bad\n\x1b[31mbuild{}", "x".repeat(400)),
        })
        .unwrap();
        let reason = refusal_reason(&raw).unwrap();
        assert!(reason.starts_with("bad[31mbuild"));
        assert!(reason.chars().count() < 120);
        assert_eq!(reason.chars().count(), MAX_REFUSAL_CHARS);
        assert!(!reason.chars().any(char::is_control));
        assert_eq!(refusal_reason(br#"{"refused":" \n\t "}"#), None);
        assert_eq!(
            refusal_reason(br#"{"version":1,"app_id":"a","files":[]}"#),
            None
        );
    }
}
