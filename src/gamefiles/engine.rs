//! The download engine (docs/assets.md "Destination, checkpoint and publication"): plan what is
//! missing, then fetch it chunk by chunk into app-private `.part` files, checkpointing after each
//! chunk so a kill at any point loses at most one chunk, verify each finished file against the
//! manifest's size and SHA-256, and publish it with an atomic no-replace step.
//!
//! State directory (`state_dir`, private to this library):
//!
//! ```text
//! .save-relay-state  ownership marker, written when the library first uses the folder
//! lock               held (OS file lock) for the whole run; one writer per state directory
//! session.json       service, app id, destination, manifest digest, `ready` once all published
//! parts/<id>.part    a file's bytes so far (<id> = the first 32 hex of SHA-256 of its path)
//! parts/<id>.json    size, SHA-256, service identity (Dropbox rev, Nextcloud strong ETag,
//!                    Drive `<id>:<version>`) and the last durable offset
//! installed.json     what a complete run installed (`update`)
//! placed.jsonl       what a first install has put in place so far (`update`)
//! update.json, old/  an update being committed (`update`)
//! safety/<stamp>/    a verified copy of the protected folders from before an update (#496)
//! prepared-index.json
//!                    a hint for the next hub pull's have-list (`prepared`, #531)
//! kept/<n>/          the journal and `old/` of an update whose game folder is gone (`update`)
//! ```
//!
//! The library deletes inside a state folder only when it carries the ownership marker (or is
//! empty, or holds nothing but this library's own files and a valid session), and then only the
//! names it creates. The `.part` bytes beyond the checkpoint's durable offset are never trusted:
//! a restart cuts them off. A file is fetched only when it is not already in the destination; a
//! file that is there must hash to the manifest's SHA-256 (it is then adopted) or the run stops
//! with `destination_conflict`, and nothing in the destination is ever overwritten. The one
//! exception is an update (`update`, #353): a file the record says an earlier complete run
//! installed, or that an unfinished first install noted as placed by it, and that still hashes
//! to that, is swapped for the new manifest's under a journal.
//!
//! Every destination and state path is traversed, created, opened and published through
//! directory handles that never follow a link (`fsx` lists what each platform guarantees and
//! the one residual Windows risk). Other limits (docs/assets.md): every file is fetched one at
//! a time.
//!
//! Free space: before the first byte of a run, and again before each file is fetched, the bytes
//! still to fetch are compared with the free space of the volume. Too little is `storage_full`
//! (as is a write the system refuses because the volume is full); the checkpoint stays, and a
//! run after space was freed continues.

use super::fsx::{self, is_not_plain, Dir, Kind, Meta, SMALL_MAX};
use super::manifest::{self, Entry, Manifest};
use super::readonly;
use super::{
    GameSource, HostOs, Layout, Place, Plan, Progress, RangeAnswer, Report, State, DEFAULT_CHUNK,
    INLINE_STATE_DIR, MANIFEST_MAX_BYTES, MAX_CHUNK,
};
use crate::error::{Class, Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub mod prepared;
mod update;
use prepared::PreparedIndex;
use update::{Action, Look, Record, Sig, Step};

pub mod external;

/// A point in a run where a crash is simulated by a test (`Options::crash_at`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// A chunk is written and synced; its checkpoint is not.
    ChunkSynced,
    /// A chunk's checkpoint is durable.
    Checkpointed,
    /// The finished part hashed correctly; the checkpoint is still there.
    Verified,
    /// The checkpoint is removed; the part is not published yet.
    CheckpointRemoved,
    /// A first install: the file is recorded as placed; it is not in the destination yet.
    Noted,
    /// The file is in the destination; its part is still in the state folder.
    Published,
    /// Every file is published; `session.json` does not say `ready` yet.
    BeforeReady,
    /// An update: every new file is staged and verified; the journal is not written yet.
    Staged,
    /// An update: the journal is durable; no file has moved.
    JournalWritten,
    /// An update: one more installed file has moved out to `old/`.
    MovedOut,
    /// An update: one more staged file has moved in to its path.
    MovedIn,
    /// An update: the new record and `ready` are written; `old/` still holds the old files.
    Recorded,
    /// An update: the old files are deleted; the journal is not.
    OldRemoved,
    /// The game folder is gone: the unfinished update's journal is renamed, not yet moved to
    /// `kept/`.
    SettingAside,
    /// The unfinished update is in `kept/`; the game folder is not made again yet.
    SetAside,
    /// An update of a game folder that came back: `installed.json` no longer names the new
    /// build; the journal is not written yet.
    Reopened,
}

/// How a run behaves. The C interface takes the defaults for what its host does not name.
#[derive(Clone)]
pub struct Options {
    /// Bytes asked for per request, 1 to `MAX_CHUNK`.
    pub chunk: u64,
    /// Retries of one request after a retryable failure (waits 1 s, 2 s, 4 s, ... up to 30 s).
    /// A request that succeeds starts the count again, so a long file survives many drops.
    pub retries: u32,
    /// Where the manifest and payload live (`Layout::Standard` unless the host names a legacy
    /// root).
    pub layout: Layout,
    /// The `<os>` folder of `Layout::Standard`: the host's own (`HostOs::current()` by
    /// default), never a manifest's. `None` (a system with no folder name) refuses a standard
    /// run with `usage`.
    pub os: Option<HostOs>,
    /// Free bytes on the volume of the game and state folders; `None` asks the system. A test
    /// passes a function to stand in for a full or filling disk; an answer of `None` means
    /// "unknown" and checks nothing.
    pub free_space: Option<FreeSpaceFn>,
    /// How to wait; tests pass a no-op. The default is interruptible: it sleeps in short
    /// slices and the run's cancel flag ends the wait. A custom function is called once per
    /// wait and the flag is checked after it.
    pub sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    /// Called before each retry wait with the attempt, retry limit, wait, and failure.
    pub retry_notice: Option<RetryNoticeFn>,
    /// Folders that must never be the destination or the state folder, nor hold or sit
    /// inside one (the configured save folders). The service or FFI layer fills this; an
    /// empty list checks nothing.
    pub protected: Vec<PathBuf>,
    /// Build ids the host accepts in the manifest's `build_id`: compared without regard to
    /// case, any one matching passes. An empty list skips the check; when it is not empty and
    /// the manifest has no label, the manifest is refused.
    pub expect_build_ids: Vec<String>,
    /// The runtime ABI the host accepts in the manifest's `nx_game_abi`, compared exactly.
    /// `None`, or an empty string, skips the check; when one is given and the manifest has no
    /// label, the manifest is refused.
    pub expect_abi: Option<String>,
    /// Lock the install once it is ready (#497): the manifest's files, and the folders that
    /// hold nothing else, lose their write bits. `false`, the default, locks nothing new; an
    /// install locked by an earlier run stays locked.
    pub read_only: bool,
    /// Test hook: when it returns true at a `Boundary`, the run stops there with an error and
    /// cleans nothing up, as a killed process would.
    pub crash_at: Option<Arc<dyn Fn(Boundary) -> bool + Send + Sync>>,
}

type SleepFn = Arc<dyn Fn(Duration) + Send + Sync>;

/// Optional observer for a retry before the engine waits.
pub type RetryNoticeFn = Arc<dyn Fn(u32, u32, Duration, &Error) + Send + Sync>;

/// See `Options::free_space`.
pub type FreeSpaceFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

fn default_sleep() -> &'static SleepFn {
    static SLEEP: OnceLock<SleepFn> = OnceLock::new();
    SLEEP.get_or_init(|| Arc::new(std::thread::sleep))
}

impl Default for Options {
    fn default() -> Options {
        Options {
            chunk: DEFAULT_CHUNK,
            retries: 5,
            layout: Layout::Standard,
            os: HostOs::current(),
            free_space: None,
            sleep: default_sleep().clone(),
            retry_notice: None,
            protected: Vec::new(),
            expect_build_ids: Vec::new(),
            expect_abi: None,
            read_only: false,
            crash_at: None,
        }
    }
}

/// Wait `duration` (cut short when `stop` is set, with the default sleeper). `true` when stopped.
fn wait(options: &Options, stop: &AtomicBool, duration: Duration) -> bool {
    if !Arc::ptr_eq(&options.sleep, default_sleep()) {
        (options.sleep)(duration);
        return stop.load(Ordering::SeqCst);
    }
    let slice = Duration::from_millis(50);
    let mut left = duration;
    while !stop.load(Ordering::SeqCst) {
        if left.is_zero() {
            return false;
        }
        let step = left.min(slice);
        std::thread::sleep(step);
        left -= step;
    }
    true
}

struct Dirs {
    dest: Dir,
    state: Dir,
    parts: Dir,
    /// The canonical state folder.
    state_path: PathBuf,
    /// The canonical destination, recorded in the session.
    dest_id: String,
}

/// A write the system refused because the volume is full.
fn disk_full(what: &str, name: &str) -> Error {
    Error::StorageFull(format!(
        "{what} {name}: this device is out of space; free some, then run the download again (what was fetched is kept)"
    ))
}

fn io(what: &str, path: &Path, error: std::io::Error) -> Error {
    if fsx::is_full(&error) {
        return disk_full(what, &path.display().to_string());
    }
    Error::Io(format!("{what} {}: {error}", path.display()))
}

fn io_in(what: &str, name: &str, error: std::io::Error) -> Error {
    if fsx::is_full(&error) {
        disk_full(what, name)
    } else if is_not_plain(&error) {
        Error::DestinationConflict(format!(
            "{what} {name}: a link or the wrong kind of entry is in the way"
        ))
    } else {
        Error::Io(format!("{what} {name}: {error}"))
    }
}

/// Whether `inner` is `outer` or below it (component-wise; case-blind where the file system is).
fn within(inner: &Path, outer: &Path) -> bool {
    #[cfg(any(windows, target_os = "macos", target_os = "ios", target_os = "android"))]
    {
        let fold = |p: &Path| -> Vec<String> {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
                .collect()
        };
        let (i, o) = (fold(inner), fold(outer));
        i.len() >= o.len() && i[..o.len()] == o[..]
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios", target_os = "android")))]
    {
        inner.starts_with(outer)
    }
}

/// Resolve and judge the pair of roots before anything is created: separate (except the
/// nested layout), and clear of the protected save folders.
fn judge_roots(dest: &Path, state: &Path, layout: &Layout, protected: &[PathBuf]) -> Result<()> {
    let dest = fsx::resolve_lenient(dest).map_err(|e| io("cannot resolve", dest, e))?;
    let state = fsx::resolve_lenient(state).map_err(|e| io("cannot resolve", state, e))?;
    let nested_ok = layout.nested_state() && state == dest.join(INLINE_STATE_DIR);
    if !nested_ok && (within(&dest, &state) || within(&state, &dest)) {
        return Err(Error::DestinationConflict(
            "the game folder and the state folder must be separate folders, neither inside the other"
                .into(),
        ));
    }
    for saves in protected {
        let saves = fsx::resolve_lenient(saves).unwrap_or_else(|_| saves.clone());
        // The state folder may neither be, hold nor sit inside a saves folder. The game folder
        // may not be or sit inside one; it may hold one (a port keeps its saves in `<game>/user`),
        // but then no manifest path may land in or above it (`check_manifest_clear_of_saves`).
        if within(&state, &saves) || within(&saves, &state) {
            return Err(Error::DestinationConflict(format!(
                "the state folder may not be, hold or sit inside a save folder ({})",
                saves.display()
            )));
        }
        if within(&dest, &saves) {
            return Err(Error::DestinationConflict(format!(
                "the game folder may not be or sit inside a save folder ({})",
                saves.display()
            )));
        }
    }
    Ok(())
}

/// For a game folder that holds a saves folder: refuse a manifest with a path in or above that
/// saves folder, so a download can never write, replace or shadow what save sync owns. Paths
/// compare by the manifest's own fold (case, Unicode form), stricter than any file system.
fn check_manifest_clear_of_saves(
    dest: &Path,
    protected: &[PathBuf],
    manifest: &Manifest,
) -> Result<()> {
    let dest = fsx::resolve_lenient(dest).map_err(|e| io("cannot resolve", dest, e))?;
    let depth = dest.components().count();
    for saves in protected {
        let saves = fsx::resolve_lenient(saves).unwrap_or_else(|_| saves.clone());
        if !within(&saves, &dest) {
            continue;
        }
        let rel: Vec<String> = saves
            .components()
            .skip(depth)
            .map(|c| manifest::fold_segment(&c.as_os_str().to_string_lossy()))
            .collect();
        if rel.is_empty() {
            continue;
        }
        for entry in &manifest.files {
            let key: Vec<String> = entry.path.split('/').map(manifest::fold_segment).collect();
            if key.starts_with(&rel) || rel.starts_with(&key) {
                return Err(Error::DestinationConflict(format!(
                    "the manifest names {}, which is in or above a save folder inside the game folder ({}); a download never writes there",
                    entry.path,
                    saves.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) const MARKER: &str = ".save-relay-state";
const MARKER_TEXT: &[u8] =
    b"save-relay game-files state folder; the library deletes only its own staging here\n";

/// Names this library creates in a state folder.
pub(crate) fn is_state_name(name: &str) -> bool {
    matches!(
        name,
        "lock"
            | "parts"
            | "session.json"
            | "session.json.tmp"
            | prepared::NAME
            | prepared::TEMP
            | MARKER
            | update::RECORD
            | "installed.json.tmp"
            | update::PLACED
            | "placed.jsonl.tmp"
            | update::KEPT
            | update::JOURNAL
            | "update.json.tmp"
            | update::OLD
            | update::SAFETY
    ) || update::aside_number(name).is_some()
}

/// `<32 hex>.part`, `.json` or `.json.tmp`: what the library creates under `parts/`.
pub(crate) fn is_part_name(name: &str) -> bool {
    let Some((id, ext)) = name.split_once('.') else {
        return false;
    };
    is_old_name(id) && matches!(ext, "part" | "json" | "json.tmp")
}

/// `<32 hex>`: what the library moves under `old/` during an update.
pub(crate) fn is_old_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Names a state folder made before the `.save-relay-state` marker existed could hold.
/// Anything added later (`installed.json`, `update.json`, `old/`) is always written beside
/// the marker, so a marker-less folder holding any of them is foreign and never adopted.
fn is_legacy_state_name(name: &str) -> bool {
    matches!(name, "lock" | "parts" | "session.json" | "session.json.tmp")
}

/// Whether the library owns this state folder. A marker says so; so does an empty folder, and
/// a folder that holds nothing but pre-marker legacy names (`lock`, `parts`, `session.json`,
/// `session.json.tmp`) with a valid session or only this library's part names under `parts`
/// (folders made before the marker existed). `claim` writes the marker; nothing else is ever
/// adopted.
fn owned(state: &Dir) -> Result<bool> {
    match state
        .stat(MARKER)
        .map_err(|e| io_in("cannot read", MARKER, e))?
    {
        Some(Meta {
            kind: Kind::File, ..
        }) => return Ok(true),
        Some(_) => return Ok(false),
        None => {}
    }
    let names = state
        .names()
        .map_err(|e| io_in("cannot list", "the state folder", e))?;
    if names.is_empty() {
        return Ok(true);
    }
    if !names.iter().all(|n| is_legacy_state_name(n)) {
        return Ok(false);
    }
    // Only this library's names are here. A valid session proves it; so does a folder whose
    // `parts` holds nothing but this library's part names (a run that stopped before it wrote
    // `session.json`, or whose cleanup took it away, leaves `lock` and perhaps `parts`).
    if read_session(state).is_some() {
        return Ok(true);
    }
    // A `session.json` (or its `.tmp`) that is not ours is somebody's file with our name:
    // never adopted, so a run cannot replace it nor a cleanup delete it.
    if names
        .iter()
        .any(|n| n == "session.json" || n == "session.json.tmp")
    {
        return Ok(false);
    }
    match state.sub("parts", false) {
        Ok(parts) => Ok(parts
            .names()
            .map_err(|e| io_in("cannot list", "parts", e))?
            .iter()
            .all(|n| is_part_name(n))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(_) => Ok(false),
    }
}

fn not_owned() -> Error {
    Error::DestinationConflict(
        "that folder is not a save-relay state folder (no ownership marker), so nothing in it is touched"
            .into(),
    )
}

fn claim(state: &Dir) -> Result<()> {
    if !owned(state)? {
        return Err(not_owned());
    }
    match state.create_new(MARKER) {
        Ok(mut file) => {
            file.write_all(MARKER_TEXT)
                .and_then(|_| file.sync_all())
                .map_err(|e| io_in("cannot write", MARKER, e))?;
            state
                .sync()
                .map_err(|e| io_in("cannot sync", "the state folder", e))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(io_in("cannot create", MARKER, e)),
    }
}

/// Create (if needed) and open both roots, refuse an unowned state folder, create `parts`,
/// and check that staging and destination share a file system.
fn prepare(dest: &Path, state: &Path, layout: &Layout, protected: &[PathBuf]) -> Result<Dirs> {
    judge_roots(dest, state, layout, protected)?;
    for dir in [dest, state] {
        fsx::create_dir_all_synced(dir).map_err(|e| io("cannot create", dir, e))?;
    }
    let dest_c = std::fs::canonicalize(dest).map_err(|e| io("cannot resolve", dest, e))?;
    let state_c = std::fs::canonicalize(state).map_err(|e| io("cannot resolve", state, e))?;
    let dest_dir = Dir::open(&dest_c).map_err(|e| io("cannot open", &dest_c, e))?;
    let state_dir = Dir::open(&state_c).map_err(|e| io("cannot open", &state_c, e))?;
    claim(&state_dir)?;
    let parts = state_dir
        .sub("parts", true)
        .map_err(|e| io_in("cannot open", "parts", e))?;
    let same = dest_dir
        .device()
        .and_then(|d| parts.device().map(|p| d == p))
        .map_err(|e| io("cannot inspect", &dest_c, e))?;
    if !same {
        return Err(Error::DestinationConflict(
            "the game folder and the state folder are on different volumes; a download is staged in the state folder and moved into the game folder, so both must be on one volume"
                .into(),
        ));
    }
    Ok(Dirs {
        dest: dest_dir,
        state: state_dir,
        parts,
        state_path: state_c,
        dest_id: dest_c.to_string_lossy().into_owned(),
    })
}

/// The OS-held lock that makes one run the only writer of a state folder. A crash releases it.
struct Lock(#[allow(dead_code)] File);

fn acquire(state: &Dir) -> Result<Lock> {
    let file = state
        .open_rw("lock", true)
        .map_err(|e| io_in("cannot open", "lock", e))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock(file)),
        Err(TryLockError::WouldBlock) => Err(Error::Busy(
            "another download is using this game folder".into(),
        )),
        Err(TryLockError::Error(e)) => Err(io_in("cannot lock", "lock", e)),
    }
}

#[derive(Serialize, Deserialize)]
struct Session {
    version: u32,
    app_id: String,
    service: String,
    /// The place key (`Place::key`); sessions written before it existed were `standard`, which
    /// is still the flat layout's key.
    #[serde(default = "standard_layout")]
    layout: String,
    /// The canonical destination the partials were staged for; a different one resets them.
    #[serde(default)]
    dest: String,
    manifest_sha256: String,
    ready: bool,
}

fn standard_layout() -> String {
    "standard".into()
}

fn read_session(state: &Dir) -> Option<Session> {
    let bytes = state.read_small("session.json", SMALL_MAX).ok()??;
    serde_json::from_slice(&bytes)
        .ok()
        .filter(|s: &Session| s.version == 1)
}

fn write_json(dir: &Dir, name: &str, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|e| Error::Io(e.to_string()))?;
    dir.write_atomic(name, &bytes)
        .map_err(|e| io_in("cannot write", name, e))
}

/// A file's checkpoint: what its `.part` is a prefix of, and how much of it is durable.
#[derive(Serialize, Deserialize, Clone)]
struct Partial {
    path: String,
    size: u64,
    sha256: String,
    rev: Option<String>,
    durable: u64,
}

impl Partial {
    fn fresh(entry: &Entry) -> Partial {
        Partial {
            path: entry.path.clone(),
            size: entry.size,
            sha256: entry.sha256.clone(),
            rev: None,
            durable: 0,
        }
    }
    fn matches(&self, entry: &Entry) -> bool {
        self.path == entry.path && self.size == entry.size && self.sha256 == entry.sha256
    }
}

fn part_id(path: &str) -> String {
    manifest::hex(&Sha256::digest(path.as_bytes()))[..32].to_string()
}

fn part_name(path: &str) -> String {
    format!("{}.part", part_id(path))
}

fn json_name(path: &str) -> String {
    format!("{}.json", part_id(path))
}

fn read_partial(parts: &Dir, path: &str) -> Option<Partial> {
    let bytes = parts.read_small(&json_name(path), SMALL_MAX).ok()??;
    serde_json::from_slice(&bytes).ok()
}

/// SHA-256 and length of an open file, streamed; `None` when `stop` was set meanwhile.
fn sha256_stream(mut file: File, stop: &AtomicBool) -> std::io::Result<Option<(u64, String)>> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut length = 0u64;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        length += n as u64;
    }
    Ok(Some((length, manifest::hex(&hasher.finalize()))))
}

/// Hash a file in `dir` without being stoppable (read-only status calls and the rare
/// re-check after a publish race).
fn sha256_named(dir: &Dir, name: &str) -> std::io::Result<(u64, String)> {
    let never = AtomicBool::new(false);
    let file = dir.open_read(name)?;
    Ok(sha256_stream(file, &never)?.expect("never stopped"))
}

/// What one chunk request brought: a validated answer, or word that the file is another
/// version now.
enum Chunk {
    Answer(RangeAnswer),
    Revised,
}

/// What a missing file may also mean on this service. Under Drive's `drive.file` scope the
/// app sees only files it created or was given: a file put there through Drive's web site or
/// desktop app stays invisible however long the app waits, so the message says so.
fn hidden_hint(source: &dyn GameSource) -> &'static str {
    if source.service() == "gdrive" {
        " (or Drive hides it: this app sees only files it created or was given, and a file uploaded through Drive's web site or desktop app is not given to it)"
    } else {
        ""
    }
}

fn conflict(rel: &str, why: &str) -> Error {
    Error::DestinationConflict(format!("{rel}: {why}; it is left as it is"))
}

/// What the destination holds at a manifest path.
enum Found {
    Missing,
    Entry(Meta),
    /// A link or a file stands where a folder belongs.
    Blocked,
}

fn segments(rel: &str) -> (Vec<&str>, &str) {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let leaf = parts.pop().unwrap_or(rel);
    (parts, leaf)
}

/// Look at `rel` under `dest` without creating or following anything.
fn probe(dest: &Dir, rel: &str) -> Result<Found> {
    let (folders, leaf) = segments(rel);
    let mut current: Option<Dir> = None;
    for folder in folders {
        let base = current.as_ref().unwrap_or(dest);
        match base.sub(folder, false) {
            Ok(next) => current = Some(next),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::Missing),
            Err(e) if is_not_plain(&e) => return Ok(Found::Blocked),
            Err(e) => return Err(io_in("cannot read", folder, e)),
        }
    }
    let base = current.as_ref().unwrap_or(dest);
    match base.stat(leaf).map_err(|e| io_in("cannot read", leaf, e))? {
        Some(meta) => Ok(Found::Entry(meta)),
        None => Ok(Found::Missing),
    }
}

/// The folder that holds `rel` and its file name, creating missing folders (each synced) and
/// refusing a link or a file where a folder belongs.
fn parent_of<'r>(dest: &Dir, rel: &'r str) -> Result<(Dir, &'r str)> {
    let (folders, leaf) = segments(rel);
    let mut current = dest
        .try_clone()
        .map_err(|e| Error::Io(format!("cannot open the game folder: {e}")))?;
    for folder in folders {
        current = current.sub(folder, true).map_err(|e| {
            if is_not_plain(&e) {
                Error::DestinationConflict(format!("{folder} is in the way of {rel}"))
            } else {
                io_in("cannot create", folder, e)
            }
        })?;
    }
    Ok((current, leaf))
}

/// Judge one ranged answer for the request `start..start + len` of a file of `size` bytes
/// (docs/assets.md "Range and identity contract"): only an identity-encoded, single-part 206
/// that begins at `start`, stays inside the request, names the manifest's size and carries
/// exactly the bytes it claims. Returns the body.
pub fn validate(answer: RangeAnswer, start: u64, len: u64, size: u64) -> Result<RangeAnswer> {
    let unsupported = |why: &str| Error::RangeUnsupported(why.to_string());
    match answer.status {
        206 => {}
        200 => return Err(unsupported("the service answered 200 to a byte range")),
        416 => return Err(unsupported("the service refused the byte range (416)")),
        other => return Err(Error::Server(format!("answer {other} to a byte range"))),
    }
    if answer
        .content_encoding
        .as_deref()
        .is_some_and(|e| !e.trim().eq_ignore_ascii_case("identity"))
    {
        return Err(unsupported("the answer is content-encoded"));
    }
    if answer
        .content_type
        .as_deref()
        .is_some_and(|t| t.to_ascii_lowercase().contains("multipart/byteranges"))
    {
        return Err(unsupported("the answer is multipart"));
    }
    let range = answer
        .content_range
        .as_deref()
        .and_then(parse_content_range)
        .ok_or_else(|| unsupported("the answer has no usable Content-Range"))?;
    let (first, last, total) = range;
    if first != start || last < first || last > start + len - 1 {
        return Err(unsupported(
            "the answer is not the range that was asked for",
        ));
    }
    if total != size {
        return Err(Error::RemoteChanged(format!(
            "the service reports {total} bytes, the manifest {size}"
        )));
    }
    if answer.body.len() as u64 != last - first + 1 {
        return Err(unsupported(
            "the body is not as long as its Content-Range says",
        ));
    }
    Ok(answer)
}

/// `bytes 0-99/1000` as `(0, 99, 1000)`.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << (attempt - 1).min(5)).min(30))
}

/// The longest a service's `Retry-After` is honoured for one wait; a hostile or buggy header
/// cannot park a run for longer.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// How long to wait before retry number `attempt` after `error`: the backoff, or the service's
/// own `Retry-After` when that is longer (never over `MAX_RETRY_AFTER_SECS`).
fn retry_wait(error: &Error, attempt: u32) -> Duration {
    let asked = match error {
        Error::RateLimited {
            retry_after_secs: Some(seconds),
            ..
        } => Duration::from_secs((*seconds).min(MAX_RETRY_AFTER_SECS)),
        _ => Duration::ZERO,
    };
    backoff(attempt).max(asked)
}

/// Content-host failures in a row that, with the API host still answering, mean the network
/// blocks the content host.
const BLOCKED_AFTER: u32 = 3;

/// The count of consecutive content-host failures in one download session (one `run`, one
/// `plan`). Only a dropped connection (`Error::Unreachable`) counts: an HTTP answer, even a 5xx,
/// proves the host is reachable. Any successful content request resets it. The API probe runs
/// only from the third failure on, so the happy path makes no extra request.
#[derive(Default)]
struct HostWatch {
    failures: u32,
}

impl HostWatch {
    /// `error` is the failure of one content request. Returns `DownloadHostBlocked` (the host
    /// name only) once the third failure in a row meets an answering API host; else `error`.
    fn judge(&mut self, source: &dyn GameSource, error: Error) -> Error {
        if !matches!(error, Error::Unreachable(_)) {
            self.failures = 0;
            return error;
        }
        self.failures += 1;
        if self.failures < BLOCKED_AFTER {
            return error;
        }
        match source.content_host() {
            Some(host) if source.api_reachable() => Error::DownloadHostBlocked(host.to_string()),
            _ => error,
        }
    }
}

/// Run `request`, retrying a retryable failure with a wait. `None` when stopped while waiting.
/// `watch` counts content-host failures across calls (see `HostWatch`).
fn retrying<T>(
    source: &dyn GameSource,
    watch: &mut HostWatch,
    options: &Options,
    stop: &AtomicBool,
    mut request: impl FnMut() -> Result<T>,
) -> Result<Option<T>> {
    let mut attempt = 0;
    loop {
        match request() {
            Ok(value) => {
                watch.failures = 0;
                return Ok(Some(value));
            }
            Err(error) => {
                let error = watch.judge(source, error);
                if error.class() != Class::Retryable || attempt >= options.retries {
                    return Err(error);
                }
                attempt += 1;
                let delay = retry_wait(&error, attempt);
                if let Some(notice) = &options.retry_notice {
                    notice(attempt, options.retries, delay, &error);
                }
                if wait(options, stop, delay) {
                    return Ok(None);
                }
            }
        }
    }
}

/// One bounded manifest read with the engine's retries. `Ok(None)` when stopped while waiting;
/// a manifest that is not there stays `Error::NotFound` for the caller to judge.
fn read_manifest(
    source: &dyn GameSource,
    path: &str,
    options: &Options,
    stop: &AtomicBool,
    watch: &mut HostWatch,
) -> Result<Option<Vec<u8>>> {
    retrying(source, watch, options, stop, || {
        source.read_bounded(path, MANIFEST_MAX_BYTES)
    })
}

/// Refuse a manifest the host cannot run: another build id than the host accepts (compared
/// without regard to case; any one of the host's list passes) or another runtime ABI (compared
/// exactly). An expectation the host left empty skips its check; one it gave against a manifest
/// with no such label is refused the same way. The message names the expected values and the
/// manifest's own, never the remote URL or credentials.
///
/// Adapted from ACNH-Universal (MIT), `crates/core/src/appgame.rs` (`Manifest::validate`, the
/// `expected_build_ids` and `expected_abi` checks) and
/// `android/java/io/github/acnhrecomp/GameDownload.java` (`checkStamp`), commit
/// d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e.
fn check_expectations(manifest: &Manifest, options: &Options) -> Result<()> {
    if !options.expect_build_ids.is_empty() {
        let expected = options.expect_build_ids.join(", ");
        match manifest.build_id.as_deref() {
            Some(actual)
                if options
                    .expect_build_ids
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(actual)) => {}
            Some(actual) => {
                return Err(Error::IncompatibleGameFiles(format!(
                    "the game files are for another build: this host accepts build id {expected}, the manifest has {actual}"
                )));
            }
            None => {
                return Err(Error::IncompatibleGameFiles(format!(
                    "the game files carry no build id: this host accepts build id {expected}, the manifest has none"
                )));
            }
        }
    }
    if let Some(expected) = options.expect_abi.as_deref().filter(|abi| !abi.is_empty()) {
        match manifest.nx_game_abi.as_deref() {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(Error::IncompatibleGameFiles(format!(
                    "the game files target another runtime ABI: this host accepts {expected}, the manifest has {actual}"
                )));
            }
            None => {
                return Err(Error::IncompatibleGameFiles(format!(
                    "the game files carry no runtime ABI: this host accepts {expected}, the manifest has none"
                )));
            }
        }
    }
    Ok(())
}

/// Read and parse the manifest, and settle where this run reads from. `Layout::Standard` is
/// the host's `<os>` folder; when that folder has no manifest, the flat folder of 1.0.0-rc.3
/// (`game-files/<app-id>/`) is read in place instead. Which of the two is used follows from
/// the host's OS and from which manifest exists, never from anything a manifest says.
fn load_manifest(
    source: &dyn GameSource,
    app_id: &str,
    options: &Options,
    stop: &AtomicBool,
    watch: &mut HostWatch,
) -> Result<Option<(Manifest, Place)>> {
    // Before any remote path is built from it.
    manifest::check_app_id(app_id)?;
    options.layout.validate()?;
    let missing = |place: &Place| {
        Error::NotYetUploaded(format!(
            "the manifest for {app_id} is not in the service folder ({}){}",
            place.manifest_path(app_id).unwrap_or_default(),
            hidden_hint(source)
        ))
    };
    let candidates = match &options.layout {
        Layout::Inline { manifest, prefix } => {
            // The caller supplied the manifest: no request, no retry.
            let parsed = options.layout.parse(manifest, app_id)?;
            check_expectations(&parsed, options)?;
            return Ok(Some((parsed, Place::Inline(prefix.clone()))));
        }
        Layout::Standard => {
            let os = options.os.ok_or_else(|| {
                Error::Usage(
                    "this system has no game-files folder name (android, ios, linux, macos, windows or 3ds)"
                        .into(),
                )
            })?;
            vec![Place::Os(os), Place::Flat]
        }
        Layout::Flat => vec![Place::Flat],
        Layout::Legacy { root } => vec![Place::Legacy(root.clone())],
    };
    for place in &candidates {
        let path = place
            .manifest_path(app_id)
            .expect("only an inline layout has no remote manifest");
        match read_manifest(source, &path, options, stop, watch) {
            Ok(Some(bytes)) => {
                let parsed = options.layout.parse(&bytes, app_id)?;
                check_expectations(&parsed, options)?;
                return Ok(Some((parsed, place.clone())));
            }
            Ok(None) => return Ok(None),
            Err(Error::NotFound(_)) => continue,
            Err(other) => return Err(other),
        }
    }
    // Name the place the owner should upload to: the first candidate.
    Err(missing(&candidates[0]))
}

/// Free bytes on the volume of `folder` (`Options::free_space` in tests).
fn free_bytes(options: &Options, folder: &Path) -> Option<u64> {
    match &options.free_space {
        Some(ask) => ask(),
        None => fsx::free_bytes_near(folder),
    }
}

/// Refuse (`storage_full`) when the volume holding `folder` has fewer than `need` bytes free.
/// An unknown figure checks nothing: a full disk then surfaces as the write error it is.
#[cfg_attr(not(feature = "hub"), allow(dead_code))]
pub(crate) fn check_free_space(
    options: &Options,
    folder: &Path,
    need: u64,
    what: &str,
) -> Result<()> {
    if need == 0 {
        return Ok(());
    }
    match free_bytes(options, folder) {
        Some(free) if free < need => Err(Error::StorageFull(format!(
            "{what} needs {need} more bytes and this device has {free} free; free some space, then run the download again (what was fetched is kept)"
        ))),
        _ => Ok(()),
    }
}

/// Open an existing folder for reading only (never creating anything); `None` when it is not
/// there or cannot be opened without following a link.
fn open_existing(path: &Path) -> Option<Dir> {
    Dir::open(&std::fs::canonicalize(path).ok()?).ok()
}

fn open_parts_readonly(state_dir: &Path) -> Option<Dir> {
    open_existing(state_dir)?.sub("parts", false).ok()
}

/// Bytes of a file's `.part` a run would resume from: the checkpoint's durable offset when the
/// checkpoint is this file's and the part (a plain file, not shared with another name) holds it.
fn resumable(parts: Option<&Dir>, entry: &Entry) -> u64 {
    let Some(parts) = parts else {
        return 0;
    };
    read_partial(parts, &entry.path)
        .filter(|p| p.matches(entry) && p.durable <= entry.size)
        .filter(|p| {
            parts
                .stat(&part_name(&entry.path))
                .ok()
                .flatten()
                .is_some_and(|m| m.kind == Kind::File && m.nlink == 1 && m.len >= p.durable)
        })
        .map_or(0, |p| p.durable)
}

/// The existing folder that holds `rel` and its file name; nothing is created.
fn existing_parent<'r>(dest: &Dir, rel: &'r str) -> Option<(Dir, &'r str)> {
    let (folders, leaf) = segments(rel);
    let mut current = dest.try_clone().ok()?;
    for folder in folders {
        current = current.sub(folder, false).ok()?;
    }
    Some((current, leaf))
}

/// What a run would do, from the manifest on the service and the sizes of what is on disk.
pub fn plan(
    source: &dyn GameSource,
    app_id: &str,
    dest: &Path,
    state_dir: &Path,
    options: &Options,
) -> Result<Plan> {
    // Read-only, but the same folder rules as a run: a plan never reports on a saves folder.
    judge_roots(dest, state_dir, &options.layout, &options.protected)?;
    let never = AtomicBool::new(false);
    let (manifest, place) =
        load_manifest(source, app_id, options, &never, &mut HostWatch::default())?
            .ok_or_else(|| Error::Io("stopped".into()))?;
    let bytes_free = free_bytes(options, state_dir);
    check_manifest_clear_of_saves(dest, &options.protected, &manifest)?;
    // An earlier complete install of another manifest: its recorded files are an update's to
    // replace, not conflicts (judged by size and recorded digest here; a plan does not hash).
    let dest_id = std::fs::canonicalize(dest)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let state = open_existing(state_dir);
    let case_insensitive = state.as_ref().is_some_and(update::is_case_insensitive);
    let dest = open_existing(dest);
    let earlier = match &state {
        Some(s) => update::earlier_install(
            s,
            dest.as_ref(),
            &dest_id,
            &manifest,
            case_insensitive,
            false,
        )?,
        None => None,
    };
    let recorded = earlier.as_ref().map(|r| r.lookup(case_insensitive));
    let wanted_exact: HashSet<&str> = manifest.files.iter().map(|e| e.path.as_str()).collect();
    let wanted_folded: HashMap<String, &Entry> = if case_insensitive {
        manifest
            .files
            .iter()
            .map(|e| (manifest::fold_path(&e.path), e))
            .collect()
    } else {
        HashMap::new()
    };
    let mut retired_paths: Vec<&str> = Vec::new();
    if let Some(r) = earlier.as_ref() {
        for f in &r.files {
            if wanted_exact.contains(f.path.as_str()) {
                continue;
            }
            if case_insensitive {
                if let (Some(dest), Some(next)) = (
                    dest.as_ref(),
                    wanted_folded.get(&manifest::fold_path(&f.path)),
                ) {
                    if update::same_entry(dest, &f.path, &next.path)? {
                        continue;
                    }
                }
            }
            retired_paths.push(f.path.as_str());
        }
    }
    let parts = open_parts_readonly(state_dir);
    let mut plan = Plan {
        app_id: app_id.to_string(),
        remote_root: place.root(app_id),
        build_id: manifest.build_id.clone(),
        nx_game_abi: manifest.nx_game_abi.clone(),
        files_total: manifest.files.len() as u64,
        bytes_total: manifest.total_bytes,
        files_present: 0,
        bytes_present: 0,
        files_partial: 0,
        bytes_partial: 0,
        files_missing: 0,
        bytes_to_fetch: 0,
        conflicts: Vec::new(),
        conflict_count: 0,
        bytes_free,
    };
    let note_conflict = |plan: &mut Plan, path: &str| {
        plan.conflict_count += 1;
        if plan.conflicts.len() < 100 {
            plan.conflicts.push(path.to_string());
        }
    };
    for entry in &manifest.files {
        let found = match &dest {
            Some(dest) => probe(dest, &entry.path)?,
            None => Found::Missing,
        };
        let mut under_retired = false;
        if let Some(dest) = dest.as_ref() {
            for &gone in &retired_paths {
                if update::path_under(dest, &entry.path, gone, case_insensitive)? {
                    under_retired = true;
                    break;
                }
            }
        }
        match found {
            Found::Entry(meta) if meta.kind == Kind::File => {
                let rec = match &recorded {
                    Some(lookup) => lookup.get(dest.as_ref(), &entry.path)?,
                    None => None,
                };
                if let Some(old) = rec {
                    if old.sig.sha256 != entry.sha256 && old.sig.size == meta.len {
                        // Recorded file replaced by this update (same size or different size):
                        // count as to-fetch, not present and not a conflict.
                    } else if meta.len == entry.size {
                        plan.files_present += 1;
                        plan.bytes_present += entry.size;
                        continue;
                    } else {
                        note_conflict(&mut plan, &entry.path);
                        continue;
                    }
                } else if meta.len == entry.size {
                    plan.files_present += 1;
                    plan.bytes_present += entry.size;
                    continue;
                } else {
                    note_conflict(&mut plan, &entry.path);
                    continue;
                }
            }
            Found::Blocked if under_retired => {}
            Found::Entry(_) | Found::Blocked => {
                note_conflict(&mut plan, &entry.path);
                continue;
            }
            Found::Missing => {}
        }
        let have = resumable(parts.as_ref(), entry);
        if have > 0 {
            plan.files_partial += 1;
            plan.bytes_partial += have;
        } else {
            plan.files_missing += 1;
        }
        plan.bytes_to_fetch += entry.size - have;
    }
    Ok(plan)
}

/// The answer to "is the game installed?" (`installed`), asked before a game starts: cheap, offline
/// and with no service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Installed {
    pub app_id: String,
    /// Every file the record names is a plain file at its recorded size, and no unfinished run of
    /// that same manifest is recorded. With `verified`, every recorded file also hashes to the
    /// `sha256` in the install record.
    pub ready: bool,
    /// A download in this process holds the state lock; the question was not answered, so ask
    /// again when it finishes.
    pub busy: bool,
    /// True only when the hash pass ran and every recorded file matched its record.
    pub verified: bool,
    /// The first recorded file that is missing or the wrong size, when one is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
    /// The first recorded file whose SHA-256 differs from the install record, when the hash pass
    /// ran and found one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<String>,
    /// Why the answer is not ready, for a person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// What `installed` says when a state folder or record is missing: one complete run adopts the
/// files and writes the record.
const ADOPT_HINT: &str =
    "this install has no ownership record; run one complete download to adopt the files";

/// Whether `app_id` is installed in `dest` with its state in `state_dir`, without a network and
/// without reading any recorded file's contents: only their kind and size are checked.
///
/// This is a port of ACNH-Universal's launch-time recover-then-check pattern (MIT, read at
/// `d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e`): `crates/cli/src/play.rs` recovers at every
/// play, and `app/src/build_actions.rs` asks whether the install is ready. `check_sizes` there
/// names the first file whose size is wrong; here the record (`installed.json`) supplies the
/// expected sizes and paths.
///
/// The state lock is taken first; a download in this process holding it answers `busy` without
/// waiting. An interrupted update (`update.json`) is finished or undone before the answer, as at
/// the start of every run; while its game folder is missing it is left as it is. `ready`
/// requires the record for this app id and destination, every recorded file a plain file at its
/// recorded size (reached through the engine's no-follow probe, never through a link), and no
/// unfinished run of that same manifest recorded in `session.json`. An older record left whole by an interrupted update still answers ready.
pub fn installed(app_id: &str, dest: &Path, state_dir: &Path) -> Result<Installed> {
    installed_checked(app_id, dest, state_dir, false)
}

/// Whether `app_id` is installed in `dest` with its state in `state_dir`, then hashes every
/// recorded file that passed the size check (SHA-256, streamed, through the no-follow probe,
/// never through a link) and compares it with the `sha256` in the install record. The first file
/// whose hash differs is named in `changed` and makes `ready` false; `verified` is true only when
/// the hash pass ran and every file matched. Offline and under the state lock, like `installed`.
/// Files that already failed the kind or size check are not hashed.
pub fn installed_verified(app_id: &str, dest: &Path, state_dir: &Path) -> Result<Installed> {
    installed_checked(app_id, dest, state_dir, true)
}

fn installed_checked(
    app_id: &str,
    dest: &Path,
    state_dir: &Path,
    verify: bool,
) -> Result<Installed> {
    manifest::check_app_id(app_id)?;
    let mut answer = Installed {
        app_id: app_id.to_string(),
        ready: false,
        busy: false,
        verified: false,
        missing: None,
        changed: None,
        hint: None,
    };
    let canonical_state = match std::fs::canonicalize(state_dir) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            answer.hint = Some(ADOPT_HINT.into());
            return Ok(answer);
        }
        Err(e) => return Err(io("cannot resolve", state_dir, e)),
    };
    let state = Dir::open(&canonical_state).map_err(|e| io("cannot open", &canonical_state, e))?;
    if !owned(&state)? {
        return Err(not_owned());
    }
    let _lock = match acquire(&state) {
        Ok(lock) => lock,
        Err(Error::Busy(_)) => {
            answer.busy = true;
            return Ok(answer);
        }
        Err(error) => return Err(error),
    };
    // Recover only when there is a journal: without one, no file contents are read.
    if state
        .stat(update::JOURNAL)
        .map_err(|e| io_in("cannot read", update::JOURNAL, e))?
        .is_some()
    {
        update::recover(&state, Some(app_id), &None)?;
    }
    let canonical_dest = match std::fs::canonicalize(dest) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            answer.hint = Some("the game folder is missing; run the download again".into());
            return Ok(answer);
        }
        Err(e) => return Err(io("cannot resolve", dest, e)),
    };
    let dest_id = canonical_dest.to_string_lossy().into_owned();
    let Some(record) = update::read_record(&state, app_id, &dest_id) else {
        answer.hint = Some(ADOPT_HINT.into());
        return Ok(answer);
    };
    if record.manifest_sha256.is_empty() {
        answer.hint = Some("an update has not finished; run the download again".into());
        return Ok(answer);
    }
    let dest_dir = Dir::open(&canonical_dest).ok();
    for file in &record.files {
        let intact = match &dest_dir {
            Some(dir) => match probe(dir, &file.path) {
                Ok(Found::Entry(meta)) => meta.kind == Kind::File && meta.len == file.sig.size,
                _ => false,
            },
            None => false,
        };
        if !intact {
            answer.missing = Some(file.path.clone());
            break;
        }
    }
    // A session for exactly this manifest that is not ready means a run was killed between
    // writing the record and marking it ready; the record still names a whole set, but the run
    // never finished. A session for another manifest is an interrupted update whose old set is
    // whole, and that set counts as installed.
    let pending_same_manifest = read_session(&state).is_some_and(|s| {
        !s.ready
            && s.app_id == app_id
            && s.dest == dest_id
            && s.manifest_sha256 == record.manifest_sha256
    });
    answer.ready = answer.missing.is_none() && !pending_same_manifest;
    if verify && answer.missing.is_none() {
        if let Some(dir) = &dest_dir {
            for file in &record.files {
                let matched = hash_recorded(dir, &file.path)
                    .ok()
                    .flatten()
                    .is_some_and(|(len, sha)| len == file.sig.size && sha == file.sig.sha256);
                if !matched {
                    answer.changed = Some(file.path.clone());
                    answer.ready = false;
                    break;
                }
            }
            if answer.changed.is_none() && answer.ready {
                answer.verified = true;
            }
        } else {
            answer.ready = false;
        }
    }
    Ok(answer)
}

/// SHA-256 and length of the plain file at `rel` under `dest`, reached without following a link
/// at any path component or the leaf. `None` when a component or the file is missing or is not a
/// plain entry.
fn hash_recorded(dest: &Dir, rel: &str) -> Result<Option<(u64, String)>> {
    let (folders, leaf) = segments(rel);
    let mut current: Option<Dir> = None;
    for folder in folders {
        let base = current.as_ref().unwrap_or(dest);
        match base.sub(folder, false) {
            Ok(next) => current = Some(next),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if is_not_plain(&e) => return Ok(None),
            Err(e) => return Err(io_in("cannot read", folder, e)),
        }
    }
    let base = match &current {
        Some(dir) => dir,
        None => dest,
    };
    match sha256_named(base, leaf) {
        Ok(pair) => Ok(Some(pair)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if is_not_plain(&e) => Ok(None),
        Err(e) => Err(io_in("cannot read", leaf, e)),
    }
}

/// Remove this library's staging for a state folder (the `.part` files and checkpoints), never
/// anything in the game folder and never in a folder the library does not own (one without its
/// ownership marker is refused with `destination_conflict`). The next run starts every
/// unfinished file again. An update a kill interrupted is finished or undone first; the
/// ownership record (`installed.json`, `placed.jsonl`) stays. While that update's game folder is
/// missing (deleted, or on a drive that is away) nothing is removed, since it may still need it
/// all, and the answer is `false`; it is `true` when no staging is left.
pub fn cleanup(state_dir: &Path) -> Result<bool> {
    let Ok(canonical) = std::fs::canonicalize(state_dir) else {
        return Ok(true);
    };
    let state = Dir::open(&canonical).map_err(|e| io("cannot open", &canonical, e))?;
    if !owned(&state)? {
        return Err(not_owned());
    }
    let _lock = acquire(&state)?;
    // An update a kill interrupted is finished (or undone) before its staged files go.
    if update::recover(&state, None, &None)? == update::Recovery::DestMissing {
        return Ok(false);
    }
    match state.sub("parts", false) {
        Ok(parts) => {
            let names = parts
                .names()
                .map_err(|e| io_in("cannot list", "parts", e))?;
            for name in names.iter().filter(|n| is_part_name(n)) {
                parts
                    .remove(name)
                    .map_err(|e| io_in("cannot remove", name, e))?;
            }
            drop(parts);
            // Only an empty folder goes; anything else in it is not ours to delete.
            let _ = state.remove_dir("parts");
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_in("cannot open", "parts", e)),
    }
    for name in [prepared::NAME, prepared::TEMP] {
        state
            .remove(name)
            .map_err(|e| io_in("cannot remove", name, e))?;
    }
    state
        .remove("session.json")
        .and_then(|_| state.sync())
        .map_err(|e| io_in("cannot remove", "session.json", e))?;
    Ok(true)
}

enum Fetched {
    Verified,
    /// The finished part did not match; carries whether it had resumed old bytes.
    Corrupt(bool),
    Stopped,
}

struct Run<'a> {
    source: &'a dyn GameSource,
    app_id: &'a str,
    dirs: Dirs,
    options: &'a Options,
    /// Where this run reads from; settled when the manifest is found (`load_manifest`).
    place: Place,
    stop: &'a AtomicBool,
    observe: &'a mut dyn FnMut(&Progress),
    progress: Progress,
    done_bytes: u64,
    downloaded_files: u64,
    skipped_files: u64,
    bytes_fetched: u64,
    /// Consecutive content-host failures of this session.
    watch: HostWatch,
    /// `placed.jsonl`, open while a first install publishes files one by one.
    placed: Option<File>,
}

impl Run<'_> {
    fn notify(&mut self, in_flight: u64) {
        self.progress.bytes_done = self.done_bytes + in_flight;
        (self.observe)(&self.progress);
    }

    /// Stop here like a killed process would, when a test asked for it.
    fn boundary(&self, at: Boundary) -> Result<()> {
        match &self.options.crash_at {
            Some(hook) if hook(at) => Err(Error::Io(format!("crash injected at {at:?}"))),
            _ => Ok(()),
        }
    }

    fn drop_partial(&self, rel: &str) {
        let _ = self.dirs.parts.remove(&part_name(rel));
        let _ = self.dirs.parts.remove(&json_name(rel));
    }

    fn finish(&mut self, entry: &Entry) {
        self.drop_partial(&entry.path);
        self.done_bytes += entry.size;
        self.progress.files_done += 1;
        self.notify(0);
    }

    /// Delete `.part` files and checkpoints that do not belong to this manifest, this service
    /// or a still-matching file. Only names this library makes are ever deleted.
    fn sweep(&self, manifest: &Manifest, reset_all: bool) {
        let wanted: HashMap<String, &Entry> = manifest
            .files
            .iter()
            .map(|e| (part_id(&e.path), e))
            .collect();
        let Ok(names) = self.dirs.parts.names() else {
            return;
        };
        let mut keep = HashSet::new();
        for name in &names {
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            let kept = !reset_all
                && wanted.get(id).is_some_and(|entry| {
                    self.dirs
                        .parts
                        .read_small(name, SMALL_MAX)
                        .ok()
                        .flatten()
                        .and_then(|b| serde_json::from_slice::<Partial>(&b).ok())
                        .is_some_and(|p| p.matches(entry))
                });
            if kept {
                keep.insert(format!("{id}.json"));
                keep.insert(format!("{id}.part"));
            }
        }
        for name in names {
            if is_part_name(&name) && !keep.contains(&name) {
                let _ = self.dirs.parts.remove(&name);
            }
        }
    }

    /// One validated chunk, `Ok(None)` when stopped while waiting. `expected` is the identity
    /// the earlier chunks came from. A source that reports another version
    /// (`Error::RemoteRevised`) is not retried: the same request would be refused again.
    fn fetch_chunk(
        &mut self,
        entry: &Entry,
        start: u64,
        len: u64,
        expected: Option<&str>,
    ) -> Result<Option<Chunk>> {
        let path = self.place.file_path(self.app_id, &entry.path);
        let source = self.source;
        retrying(source, &mut self.watch, self.options, self.stop, || {
            let answer = match source.fetch_matching(&path, start, len, expected) {
                Ok(answer) => answer,
                Err(Error::RemoteRevised(_)) => return Ok(Chunk::Revised),
                Err(Error::NotFound(_)) => {
                    return Err(Error::NotYetUploaded(format!(
                        "{} is not in the service folder{}",
                        entry.path,
                        hidden_hint(source)
                    )));
                }
                Err(other) => return Err(other),
            };
            validate(answer, start, len, entry.size).map(Chunk::Answer)
        })
    }

    /// Settle the `.part` against its checkpoint and open it for writing at `partial.durable`.
    /// A part that is a link, a folder, shorter than its checkpoint, or has another name
    /// (a hard link count above 1: the installed file may share its inode) is discarded, never
    /// written through.
    fn open_part(&self, name: &str, partial: &mut Partial) -> Result<File> {
        let parts = &self.dirs.parts;
        let read = |e| io_in("cannot read", name, e);
        let mut usable = match parts.stat(name).map_err(read)? {
            Some(md) if md.kind == Kind::File && md.nlink == 1 => {
                md.len >= partial.durable && partial.durable <= partial.size
            }
            Some(md) => {
                // A link, a folder or a shared inode where our file belongs: unlink the name
                // (the other name of a shared inode is untouched) and start the file again.
                if md.kind == Kind::Dir {
                    let _ = parts.remove_dir(name);
                } else {
                    parts.remove(name).map_err(read)?;
                }
                false
            }
            None => false,
        };
        for _ in 0..2 {
            if !usable {
                partial.durable = 0;
                partial.rev = None;
            }
            let created = parts.stat(name).map_err(read)?.is_none();
            let file = parts
                .open_rw(name, true)
                .map_err(|e| io_in("cannot open", name, e))?;
            if fsx::nlink(&file).map_err(read)? > 1 {
                // Raced: another name appeared between the check and the open.
                drop(file);
                parts.remove(name).map_err(read)?;
                usable = false;
                continue;
            }
            if created {
                parts.sync().map_err(read)?;
            }
            // Bytes past the durable offset may be torn or unsynced: cut them off.
            file.set_len(partial.durable)
                .map_err(|e| io_in("cannot resize", name, e))?;
            return Ok(file);
        }
        Err(conflict(
            &partial.path,
            "the staging file keeps another name",
        ))
    }

    /// The file changed (or cannot be bound to what is staged): drop the partial; the next run
    /// restarts this file. Retryable, code `remote_changed`.
    fn restart(&self, file: File, entry: &Entry, why: &str) -> Error {
        drop(file);
        self.drop_partial(&entry.path);
        Error::RemoteRevised(format!(
            "{} {why}; run again to fetch it from the start",
            entry.path
        ))
    }

    fn download(&mut self, entry: &Entry) -> Result<Fetched> {
        let part = part_name(&entry.path);
        let json = json_name(&entry.path);
        let mut partial = read_partial(&self.dirs.parts, &entry.path)
            .filter(|p| p.matches(entry))
            .unwrap_or_else(|| Partial::fresh(entry));
        let mut file = self.open_part(&part, &mut partial)?;
        let resumed = partial.durable > 0;
        // Before this file is fetched: room for the rest of it (free space can shrink mid-run).
        self.require_space(entry.size - partial.durable, &entry.path)?;
        self.notify(partial.durable);
        while partial.durable < entry.size {
            if self.stop.load(Ordering::SeqCst) {
                return Ok(Fetched::Stopped);
            }
            let len = self.options.chunk.min(entry.size - partial.durable);
            let expected = partial.rev.clone();
            let answer = match self.fetch_chunk(entry, partial.durable, len, expected.as_deref())? {
                None => return Ok(Fetched::Stopped),
                Some(Chunk::Answer(answer)) => answer,
                Some(Chunk::Revised) => {
                    return Err(self.restart(file, entry, "is a different version now"));
                }
            };
            // Identity is bound before a byte is appended. An answer without one cannot be
            // bound to bytes already held, and an answer with one cannot be bound to held
            // bytes that never had one: both fail closed and restart the file.
            match (&answer.identity, &partial.rev) {
                (Some(new), Some(old)) if new != old => {
                    return Err(self.restart(file, entry, "is a different version now"));
                }
                (Some(_), None) if partial.durable > 0 => {
                    return Err(self.restart(
                        file,
                        entry,
                        "now reports a version, but the bytes already held have none",
                    ));
                }
                (Some(new), _) => partial.rev = Some(new.clone()),
                (None, Some(_)) => {
                    return Err(self.restart(
                        file,
                        entry,
                        "was answered without its version, which the bytes already held need",
                    ));
                }
                (None, None) => {}
            }
            file.seek(SeekFrom::Start(partial.durable))
                .and_then(|_| file.write_all(&answer.body))
                .and_then(|_| file.sync_data())
                .map_err(|e| io_in("cannot write", &part, e))?;
            self.boundary(Boundary::ChunkSynced)?;
            partial.durable += answer.body.len() as u64;
            self.bytes_fetched += answer.body.len() as u64;
            if partial.durable < entry.size {
                write_json(&self.dirs.parts, &json, &partial)?;
                self.boundary(Boundary::Checkpointed)?;
            }
            self.notify(partial.durable);
        }
        file.sync_all()
            .map_err(|e| io_in("cannot sync", &part, e))?;
        drop(file);
        let reader = self
            .dirs
            .parts
            .open_read(&part)
            .map_err(|e| io_in("cannot read", &part, e))?;
        let Some((length, hash)) =
            sha256_stream(reader, self.stop).map_err(|e| io_in("cannot read", &part, e))?
        else {
            return Ok(Fetched::Stopped);
        };
        if length == entry.size && hash == entry.sha256 {
            Ok(Fetched::Verified)
        } else {
            self.drop_partial(&entry.path);
            Ok(Fetched::Corrupt(resumed))
        }
    }

    /// Refuse (`storage_full`) when the volume has fewer than `need` bytes free. An unknown
    /// figure checks nothing: a full disk then surfaces as the write error it is.
    fn require_space(&self, need: u64, what: &str) -> Result<()> {
        check_free_space(self.options, Path::new(&self.dirs.dest_id), need, what)
    }

    /// The bytes this run still has to fetch: every file not in the game folder yet, less what
    /// its checkpoint already holds. In an update, every added or replaced file (including one
    /// replaced at the same size, or placed under a retired file) is counted too.
    fn bytes_to_fetch(
        &self,
        manifest: &Manifest,
        earlier: Option<&Record>,
        case_insensitive: bool,
    ) -> Result<u64> {
        let recorded = earlier.map(|r| r.lookup(case_insensitive));
        let wanted_exact: HashSet<&str> = manifest.files.iter().map(|e| e.path.as_str()).collect();
        let wanted_folded: HashMap<String, &Entry> = if case_insensitive {
            manifest
                .files
                .iter()
                .map(|e| (manifest::fold_path(&e.path), e))
                .collect()
        } else {
            HashMap::new()
        };
        let mut retired_paths: Vec<&str> = Vec::new();
        if let Some(r) = earlier {
            for f in &r.files {
                if wanted_exact.contains(f.path.as_str()) {
                    continue;
                }
                if case_insensitive {
                    if let Some(next) = wanted_folded.get(&manifest::fold_path(&f.path)) {
                        if update::same_entry(&self.dirs.dest, &f.path, &next.path)? {
                            continue;
                        }
                    }
                }
                retired_paths.push(f.path.as_str());
            }
        }
        let mut need = 0u64;
        for entry in &manifest.files {
            let fetch = match probe(&self.dirs.dest, &entry.path)? {
                Found::Missing => true,
                Found::Entry(meta) => {
                    let rec = match &recorded {
                        Some(lookup) => lookup.get(Some(&self.dirs.dest), &entry.path)?,
                        None => None,
                    };
                    earlier.is_some()
                        && (meta.len != entry.size
                            || rec.is_some_and(|old| old.sig.sha256 != entry.sha256))
                }
                Found::Blocked => {
                    let mut under = false;
                    for &gone in &retired_paths {
                        if update::path_under(&self.dirs.dest, &entry.path, gone, case_insensitive)?
                        {
                            under = true;
                            break;
                        }
                    }
                    under
                }
            };
            if fetch {
                let have = resumable(Some(&self.dirs.parts), entry);
                need = need.saturating_add(entry.size - have);
            }
        }
        Ok(need)
    }

    /// Make `entry` present and verified. `false` when stopped on request.
    fn install(&mut self, entry: &Entry) -> Result<bool> {
        // A file that went missing from a locked folder has to be put back into it.
        if matches!(probe(&self.dirs.dest, &entry.path), Ok(Found::Missing)) {
            unlock_path(&self.dirs.dest, &entry.path);
        }
        let (parent, leaf) = parent_of(&self.dirs.dest, &entry.path)?;
        self.progress.current = Some(entry.path.clone());
        let read = |e| io_in("cannot read", &entry.path, e);
        match parent.stat(leaf).map_err(read)? {
            Some(md) if md.kind != Kind::File => {
                return Err(conflict(
                    &entry.path,
                    "something that is not a file is there",
                ));
            }
            Some(md) if md.len != entry.size => {
                return Err(conflict(&entry.path, "a file of another size is there"));
            }
            Some(_) => {
                self.notify(0);
                let file = parent.open_read(leaf).map_err(read)?;
                let Some((_, hash)) = sha256_stream(file, self.stop).map_err(read)? else {
                    return Ok(false);
                };
                if hash != entry.sha256 {
                    return Err(conflict(&entry.path, "a different file is there"));
                }
                // The bytes are the manifest's own, so the execute bit it names is safe to
                // apply: a copy that lost its mode (FAT, zip) must still launch.
                if entry.exec {
                    let mark = |e| io_in("cannot mark executable", &entry.path, e);
                    let file = parent.open_read(leaf).map_err(mark)?;
                    manifest::make_executable(&file).map_err(mark)?;
                }
                self.skipped_files += 1;
                self.finish(entry);
                return Ok(true);
            }
            None => {}
        }
        for attempt in 0..2 {
            match self.download(entry)? {
                Fetched::Stopped => return Ok(false),
                Fetched::Verified => break,
                Fetched::Corrupt(true) if attempt == 0 => continue,
                Fetched::Corrupt(_) => {
                    return Err(Error::IntegrityFailed(format!(
                        "{} does not match the manifest's size and SHA-256",
                        entry.path
                    )));
                }
            }
        }
        self.boundary(Boundary::Verified)?;
        self.publish(entry, &parent, leaf)?;
        self.boundary(Boundary::Published)?;
        self.downloaded_files += 1;
        self.finish(entry);
        Ok(true)
    }

    /// Move the verified part to its final name without replacing anything (`fsx::Dir::publish`:
    /// a no-replace rename, never an overwrite). The checkpoint goes first and durably, so a
    /// crash can never leave a checkpointed part that shares its inode with the installed file;
    /// a crash after that costs this one file's staging, not correctness.
    fn publish(&self, entry: &Entry, parent: &Dir, leaf: &str) -> Result<()> {
        let parts = &self.dirs.parts;
        let sync = |e| io_in("cannot sync", "the staging folder", e);
        parts.remove(&json_name(&entry.path)).map_err(sync)?;
        parts.sync().map_err(sync)?;
        self.boundary(Boundary::CheckpointRemoved)?;
        if entry.exec {
            let mark = |e| io_in("cannot mark executable", &entry.path, e);
            let file = parts.open_read(&part_name(&entry.path)).map_err(mark)?;
            manifest::make_executable(&file).map_err(mark)?;
        }
        // Durable before the move: a kill can never leave a placed file that is not noted.
        if let Some(log) = &self.placed {
            update::note_placed(log, entry)?;
            self.boundary(Boundary::Noted)?;
        }
        match parts.publish(&part_name(&entry.path), parent, leaf) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let same = sha256_named(parent, leaf)
                    .is_ok_and(|(length, hash)| length == entry.size && hash == entry.sha256);
                if same {
                    Ok(())
                } else {
                    Err(conflict(&entry.path, "a different file appeared meanwhile"))
                }
            }
            Err(e) if fsx::is_full(&e) => Err(disk_full("cannot move", &entry.path)),
            Err(e) => Err(Error::Io(format!(
                "cannot move {} into place without replacing anything: {e}",
                entry.path
            ))),
        }
    }
}

/// Fetch every file of `app_id` that is not yet in `dest`, resuming from `state_dir`.
///
/// Returns the final `Progress`: `Complete`, or `Cancelled` when `stop` was set (checked
/// between chunks, while hashing and while waiting to retry, so the stop lands after a durable
/// checkpoint and a later run continues). Any other end is an `Err`; the checkpoint stays for
/// the next run, and the observer is told `State::Error` first. `observe` is called after
/// every chunk and file.
pub fn run(
    source: &dyn GameSource,
    app_id: &str,
    dest: &Path,
    state_dir: &Path,
    options: &Options,
    stop: &AtomicBool,
    observe: &mut dyn FnMut(&Progress),
) -> Result<Progress> {
    run_report(source, app_id, dest, state_dir, options, stop, observe).map(|r| r.progress)
}

/// `run`, also saying how many files were fetched and how many were already there.
pub fn run_report(
    source: &dyn GameSource,
    app_id: &str,
    dest: &Path,
    state_dir: &Path,
    options: &Options,
    stop: &AtomicBool,
    observe: &mut dyn FnMut(&Progress),
) -> Result<Report> {
    manifest::check_app_id(app_id)?;
    options.layout.validate()?;
    let mut options = options.clone();
    options.chunk = options.chunk.clamp(1, MAX_CHUNK);
    // Judge the roots before any request. Recover an existing install under its lock before
    // reading the manifest; recovery needs no network and creates neither root. Keep that
    // lock through the run. Read and check the manifest before any download or root creation.
    judge_roots(dest, state_dir, &options.layout, &options.protected)?;
    let mut lock = None;
    let mut unfinished = None;
    let recovery = (|| {
        let canonical = match std::fs::canonicalize(state_dir) {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io("cannot resolve", state_dir, e)),
        };
        let state = Dir::open(&canonical).map_err(|e| io("cannot open", &canonical, e))?;
        if !owned(&state)? {
            return Err(not_owned());
        }
        lock = Some(acquire(&state)?);
        if update::recover(&state, Some(app_id), &options.crash_at)?
            == update::Recovery::DestMissing
        {
            unfinished = Some(state);
        }
        Ok(())
    })();
    if let Err(error) = recovery {
        let mut progress = Progress::new(app_id);
        progress.state = State::Error;
        observe(&progress);
        return Err(error);
    }
    let mut watch = HostWatch::default();
    // The observer still hears how a run that ends at the manifest ends, as it did when the
    // manifest was read inside the run: `error` for a failed read or a refusal, `cancelled`
    // for a stop (a C host's progress would otherwise stay `running`, then read `error`).
    let mut progress = Progress::new(app_id);
    let (manifest, place) = match load_manifest(source, app_id, &options, stop, &mut watch) {
        Ok(Some(found)) => found,
        Ok(None) => {
            progress.state = State::Cancelled;
            observe(&progress);
            return Ok(Report {
                progress,
                downloaded_files: 0,
                skipped_files: 0,
                bytes_fetched: 0,
            });
        }
        Err(error) => {
            progress.state = State::Error;
            observe(&progress);
            return Err(error);
        }
    };
    // Before the game folder is made again: next to an empty one the journal would read as an
    // update to finish there.
    if let Some(state) = unfinished {
        let aside = check_manifest_clear_of_saves(dest, &options.protected, &manifest)
            .and_then(|_| update::keep_aside(&state, &options.crash_at));
        if let Err(error) = aside {
            progress.state = State::Error;
            observe(&progress);
            return Err(error);
        }
    }
    let dirs = prepare(dest, state_dir, &options.layout, &options.protected)?;
    let _lock = match lock {
        Some(lock) => lock,
        None => acquire(&dirs.state)?,
    };
    let mut run = Run {
        source,
        app_id,
        dirs,
        options: &options,
        place,
        stop,
        observe,
        progress: Progress::new(app_id),
        done_bytes: 0,
        downloaded_files: 0,
        skipped_files: 0,
        bytes_fetched: 0,
        watch,
        placed: None,
    };
    let outcome = run.go(manifest);
    match &outcome {
        Ok(progress) => (run.observe)(progress),
        Err(_) => {
            run.progress.state = State::Error;
            (run.observe)(&run.progress);
        }
    }
    outcome.map(|progress| Report {
        progress,
        downloaded_files: run.downloaded_files,
        skipped_files: run.skipped_files,
        bytes_fetched: run.bytes_fetched,
    })
}

/// What `dest` holds of `manifest` without any network: files that already match the
/// manifest's size and SHA-256 (hashed), files with a resumable checkpoint, and bytes on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalStatus {
    pub files_total: u64,
    pub files_complete: u64,
    pub files_partial: u64,
    pub bytes_on_disk: u64,
    pub bytes_total: u64,
}

pub fn local_status(manifest: &Manifest, dest: &Path, state_dir: &Path) -> Result<LocalStatus> {
    let dest = open_existing(dest);
    let parts = open_parts_readonly(state_dir);
    let mut status = LocalStatus {
        files_total: manifest.files.len() as u64,
        files_complete: 0,
        files_partial: 0,
        bytes_on_disk: 0,
        bytes_total: manifest.total_bytes,
    };
    for entry in &manifest.files {
        let intact = match &dest {
            Some(dest) => match probe(dest, &entry.path)? {
                Found::Entry(meta) if meta.kind == Kind::File && meta.len == entry.size => {
                    existing_parent(dest, &entry.path).is_some_and(|(parent, leaf)| {
                        sha256_named(&parent, leaf).is_ok_and(|(_, hash)| hash == entry.sha256)
                    })
                }
                _ => false,
            },
            None => false,
        };
        if intact {
            status.files_complete += 1;
            status.bytes_on_disk += entry.size;
            continue;
        }
        let have = resumable(parts.as_ref(), entry);
        if have > 0 {
            status.files_partial += 1;
            status.bytes_on_disk += have;
        }
    }
    Ok(status)
}

/// Indices of `manifest.files` already present in `dest` as plain files (never through a link or
/// reparse point) with the exact manifest `size` and `sha256` that [`external::External::publish`]
/// will keep or adopt in place without a staged `.part` copy (#525).
///
/// Purely read-only: inspects `dest` and `state_dir` via `fsx::Dir` and never creates, links,
/// copies, moves, or modifies anything.
pub fn matching_in_dest(manifest: &Manifest, dest: &Path, state_dir: &Path) -> Result<Vec<usize>> {
    matching_in_dest_with_index(manifest, dest, state_dir, None).map(|(matched, _)| matched)
}

/// [`matching_in_dest`] that takes a file `index` vouches for (same size, modification time and
/// SHA-256 as `entry`) as matching without reading it, and also says how many files it did
/// read. The index is a hint (#531): use the answer to say what need not be fetched, never to
/// publish.
pub fn matching_in_dest_with_index(
    manifest: &Manifest,
    dest: &Path,
    state_dir: &Path,
    index: Option<&PreparedIndex>,
) -> Result<(Vec<usize>, usize)> {
    let Some(dest_dir) = open_existing(dest) else {
        return Ok((Vec::new(), 0));
    };
    let dest_id = std::fs::canonicalize(dest)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let state = open_existing(state_dir);
    let case_insensitive = state.as_ref().is_some_and(update::is_case_insensitive);
    let earlier = match &state {
        Some(s) => update::earlier_install(
            s,
            Some(&dest_dir),
            &dest_id,
            manifest,
            case_insensitive,
            true,
        )?,
        None => None,
    };
    let recorded = earlier.as_ref().map(|r| r.lookup(case_insensitive));
    let index = index.filter(|i| i.is_for(&manifest.app_id, &dest_id));

    let mut matched = Vec::new();
    let mut hashed = 0;
    for (at, entry) in manifest.files.iter().enumerate() {
        let Found::Entry(meta) = probe(&dest_dir, &entry.path)? else {
            continue;
        };
        if meta.kind != Kind::File || meta.len != entry.size {
            continue;
        }
        let rec = match &recorded {
            Some(lookup) => lookup.get(Some(&dest_dir), &entry.path)?,
            None => None,
        };
        if rec.is_some_and(|old| old.sig.sha256 != entry.sha256) {
            continue;
        }
        if case_insensitive {
            if let Some(on_disk) = update::actual_leaf(&dest_dir, &entry.path)? {
                if on_disk != segments(&entry.path).1 {
                    let valid_rename = rec.is_some_and(|r| {
                        r.sig.size == entry.size
                            && r.sig.sha256 == entry.sha256
                            && r.path != entry.path
                            && segments(&r.path).1 == on_disk
                    });
                    if !valid_rename {
                        continue;
                    }
                }
            }
        }
        if index.is_some_and(|i| i.vouches(entry, &meta)) {
            matched.push(at);
            continue;
        }
        let Some((parent, leaf)) = existing_parent(&dest_dir, &entry.path) else {
            continue;
        };
        hashed += 1;
        let Ok((len, hash)) = sha256_named(&parent, leaf) else {
            continue;
        };
        if len == entry.size && hash == entry.sha256 {
            matched.push(at);
        }
    }
    Ok((matched, hashed))
}

impl Run<'_> {
    fn go(&mut self, manifest: Manifest) -> Result<Progress> {
        self.progress.state = State::Running;
        (self.observe)(&self.progress);
        check_manifest_clear_of_saves(
            Path::new(&self.dirs.dest_id),
            &self.options.protected,
            &manifest,
        )?;
        self.progress.files_total = manifest.files.len() as u64;
        self.progress.bytes_total = manifest.total_bytes;
        let service = self.source.service();
        let layout = self.place.key();
        let mut reset_all = false;
        if let Some(old) = read_session(&self.dirs.state) {
            if old.app_id != self.app_id {
                return Err(Error::DestinationConflict(format!(
                    "this state folder belongs to another game ({})",
                    old.app_id
                )));
            }
            // Another service's identities (revisions) mean nothing here. Nor do partials
            // fetched from another remote location, or staged for another destination.
            reset_all =
                old.service != service || old.layout != layout || old.dest != self.dirs.dest_id;
        }
        self.sweep(&manifest, reset_all);
        let session = Session {
            version: 1,
            app_id: self.app_id.to_string(),
            service: service.to_string(),
            layout,
            dest: self.dirs.dest_id.clone(),
            manifest_sha256: manifest.digest.clone(),
            ready: false,
        };
        write_json(&self.dirs.state, "session.json", &session)?;
        self.notify(0);
        // An earlier complete run's record for another manifest makes this run an update, and
        // so do files an unfinished first install placed that this manifest does not name so,
        // and files of an interrupted update whose game folder was away and came back.
        let case_insensitive = update::is_case_insensitive(&self.dirs.state);
        let earlier = update::earlier_install(
            &self.dirs.state,
            Some(&self.dirs.dest),
            &self.dirs.dest_id,
            &manifest,
            case_insensitive,
            true,
        )?;
        // Before the first byte: the whole of what is still to fetch must fit.
        self.require_space(
            self.bytes_to_fetch(&manifest, earlier.as_ref(), case_insensitive)?,
            "the download",
        )?;
        if let Some(earlier) = earlier {
            return self.update(&manifest, &earlier, case_insensitive);
        }
        if update::read_record(&self.dirs.state, self.app_id, &self.dirs.dest_id).is_none() {
            self.placed = Some(update::open_placed(
                &self.dirs.state,
                self.app_id,
                &self.dirs.dest_id,
            )?);
        }
        for entry in &manifest.files {
            if self.stop.load(Ordering::SeqCst) || !self.install(entry)? {
                return Ok(self.stopped());
            }
        }
        self.boundary(Boundary::BeforeReady)?;
        let earlier = update::read_record(&self.dirs.state, self.app_id, &self.dirs.dest_id);
        let mut record = Record::of(self.app_id, &self.dirs.dest_id, &manifest);
        record.read_only = lock_mark(self.options, earlier.as_ref(), &self.dirs.dest_id);
        write_json(&self.dirs.state, update::RECORD, &record)?;
        self.placed = None;
        update::forget_placed(&self.dirs.state)?;
        write_json(
            &self.dirs.state,
            "session.json",
            &Session {
                ready: true,
                ..session
            },
        )?;
        self.lock(&record)?;
        Ok(self.completed())
    }

    /// Lock the ready install when `record` says so. A failure is the run's only when the host
    /// asked this run for the lock: an earlier run's mark never fails a later one.
    fn lock(&self, record: &Record) -> Result<()> {
        let locked = lock_install(&self.dirs.dest, record);
        if self.options.read_only {
            locked
        } else {
            Ok(())
        }
    }

    fn stopped(&mut self) -> Progress {
        self.progress.state = State::Cancelled;
        self.progress.clone()
    }

    fn completed(&mut self) -> Progress {
        self.progress.state = State::Complete;
        self.progress.current = None;
        self.notify(0);
        self.progress.clone()
    }

    /// An update over the install `earlier` recorded: stage every new or changed file, then
    /// commit them all under a journal (docs/assets.md "Updates over an earlier install").
    fn update(
        &mut self,
        manifest: &Manifest,
        earlier: &Record,
        case_insensitive: bool,
    ) -> Result<Progress> {
        let owned = earlier.lookup(case_insensitive);
        // What the earlier install had and this manifest drops, while it is still ours. Found
        // first: a retired file may be the folder a new file goes in. On a case-insensitive
        // volume, a file kept under another spelling is never retired only when the volume
        // itself treats the two paths as the same filesystem entry.
        let wanted_exact: HashSet<&str> = manifest.files.iter().map(|e| e.path.as_str()).collect();
        let wanted_folded: HashMap<String, &Entry> = if case_insensitive {
            manifest
                .files
                .iter()
                .map(|e| (manifest::fold_path(&e.path), e))
                .collect()
        } else {
            HashMap::new()
        };
        let mut retired = Vec::new();
        for gone in &earlier.files {
            if wanted_exact.contains(gone.path.as_str()) {
                continue;
            }
            if case_insensitive {
                if let Some(next) = wanted_folded.get(&manifest::fold_path(&gone.path)) {
                    if update::same_entry(&self.dirs.dest, &gone.path, &next.path)? {
                        continue;
                    }
                }
            }
            if self.near_saves(&gone.path)? {
                continue;
            }
            if update::look(&self.dirs.dest, &gone.path)? == Look::File(gone.sig.clone()) {
                retired.push(Step {
                    path: gone.path.clone(),
                    old_path: None,
                    action: Action::Retire,
                    old: Some(gone.sig.clone()),
                    new: None,
                });
            }
        }
        let retiring: Vec<&str> = retired.iter().map(|s| s.path.as_str()).collect();
        let mut steps = Vec::new();
        for entry in &manifest.files {
            if self.stop.load(Ordering::SeqCst) {
                return Ok(self.stopped());
            }
            // Under a folder that is a retired file now: it moves out before this moves in.
            let mut under_retired = false;
            for &gone in &retiring {
                if update::path_under(&self.dirs.dest, &entry.path, gone, case_insensitive)? {
                    under_retired = true;
                    break;
                }
            }
            let recorded = owned.get(Some(&self.dirs.dest), &entry.path)?;
            match self.stage(entry, recorded, under_retired, case_insensitive)? {
                Staged::Stopped => return Ok(self.stopped()),
                Staged::Kept => {}
                Staged::Step(step) => steps.push(step),
            }
        }
        steps.extend(retired);
        self.boundary(Boundary::Staged)?;
        // Before anything is written or moved, so a failed copy stops the update here.
        let safety = if steps.is_empty() {
            None
        } else {
            update::Safety::take(
                &self.dirs.state_path,
                Path::new(&self.dirs.dest_id),
                &self.options.protected,
            )?
        };
        // The game folder came back with other files than the record names. Recovery takes a
        // record of the journal's own manifest for a finished commit, so it goes first.
        if update::read_record(&self.dirs.state, self.app_id, &self.dirs.dest_id)
            .is_some_and(|r| r.manifest_sha256 == manifest.digest)
        {
            write_json(&self.dirs.state, update::RECORD, earlier)
                .and_then(|_| self.boundary(Boundary::Reopened))
                .map_err(|e| update::name_copy(safety.as_ref(), e))?;
        }
        let mut to = Record::of(self.app_id, &self.dirs.dest_id, manifest);
        to.read_only = lock_mark(self.options, Some(earlier), &self.dirs.dest_id);
        let journal = update::Journal {
            version: 1,
            app_id: self.app_id.to_string(),
            from: earlier.manifest_sha256.clone(),
            to,
            steps,
            safety,
        };
        update::Swap {
            dest: &self.dirs.dest,
            state: &self.dirs.state,
            parts: &self.dirs.parts,
            crash_at: &self.options.crash_at,
            case_insensitive,
        }
        .commit(&journal)?;
        // The install is complete and recorded whatever the count says: lock it first.
        let counted = update::recount(&self.dirs.dest, &journal);
        let locked = self.lock(&journal.to);
        counted?;
        locked?;
        Ok(self.completed())
    }

    /// One file of an update: kept as it is, queued as a case-only rename, or fetched and staged
    /// (verified, executable when the manifest says so, and checkpointed as complete) for the
    /// commit.
    fn stage(
        &mut self,
        entry: &Entry,
        recorded: Option<&update::Owned>,
        under_retired: bool,
        case_insensitive: bool,
    ) -> Result<Staged> {
        self.progress.current = Some(entry.path.clone());
        self.notify(0);
        let new = Sig::of(entry);
        let (action, old, old_path) = match update::look(&self.dirs.dest, &entry.path)? {
            Look::File(here) if here == new => {
                if case_insensitive {
                    if let Some(on_disk) = update::actual_leaf(&self.dirs.dest, &entry.path)? {
                        if on_disk != segments(&entry.path).1 {
                            let Some(rec) = recorded.filter(|r| {
                                r.sig == here
                                    && r.path != entry.path
                                    && segments(&r.path).1 == on_disk
                            }) else {
                                return Err(conflict(
                                    &entry.path,
                                    "a file with another letter case is there, and not the one the earlier install left",
                                ));
                            };
                            if entry.exec {
                                let (parent, leaf) = parent_of(&self.dirs.dest, &entry.path)?;
                                let mark = |e| io_in("cannot mark executable", &entry.path, e);
                                let file = parent.open_read(leaf).map_err(mark)?;
                                manifest::make_executable(&file).map_err(mark)?;
                            }
                            self.skipped_files += 1;
                            self.finish(entry);
                            return Ok(Staged::Step(Step {
                                path: entry.path.clone(),
                                old_path: Some(rec.path.clone()),
                                action: Action::Rename,
                                old: Some(here),
                                new: Some(new),
                            }));
                        }
                    }
                }
                if entry.exec {
                    let (parent, leaf) = parent_of(&self.dirs.dest, &entry.path)?;
                    let mark = |e| io_in("cannot mark executable", &entry.path, e);
                    let file = parent.open_read(leaf).map_err(mark)?;
                    manifest::make_executable(&file).map_err(mark)?;
                }
                self.skipped_files += 1;
                self.finish(entry);
                return Ok(Staged::Kept);
            }
            Look::File(here) if recorded.is_some_and(|r| r.sig == here) => {
                let old_path = recorded
                    .filter(|r| r.path != entry.path)
                    .map(|r| r.path.clone());
                (Action::Replace, Some(here), old_path)
            }
            Look::Missing => (Action::Add, None, None),
            Look::Other if under_retired => (Action::Add, None, None),
            Look::File(_) => {
                return Err(conflict(
                    &entry.path,
                    "a different file is there, and not the one the earlier install left",
                ));
            }
            Look::Other => {
                return Err(conflict(
                    &entry.path,
                    "something that is not a file is there",
                ));
            }
        };
        for attempt in 0..2 {
            match self.download(entry)? {
                Fetched::Stopped => return Ok(Staged::Stopped),
                Fetched::Verified => break,
                Fetched::Corrupt(true) if attempt == 0 => continue,
                Fetched::Corrupt(_) => {
                    return Err(Error::IntegrityFailed(format!(
                        "{} does not match the manifest's size and SHA-256",
                        entry.path
                    )));
                }
            }
        }
        let part = part_name(&entry.path);
        if entry.exec {
            let mark = |e| io_in("cannot mark executable", &entry.path, e);
            let file = self.dirs.parts.open_read(&part).map_err(mark)?;
            manifest::make_executable(&file).map_err(mark)?;
        }
        // Complete: a stop or a kill before the commit keeps it, and the next run re-hashes it.
        write_json(
            &self.dirs.parts,
            &json_name(&entry.path),
            &Partial {
                durable: entry.size,
                ..Partial::fresh(entry)
            },
        )?;
        self.downloaded_files += 1;
        self.done_bytes += entry.size;
        self.progress.files_done += 1;
        self.notify(0);
        Ok(Staged::Step(Step {
            path: entry.path.clone(),
            old_path,
            action,
            old,
            new: Some(new),
        }))
    }

    /// Whether `rel` is in or above a protected (saves) folder: an update never moves it.
    fn near_saves(&self, rel: &str) -> Result<bool> {
        let probe = Manifest {
            app_id: self.app_id.to_string(),
            files: vec![Entry {
                path: rel.to_string(),
                size: 0,
                sha256: String::new(),
                exec: false,
            }],
            build_id: None,
            nx_game_abi: None,
            total_bytes: 0,
            digest: String::new(),
        };
        Ok(check_manifest_clear_of_saves(
            Path::new(&self.dirs.dest_id),
            &self.options.protected,
            &probe,
        )
        .is_err())
    }
}

/// Lock the install `record` describes (#497): the manifest's files, then the folders that
/// hold nothing else (`readonly::lock_set`). Only plain files and folders that are there are
/// touched, through no-follow handles. A folder in or above a protected folder gets its
/// owner's write back first, if an earlier run locked it before that folder was protected.
/// Every entry is tried; the first failure is returned.
/// A record that does not ask for it, or `keep` of none, locks nothing.
fn lock_install(dest: &Dir, record: &Record) -> Result<()> {
    let Some(keep) = &record.read_only else {
        return Ok(());
    };
    let files: Vec<&str> = record.files.iter().map(|f| f.path.as_str()).collect();
    let mut listings = HashMap::new();
    for folder in files.iter().flat_map(|f| readonly::above(f)) {
        if listings.contains_key(folder) {
            continue;
        }
        let Some((parent, leaf)) = existing_parent(dest, folder) else {
            continue;
        };
        // A folder with a name that is not text holds something that is not the manifest's:
        // without a listing it is never locked.
        if let Ok(Some(names)) = parent.sub(leaf, false).and_then(|dir| dir.names_if_text()) {
            listings.insert(folder.to_string(), names);
        }
    }
    let mut failed = Ok(());
    // A folder an earlier run locked before a protected folder was named in or below it.
    for rel in readonly::open_set(&files, keep) {
        let Some((parent, leaf)) = existing_parent(dest, &rel) else {
            continue;
        };
        if !matches!(parent.stat(leaf), Ok(Some(meta)) if meta.kind == Kind::Dir) {
            continue;
        }
        if let Err(e) = parent.set_read_only(leaf, false) {
            failed = failed.and(Err(io_in("cannot unlock", &rel, e)));
        }
    }
    let (files, folders) = readonly::lock_set(&files, &listings, keep);
    for (rel, kind) in files
        .iter()
        .map(|f| (f, Kind::File))
        .chain(folders.iter().map(|f| (f, Kind::Dir)))
    {
        let Some((parent, leaf)) = existing_parent(dest, rel) else {
            continue;
        };
        if !matches!(parent.stat(leaf), Ok(Some(meta)) if meta.kind == kind) {
            continue;
        }
        if let Err(e) = parent.set_read_only(leaf, true) {
            failed = failed.and(Err(io_in("cannot lock", rel, e)));
        }
    }
    failed
}

/// Give the owner write back on `rel` and on every folder above it in `dest`, before the engine
/// moves or removes something there. Best effort: what cannot be unlocked fails at the move
/// with its own error. What is writable already, or not there, is not touched.
fn unlock_path(dest: &Dir, rel: &str) {
    let (folders, leaf) = segments(rel);
    let Ok(mut current) = dest.try_clone() else {
        return;
    };
    for folder in folders {
        let _ = current.set_read_only(folder, false);
        match current.sub(folder, false) {
            Ok(next) => current = next,
            Err(_) => return,
        }
    }
    let _ = current.set_read_only(leaf, false);
}

/// What a record says about locking: `None` not to, else the protected folders inside the game
/// folder, which stay writable. Set by the run's option or by an earlier record, so an install
/// once locked stays locked.
fn lock_mark(options: &Options, earlier: Option<&Record>, dest_id: &str) -> Option<Vec<String>> {
    let earlier = earlier.and_then(|r| r.read_only.as_ref());
    if !options.read_only && earlier.is_none() {
        return None;
    }
    let mut keep: BTreeSet<String> = earlier.into_iter().flatten().cloned().collect();
    let dest = Path::new(dest_id);
    for saves in &options.protected {
        let saves = fsx::resolve_lenient(saves).unwrap_or_else(|_| saves.clone());
        if within(&saves, dest) {
            let rel: Vec<_> = saves
                .components()
                .skip(dest.components().count())
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            if !rel.is_empty() {
                keep.insert(rel.join("/"));
            }
        }
    }
    Some(keep.into_iter().collect())
}

/// What `stage` did with one file.
enum Staged {
    Kept,
    Step(Step),
    Stopped,
}

#[cfg(test)]
mod storage_full_tests {
    use super::*;

    #[test]
    fn a_write_refused_by_a_full_volume_is_storage_full_not_io() {
        let full = || std::io::Error::from(std::io::ErrorKind::StorageFull);
        for error in [
            io_in("cannot write", "0123.part", full()),
            io("cannot create", Path::new("game"), full()),
        ] {
            assert_eq!(error.code(), "storage_full", "{error:?}");
            assert_eq!(error.class(), Class::Fatal);
            assert!(error.to_string().contains("out of space"), "{error}");
        }
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(io_in("cannot write", "0123.part", other).code(), "io");
    }
}
