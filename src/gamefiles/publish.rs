//! `save-relay game-files publish` (#328): put a prepared folder on the service through
//! `Remote::publish_file`, skip the files already there with the same size and SHA-256, and write
//! `manifest.json` last so a partial upload is never read as ready. The loop is
//! provider-neutral: Dropbox (#349), Google Drive (#384) and Nextcloud (#385) bring their own
//! upload behind `Remote::publish_file`, and nothing here names a service.

use crate::error::{Error, Result};
use crate::gamefiles::manifest::{self, Manifest, Mode};
use crate::gamefiles::{HostOs, Layout, Place};
use crate::remote::{ensure_dir, Precondition, Remote, RemoteEntry};
use crate::scan::HashingReader;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::Path;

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
    layout.validate()?;
    let place = match layout {
        Layout::Standard => Place::Os(os),
        Layout::Legacy { root } => Place::Legacy(root.clone()),
        Layout::Flat | Layout::Inline { .. } => {
            return Err(Error::Usage(
                "publish writes the standard or a legacy layout, not this one".into(),
            ));
        }
    };
    let mode = match layout {
        Layout::Legacy { root } => Mode::Legacy { root },
        _ => Mode::Standard,
    };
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
