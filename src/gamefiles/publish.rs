//! `save-relay game-files publish` (#328): put a prepared folder on the service through
//! `Remote::publish_file`, skip the files already there with the same size and SHA-256, and write
//! `manifest.json` last so a partial upload is never read as ready. The loop is
//! provider-neutral: Dropbox (#349), Google Drive (#384) and Nextcloud (#385) bring their own
//! upload behind `Remote::publish_file`, and nothing here names a service.
//!
//! `publish_into_folder` (#508) is the other way in: it lays the same files out in a folder a
//! sync client already uploads (Dropbox, Nextcloud), with no request at all.

use crate::error::{Error, Result};
use crate::gamefiles::manifest::{self, Manifest, Mode};
use crate::gamefiles::swap;
use crate::gamefiles::{HostOs, Layout, Place};
use crate::remote::{ensure_dir, Precondition, Remote, RemoteEntry};
use crate::scan::HashingReader;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The resume record's name in the app's `<os>` folder. It is not a payload path (no manifest
/// lists it) and is removed once the manifest is committed.
const RECORD: &str = ".publishing.json";

/// One file the current publish already put on the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordFile {
    path: String,
    size: u64,
    sha256: String,
}

/// The resume record: the files uploaded so far for one manifest digest. It is only checked
/// against sizes later, so it must not be on the service while a file it does not describe is
/// being uploaded: the record of another manifest, or one that lists the file, is deleted first.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    manifest_digest: String,
    #[serde(default)]
    files: Vec<RecordFile>,
}

/// What one publish did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The folder on the service the files went into (`<root>`).
    pub remote_root: String,
    /// The `Remote` path of the manifest written last.
    pub manifest_path: String,
    pub files_total: u64,
    pub files_uploaded: u64,
    pub files_skipped: u64,
    pub bytes_total: u64,
    pub bytes_uploaded: u64,
}

/// Where a publish writes under `layout`, and the rules its manifest passes.
fn place_of(layout: &Layout, os: HostOs) -> Result<(Place, Mode<'_>)> {
    layout.validate()?;
    match layout {
        Layout::Standard => Ok((Place::Os(os), Mode::Standard)),
        Layout::Legacy { root } => Ok((Place::Legacy(root.clone()), Mode::Legacy { root })),
        Layout::Flat | Layout::Inline { .. } => Err(Error::Usage(
            "publish writes the standard or a legacy layout, not this one".into(),
        )),
    }
}

/// Publish the files under `folder` that `manifest` lists, in path order, then `manifest.json`
/// last. `layout` is the host's choice: [`Layout::Standard`] for `game-files/<app-id>/<os>/`, or
/// the allowlisted [`Layout::Legacy`] root. The layout and paths are validated before any
/// remote call (a caller can edit `Manifest`'s public fields). An empty file is uploaded as an
/// empty file. A file whose size and SHA-256 are already recorded, or listed by a published
/// manifest of this exact digest, is skipped. Each upload is hashed while it is read, so a
/// file that changed in place (same size) fails before the manifest is written. A resume record
/// that cannot be read, or deleted when it has to be, fails the publish before that upload.
pub fn publish(
    remote: &dyn Remote,
    folder: &Path,
    manifest: &Manifest,
    layout: &Layout,
    os: HostOs,
    progress: &mut dyn FnMut(&str),
) -> Result<Published> {
    // A Rust caller may pass an unvalidated `Layout`; validate it before any remote call.
    let (place, mode) = place_of(layout, os)?;
    // Use the same validator as the downloader, and bind the record to the exact JSON that
    // will be published, even when the supplied manifest was parsed from differently spaced JSON.
    let json = manifest.to_json()?;
    let manifest = manifest::parse_with(json.as_bytes(), &manifest.app_id, mode)?;
    let root = place.root(&manifest.app_id);
    let manifest_path = place
        .manifest_path(&manifest.app_id)
        .ok_or_else(|| Error::Usage("publish needs a remote manifest path".into()))?;
    let record_path = format!("{root}/{RECORD}");

    ensure_dir(remote, &root)?;

    // What is already there: the resume record for this exact manifest, and a published
    // manifest of this exact digest. A file counts as present only with both its size and its
    // SHA-256 matching.
    let mut known: HashMap<String, (u64, String)> = HashMap::new();
    // `foreign`: a record is there that is not this manifest's. `recorded`: what ours lists.
    let mut foreign = false;
    let mut recorded: HashSet<String> = HashSet::new();
    match remote.get(&record_path) {
        Ok((bytes, _)) => match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) if record.manifest_digest == manifest.digest => {
                for file in record.files {
                    recorded.insert(file.path.clone());
                    known.insert(file.path, (file.size, file.sha256));
                }
            }
            _ => foreign = true,
        },
        Err(Error::NotFound(_)) => {}
        Err(error) => return Err(error),
    }
    let mut ready = match remote.get(&manifest_path) {
        Ok((bytes, _)) => {
            if let Ok(published) = manifest::parse_with(&bytes, &manifest.app_id, mode) {
                if published.digest == manifest.digest {
                    for entry in published.files {
                        known.insert(entry.path, (entry.size, entry.sha256));
                    }
                }
            }
            true
        }
        Err(Error::NotFound(_)) => false,
        Err(error) => return Err(error),
    };

    let mut record = Record {
        manifest_digest: manifest.digest.clone(),
        files: Vec::new(),
    };
    let mut done = Published {
        remote_root: root.clone(),
        manifest_path: manifest_path.clone(),
        files_total: manifest.files.len() as u64,
        files_uploaded: 0,
        files_skipped: 0,
        bytes_total: manifest.total_bytes,
        bytes_uploaded: 0,
    };

    // The folders that hold payload files, made once each, and the folders already listed to
    // confirm a skipped file is still there (one `list` per folder).
    let mut made: HashSet<String> = HashSet::new();
    let mut listings: HashMap<String, Vec<RemoteEntry>> = HashMap::new();
    for entry in &manifest.files {
        let remote_path = place.file_path(&manifest.app_id, &entry.path);
        let (parent, name) = match remote_path.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", remote_path.as_str()),
        };
        let known_match = known
            .get(&entry.path)
            .is_some_and(|(size, sha256)| *size == entry.size && *sha256 == entry.sha256);
        // A recorded match only counts if the file is still on the service at the same size; a
        // file deleted or truncated there since the record was written is uploaded again.
        let still_there = known_match
            && listing(remote, &mut listings, parent)?
                .iter()
                .any(|child| !child.is_dir && child.name == name && child.size == entry.size);
        if still_there {
            record.files.push(RecordFile {
                path: entry.path.clone(),
                size: entry.size,
                sha256: entry.sha256.clone(),
            });
            done.files_skipped += 1;
            progress(&format!(
                "skipped {} ({} bytes, unchanged)",
                entry.path, entry.size
            ));
            continue;
        }
        // A record that would vouch for other bytes than this upload's goes first (#863).
        if foreign || recorded.contains(&entry.path) {
            match remote.delete(&record_path) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            foreign = false;
            recorded.clear();
        }
        // An earlier manifest must stop advertising readiness before any payload is replaced,
        // including a repair of an unchanged build whose recorded file is missing.
        if ready {
            match remote.delete(&manifest_path) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            ready = false;
        }
        if let Some(parent) = parent_of(&remote_path) {
            if made.insert(parent.to_string()) {
                ensure_dir(remote, parent)?;
            }
        }
        let local = folder.join(&entry.path);
        let file = File::open(&local).map_err(|e| Error::Io(format!("{}: {e}", entry.path)))?;
        let size = file.metadata()?.len();
        if size != entry.size {
            return Err(Error::Io(format!(
                "{} is {} bytes, the manifest says {}",
                entry.path, size, entry.size
            )));
        }
        progress(&format!(
            "uploading {} ({:.2} MB)...",
            entry.path,
            entry.size as f64 / 1_000_000.0
        ));
        // Hash the bytes as the upload reads them: a file may have changed in place
        // after the scan (same size).
        let mut reader = HashingReader::new(file);
        remote.publish_file(&remote_path, &mut reader, entry.size)?;
        if reader.finish(entry.size).as_deref() != Some(entry.sha256.as_str()) {
            return Err(Error::Io(format!(
                "{} changed during publish (sha256 mismatch)",
                entry.path
            )));
        }
        record.files.push(RecordFile {
            path: entry.path.clone(),
            size: entry.size,
            sha256: entry.sha256.clone(),
        });
        write_record(remote, &record_path, &record)?;
        done.files_uploaded += 1;
        done.bytes_uploaded += entry.size;
    }

    // Last, so a partial upload is never read as ready.
    remote.put(&manifest_path, json.as_bytes(), &Precondition::Any)?;
    // Best effort: a leftover record of this manifest agrees with what was just published, and
    // a publish of another manifest deletes it before its first upload.
    let _ = remote.delete(&record_path);
    Ok(done)
}

/// How often a removal or rename in a synced folder is tried, and the wait between two tries:
/// about five seconds for the sync client to let go.
pub const FOLDER_TRIES: u32 = 50;
/// See `FOLDER_TRIES`.
pub const FOLDER_WAIT: Duration = Duration::from_millis(100);

/// What one publish into a synced folder did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedFolder {
    /// The folder under the synced folder, as `Published::remote_root`.
    pub remote_root: String,
    /// The manifest, relative to the synced folder.
    pub manifest_path: String,
    /// The folder on disk that now holds the game.
    pub target: PathBuf,
    pub files_total: u64,
    pub bytes_total: u64,
    /// The old copy could not be removed; the new one is in place.
    pub warnings: Vec<String>,
}

/// Put the files under `folder` that `manifest` lists into `into`, the app folder a sync client
/// uploads, in the layout `publish` writes. The copy is built in `<os>.new` beside the target,
/// each file checked against the manifest, `manifest.json` written last, and then swapped into
/// place (`swap::swap_into_place`), replacing the whole `<os>` folder. Sync clutter is left out
/// of the manifest. Every step can be killed and run again: the old copy stays whole, in the
/// target or in `<os>.old`, until the new one is in place. A link at the target, `<os>.new` or
/// `<os>.old` is refused. `tries` and `wait` bound each removal and rename.
///
/// The caller judges `into` (which service it belongs to, what it overlaps).
#[allow(clippy::too_many_arguments)]
pub fn publish_into_folder(
    folder: &Path,
    manifest: &Manifest,
    layout: &Layout,
    os: HostOs,
    into: &Path,
    tries: u32,
    wait: Duration,
) -> Result<PublishedFolder> {
    let (place, mode) = place_of(layout, os)?;
    let files = manifest
        .files
        .iter()
        .filter(|entry| {
            let name = entry.path.rsplit('/').next().unwrap_or(&entry.path);
            !swap::is_sync_clutter(name, cfg!(windows))
        })
        .cloned()
        .collect();
    let manifest = Manifest::new_with(
        &manifest.app_id,
        manifest.build_id.as_deref(),
        manifest.nx_game_abi.as_deref(),
        files,
        mode,
    )?;
    let root = place.root(&manifest.app_id);
    let manifest_path = place
        .manifest_path(&manifest.app_id)
        .ok_or_else(|| Error::Usage("publish needs a remote manifest path".into()))?;
    let target = under(into, &root);
    let beside = |suffix: &str| {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        target.with_file_name(name)
    };
    let (new, old) = (beside(".new"), beside(".old"));
    for path in [&target, &new, &old] {
        match fs::symlink_metadata(path) {
            Ok(meta) if manifest::is_link(&meta) || !meta.is_dir() => {
                return Err(Error::DestinationConflict(format!(
                    "{} is a link or a file, not a folder; remove it first",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(format!("{}: {error}", path.display()))),
        }
    }
    // Before the copy, so that one that fails below leaves the live folder where the sync client and the
    // downloader look for it.
    swap::restore_parked(&target, &old, tries, wait)?;
    swap::remove_tree_retrying(&new, tries, wait)?;

    let mut payload = None;
    for entry in &manifest.files {
        let remote_path = place.file_path(&manifest.app_id, &entry.path);
        let relative = remote_path
            .strip_prefix(&format!("{root}/"))
            .ok_or_else(|| Error::Usage("a payload path outside its layout".into()))?;
        let copy = under(&new, relative);
        payload.get_or_insert_with(|| {
            under(
                &new,
                relative.strip_suffix(entry.path.as_str()).unwrap_or(""),
            )
        });
        copy_checked(&folder.join(&entry.path), &copy, entry)?;
    }
    // Last, so a half-built copy never holds a manifest.
    manifest.write_over(&new, payload.as_deref().unwrap_or(&new), mode)?;
    let warnings = swap::swap_into_place(&new, &target, &old, tries, wait)?;
    Ok(PublishedFolder {
        remote_root: root,
        manifest_path,
        target,
        files_total: manifest.files.len() as u64,
        bytes_total: manifest.total_bytes,
        warnings,
    })
}

/// `base` with each segment of the `/`-separated `relative` appended.
fn under(base: &Path, relative: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    path.extend(relative.split('/').filter(|segment| !segment.is_empty()));
    path
}

/// Copy one payload file (a clone where the file system can) and check the copy's size and
/// SHA-256, so a source that changed since the scan never reaches the manifest.
fn copy_checked(source: &Path, copy: &Path, entry: &manifest::Entry) -> Result<()> {
    let failed = |e: std::io::Error| Error::Io(format!("{}: {e}", entry.path));
    let meta = fs::symlink_metadata(source).map_err(failed)?;
    if manifest::is_link(&meta) || !meta.is_file() {
        return Err(Error::Io(format!("{}: not a regular file", entry.path)));
    }
    if let Some(parent) = copy.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    fs::copy(source, copy).map_err(failed)?;
    // A read-only source gives a read-only copy, which a later publish could not remove
    // everywhere.
    manifest::set_writable(copy).map_err(failed)?;
    // On disk before the manifest is, and before the old copy goes: the hash below may be read
    // from memory. Windows flushes only through a handle that can write.
    fs::OpenOptions::new()
        .write(true)
        .open(copy)
        .and_then(|file| file.sync_all())
        .map_err(failed)?;
    let size = fs::metadata(copy).map_err(failed)?.len();
    if size != entry.size || manifest::sha256_file(copy)? != entry.sha256 {
        return Err(Error::Io(format!(
            "{} changed during publish (size or sha256 mismatch)",
            entry.path
        )));
    }
    Ok(())
}

/// What a mirrored publish did: the primary's result and the second cloud's, each written the
/// same way `publish` writes one cloud.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirroredPublished {
    pub primary: Published,
    pub secondary: Published,
}

/// Publish the same prepared folder to the primary and then to the second cloud, each with its
/// `manifest.json` written last, so either cloud alone holds a complete, installable game. The
/// primary is published first; its error is returned and nothing is sent to the second. A failed
/// second cloud leaves the primary complete and installable, and a rerun skips what each cloud
/// already has because `publish` resumes from its own `.publishing.json` and published manifest.
pub fn publish_mirrored(
    primary: &dyn Remote,
    secondary: &dyn Remote,
    folder: &Path,
    manifest: &Manifest,
    layout: &Layout,
    os: HostOs,
    progress: &mut dyn FnMut(&str),
) -> Result<MirroredPublished> {
    let primary = publish(primary, folder, manifest, layout, os, &mut *progress)?;
    let secondary = publish(secondary, folder, manifest, layout, os, &mut *progress)?;
    Ok(MirroredPublished { primary, secondary })
}

/// Write the resume record after one uploaded file.
fn write_record(remote: &dyn Remote, path: &str, record: &Record) -> Result<()> {
    let bytes = serde_json::to_vec(record)
        .map_err(|e| Error::Io(format!("cannot write the publishing record: {e}")))?;
    remote.put(path, &bytes, &Precondition::Any)?;
    Ok(())
}

fn parent_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

/// The direct children of `dir`, listed once per folder and cached. A folder that does not
/// exist (`Error::NotFound`) is empty; any other listing error propagates.
fn listing<'a>(
    remote: &dyn Remote,
    cache: &'a mut HashMap<String, Vec<RemoteEntry>>,
    dir: &str,
) -> Result<&'a [RemoteEntry]> {
    use std::collections::hash_map::Entry;
    let entries = match cache.entry(dir.to_string()) {
        Entry::Occupied(occupied) => occupied.into_mut(),
        Entry::Vacant(vacant) => {
            let listed = match remote.list(dir) {
                Ok(entries) => entries,
                Err(Error::NotFound(_)) => Vec::new(),
                Err(error) => return Err(error),
            };
            vacant.insert(listed)
        }
    };
    Ok(entries.as_slice())
}
