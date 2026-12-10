// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/core/src/hub/publish.rs, MIT; see NOTICE): the copied-build layout, the newest-two
// pruning and the stable resume folder. Changes here: the store is `<hub>/<app-id>/<os>/<build>/`
// with the gamefiles v1 `manifest.json` written last, the build folder is the manifest digest's
// first 16 hex digits, and files are copied through save-relay's manifest validator and a
// no-link copy instead of ACNH's bundle text.
//! Publishing a prepared build on a hub (`<hub>/<app-id>/<os>/<build>/manifest.json` beside its
//! files, the layout a later `serve` reads) and choosing the newest one. The newest two builds of
//! one app and OS stay; publishing the same files again changes nothing.

use crate::error::{Error, Result};
use crate::gamefiles::manifest::{self, Entry, Manifest, Mode};
use crate::gamefiles::{HostOs, MANIFEST_MAX_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many published builds of one app and OS stay on the hub: the newest and the one before it.
const KEEP_BUILDS: usize = 2;

/// The manifest's name in a build folder, written last so a half-published build is never read
/// as ready.
const MANIFEST: &str = "manifest.json";

/// The small publish record beside the manifest: when the build was published, so the hub keeps
/// the newest two even though a v1 manifest carries no time of its own.
const BUILD_RECORD: &str = "hub-build.json";

/// The copy buffer: a file is streamed, never read into memory whole.
const BUFFER: usize = 64 * 1024;

/// How old a `.publishing-*` folder must be before a publish treats it as a leftover of a
/// killed publish and removes it: younger, it may belong to a publish running now.
const LEFTOVER: Duration = Duration::from_secs(24 * 60 * 60);

/// What one publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The build folder on the hub (`<hub>/<app-id>/<os>/<build name>`).
    pub build_dir: PathBuf,
    /// The build folder's name: 16 lowercase hex digits from the manifest digest.
    pub build_name: String,
    pub files_total: u64,
    pub bytes_total: u64,
    /// SHA-256 of the exact `manifest.json` bytes in the build folder.
    pub manifest_digest: String,
    /// Build folders this publish removed (the oldest beyond the newest two).
    pub pruned: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BuildRecord {
    #[serde(rename = "published-at")]
    published_at: u64,
}

/// A 16-lowercase-hex build folder name (ACNH's rule). Only names this matches are ever served
/// or pruned.
pub fn is_build_name(name: &str) -> bool {
    name.len() == 16
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Publish the prepared folder `from` for `app_id` and `os` into `hub_dir`, under
/// `<hub_dir>/<app_id>/<os>/<build>/`: every payload is copied, the hub's own logs are left out,
/// and `manifest.json` is written last. When `from` brings its own `manifest.json`, every listed
/// file's size and SHA-256 is checked while copying; without one, the manifest writer scans the
/// folder. A failure leaves no build folder behind: the staging folder and the `<app-id>` and
/// `<app-id>/<os>` folders this publish made are removed again. A killed publish cannot clean up
/// after itself, so at the start of a publish the `.publishing-*` folders of this app and OS
/// whose last change is older than 24 hours are removed; a younger one may belong to a publish
/// running now and is kept. The newest two builds of this app and OS are kept.
pub fn publish(
    hub_dir: &Path,
    app_id: &str,
    os: HostOs,
    from: &Path,
    build_id: Option<&str>,
) -> Result<Published> {
    manifest::check_app_id(app_id)?;
    let label = build_id.map(str::to_string);
    // A build id is only a label: it may hold characters a folder name cannot, so it never
    // becomes one; the folder name comes from the manifest digest.
    manifest::check_label("build_id", &label)?;
    require_dir(from)?;

    let (manifest, manifest_bytes) = read_manifest(from, app_id, &label)?;
    let build_name: String = manifest.digest.chars().take(16).collect();
    if !is_build_name(&build_name) {
        return Err(Error::Hub("the manifest digest is not hex".into()));
    }

    // Every listed file is a plain file inside plain folders, checked before anything is copied
    // so a link or a missing file fails with nothing written.
    for entry in &manifest.files {
        check_source(from, &entry.path)?;
    }

    let app_dir = hub_dir.join(app_id);
    let app_os = app_dir.join(os.token());
    let dest = app_os.join(&build_name);

    // A killed publish cannot clean up after itself, and staging names are unique per call, so
    // no running publish will ever remove its leftover: `.publishing-*` folders whose last
    // change is older than 24 hours go; younger ones may belong to a publish running now.
    clear_old_staging(&app_os);

    // Publishing the same files again changes nothing: the build folder is already there.
    if is_same_build(&dest, &manifest.digest) {
        return Ok(Published {
            build_dir: dest,
            build_name,
            files_total: manifest.files.len() as u64,
            bytes_total: manifest.total_bytes,
            manifest_digest: manifest.digest,
            pruned: Vec::new(),
        });
    }

    // The staging folder is unique per call (the process id plus a counter): a folder already
    // under `.publishing-<build_name>` belongs to another publish and is left alone.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let staging = app_os.join(format!(
        ".publishing-{build_name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));

    // The hub root, `<app-id>` and `<app-id>/<os>` are made one at a time and remembered: a
    // failed publish removes the folders it made, innermost first, and only those.
    let mut created: Vec<PathBuf> = Vec::new();
    let made = (|| -> Result<()> {
        for dir in [hub_dir.to_path_buf(), app_dir.clone(), app_os.clone()] {
            match fs::create_dir(&dir) {
                Ok(()) => created.push(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&dir)?;
                    if !meta.is_dir() || is_link(&meta) {
                        return Err(Error::Hub("a build folder is not a plain directory".into()));
                    }
                }
                // The hub root may sit under missing folders: `create_dir_all` makes the whole
                // chain. The two folders below it were just made above, so they never hit this.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir_all(&dir)?;
                    created.push(dir);
                }
                Err(e) => return Err(e.into()),
            }
        }
        make_dir(&staging)?;
        for entry in &manifest.files {
            copy_verified(from, &staging, entry)?;
        }
        let record = BuildRecord {
            published_at: now_millis(),
        };
        write_json(&staging.join(BUILD_RECORD), &record)?;
        // Last, after every file is copied and verified.
        write_new(&staging.join(MANIFEST), &manifest_bytes)?;
        // The name may be taken: a concurrent publish of this exact build finished while we
        // copied and put the build folder in place. Then our staging is redundant and the
        // build folder stays; only a different build in the way is replaced.
        match fs::rename(&staging, &dest) {
            Ok(()) => Ok(()),
            Err(_) if is_same_build(&dest, &manifest.digest) => {
                let _ = fs::remove_dir_all(&staging);
                Ok(())
            }
            Err(_) => {
                fs::remove_dir_all(&dest)?;
                fs::rename(&staging, &dest)?;
                Ok(())
            }
        }
    })();
    if let Err(error) = made {
        let _ = fs::remove_dir_all(&staging);
        for dir in created.iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        return Err(error);
    }

    let pruned = prune(&app_os, app_id, &build_name);
    Ok(Published {
        build_dir: dest,
        build_name,
        files_total: manifest.files.len() as u64,
        bytes_total: manifest.total_bytes,
        manifest_digest: manifest.digest,
        pruned,
    })
}

/// Remove the `.publishing-*` folders in `app_os` whose last change (the folder's modified time)
/// is older than [`LEFTOVER`]: leftovers of publishes that were killed, which no running publish
/// will ever remove. A folder younger than that may belong to a publish running now and is kept;
/// a link is never followed and never removed; any other name is never touched. Best effort: a
/// folder that cannot be removed is left alone and the publish goes on. Each removal prints one
/// line to stderr naming the folder, without a path.
fn clear_old_staging(app_os: &Path) {
    let Ok(entries) = fs::read_dir(app_os) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(".publishing-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        // Only plain folders: a link is never followed, and a `.publishing-*` file is not a
        // staging folder of this hub.
        if !meta.is_dir() || is_link(&meta) {
            continue;
        }
        let Some(modified) = meta.modified().ok() else {
            continue;
        };
        // When in doubt it is kept: only a folder certainly older than the limit goes, so a
        // staging folder of a publish running now (or one whose time cannot be read) stays.
        if !now.duration_since(modified).is_ok_and(|age| age > LEFTOVER) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            eprintln!("removed the leftover staging folder {name}");
        }
    }
}

/// The newest valid build of `app_id` and `os` on the hub, or `None` when there is none. Newest
/// is the `published-at` recorded at publish (falling back to the folder's modification time);
/// a build whose `manifest.json` does not parse is skipped.
pub fn newest(hub_dir: &Path, app_id: &str, os: HostOs) -> Result<Option<PathBuf>> {
    manifest::check_app_id(app_id)?;
    let app_os = hub_dir.join(app_id).join(os.token());
    let entries = match fs::read_dir(&app_os) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut ours: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_build_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || is_link(&meta) {
            continue;
        }
        ours.push((published_at(&path).unwrap_or(0), name, path));
    }
    ours.sort();
    for (_, _, path) in ours.into_iter().rev() {
        if valid_build(&path, app_id) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The build in `from`: its own `manifest.json` (verified as it is copied) when it brings one,
/// else a manifest scanned from the folder and written here.
fn read_manifest(from: &Path, app_id: &str, label: &Option<String>) -> Result<(Manifest, Vec<u8>)> {
    let path = from.join(MANIFEST);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(Error::Hub("manifest.json is not a plain file".into()));
            }
            let bytes = read_bounded(&path)?;
            let manifest = manifest::parse(&bytes, app_id)?;
            refuse_hub_logs(&manifest)?;
            Ok((manifest, bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let manifest = Manifest::scan_with(
                from,
                app_id,
                label.as_deref(),
                None,
                Mode::Standard,
                &HashMap::new(),
            )?;
            let bytes = manifest.to_json()?.into_bytes();
            refuse_hub_logs(&manifest)?;
            Ok((manifest, bytes))
        }
        Err(e) => Err(e.into()),
    }
}

/// A folder-supplied manifest may not list the hub's own logs: the writer never scans them, so
/// a manifest that names them was not written by this hub.
fn refuse_hub_logs(manifest: &Manifest) -> Result<()> {
    for entry in &manifest.files {
        if names_hub_log(&entry.path) {
            return Err(Error::Hub(format!(
                "a manifest may not list the hub's own logs: {}",
                shown(&entry.path)
            )));
        }
    }
    Ok(())
}

/// Whether a payload path is the hub's own (a top-level `logs/` folder, a top-level `*.log` /
/// `*.log.prev` file, or the manifest). The rule is `manifest::is_skipped_entry`'s.
fn names_hub_log(path: &str) -> bool {
    if path
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("logs"))
    {
        return true;
    }
    if path.contains('/') {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".log") || lower.ends_with(".log.prev") || lower.starts_with("manifest.json")
}

/// Copy one listed file into the staging folder, streaming it and checking its size and SHA-256
/// as it goes, so a file that changed after the scan (or a folder-supplied manifest that lies)
/// fails the publish before the manifest is written.
///
/// The pre-flight `check_source` and the `File::open` below are separate steps, so a local
/// source folder mutated in between is a TOCTOU window (the one `gamefiles::manifest::collect_files`
/// has too). A file that changed after its check still fails the size or SHA-256 comparison
/// below; closing the window entirely would mean handle-relative opens (`gamefiles::fsx::Dir`)
/// or rechecking type and size on the opened handle.
fn copy_verified(from: &Path, staging: &Path, entry: &Entry) -> Result<()> {
    let mut target = staging.to_path_buf();
    let parts: Vec<&str> = entry.path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        target.push(part);
        if i + 1 < parts.len() {
            make_dir(&target)?;
        }
    }
    let mut source = File::open(from.join(&entry.path))
        .map_err(|e| Error::Hub(format!("{}: {e}", entry.path)))?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|e| Error::Hub(format!("{}: {e}", entry.path)))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; BUFFER];
    let mut size = 0u64;
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > entry.size {
            return Err(Error::Hub(format!("{} grew during publish", entry.path)));
        }
        hasher.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
    if size != entry.size {
        return Err(Error::Hub(format!(
            "{} is {size} bytes, the manifest says {}",
            entry.path, entry.size
        )));
    }
    if hex(&hasher.finalize()) != entry.sha256 {
        return Err(Error::Hub(format!(
            "{} changed during publish (sha256 mismatch)",
            entry.path
        )));
    }
    if entry.exec {
        manifest::make_executable(&out)?;
    }
    out.sync_all()?;
    Ok(())
}

/// Check, before anything is copied, that `rel` names a plain file that a plain folder holds: a
/// link or a non-file anywhere on the way fails here.
fn check_source(from: &Path, rel: &str) -> Result<()> {
    let mut path = from.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        let meta = fs::symlink_metadata(&path)
            .map_err(|_| Error::Hub(format!("a build file is missing: {rel}")))?;
        if is_link(&meta) {
            return Err(Error::Hub(format!("a build file is a link: {rel}")));
        }
        if i + 1 < parts.len() {
            if !meta.is_dir() {
                return Err(Error::Hub(format!(
                    "a build folder is not a plain directory: {rel}"
                )));
            }
        } else if !meta.is_file() {
            return Err(Error::Hub(format!(
                "a build file is not a plain file: {rel}"
            )));
        }
    }
    Ok(())
}

/// Best effort: the newest two valid builds of this app and OS stay. Only valid builds rank
/// toward those two: a broken build folder is not counted and is left alone (never deleted).
/// Only folders this module named (16 hex digits) are ever considered, the just-published one is
/// never removed, and a valid build is never removed while fewer than two valid builds exist.
/// `pruned` lists only the folders that were actually deleted.
fn prune(app_os: &Path, app_id: &str, keep_name: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(app_os) else {
        return Vec::new();
    };
    let mut ours: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_build_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || is_link(&meta) {
            continue;
        }
        // A broken build folder is left alone: it neither takes one of the two kept slots nor
        // becomes a candidate for deletion.
        if !valid_build(&path, app_id) {
            continue;
        }
        ours.push((published_at(&path).unwrap_or(0), name, path));
    }
    ours.sort();
    let mut surplus = ours.len().saturating_sub(KEEP_BUILDS);
    let mut pruned = Vec::new();
    for (_, name, path) in ours {
        if surplus == 0 {
            break;
        }
        if name == keep_name {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            pruned.push(name);
            surplus -= 1;
        }
    }
    pruned
}

/// The publish time of a build folder: the `published-at` in its `hub-build.json`, else the
/// folder's modification time in milliseconds since the Unix epoch.
fn published_at(build: &Path) -> Option<u64> {
    if let Ok(bytes) = fs::read(build.join(BUILD_RECORD)) {
        if let Ok(record) = serde_json::from_slice::<BuildRecord>(&bytes) {
            return Some(record.published_at);
        }
    }
    let modified = fs::symlink_metadata(build).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// Whether `dest` is this exact build already published: a plain folder whose `manifest.json`
/// hashes to `digest`.
fn is_same_build(dest: &Path, digest: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(dest) else {
        return false;
    };
    if !meta.is_dir() || is_link(&meta) {
        return false;
    }
    manifest::sha256_file(&dest.join(MANIFEST)).is_ok_and(|found| found == digest)
}

/// Whether a build folder holds a manifest that parses for `app_id`.
fn valid_build(build: &Path, app_id: &str) -> bool {
    let path = build.join(MANIFEST);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && !is_link(&meta) => {}
        _ => return false,
    }
    match fs::read(&path) {
        Ok(bytes) => manifest::parse(&bytes, app_id).is_ok(),
        Err(_) => false,
    }
}

fn read_bounded(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|e| Error::Hub(format!("cannot read manifest.json: {e}")))?
        .take((MANIFEST_MAX_BYTES as u64) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MANIFEST_MAX_BYTES {
        return Err(Error::ManifestInvalid(
            "manifest.json is longer than 4 MiB".into(),
        ));
    }
    Ok(bytes)
}

fn require_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !is_link(&meta) => Ok(()),
        Ok(_) => Err(Error::Hub("a build folder is not a plain directory".into())),
        Err(e) => Err(Error::Hub(format!("cannot read the build folder: {e}"))),
    }
}

fn make_dir(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if meta.is_dir() && !is_link(&meta) {
                Ok(())
            } else {
                Err(Error::Hub("a build folder is not a plain directory".into()))
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| Error::Hub(format!("cannot write the publish record: {e}")))?;
    write_new(path, &bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A symbolic link, or a Windows junction or other reparse point.
fn is_link(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || is_reparse_point(meta)
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

/// A short path for a message, without control characters.
fn shown(path: &str) -> String {
    path.chars().filter(|c| !c.is_control()).take(80).collect()
}
