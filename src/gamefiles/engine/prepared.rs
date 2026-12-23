//! `<state_dir>/prepared-index.json` (#531): the size, modification time and SHA-256 of the
//! installed files, so that a second hub pull need not read them all again before it says which
//! files it has. It is a hint and nothing more: only the have-list trusts it, and
//! [`super::external::External::publish`] hashes every file before it adopts or keeps it. An
//! entry that is wrong (same size and time, other bytes) makes that publication fail, which
//! removes the index, so the next pull reads the files again.

use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const NAME: &str = "prepared-index.json";
pub(super) const TEMP: &str = "prepared-index.json.tmp";

/// A longer index is neither written nor read. An item is a manifest entry and one number.
const MAX_BYTES: usize = 2 * MANIFEST_MAX_BYTES;

/// A file this new is left out: another write in the same tick of a coarse file system clock
/// (2 s on FAT) would not change its modification time.
const SETTLE: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
struct Item {
    path: String,
    size: u64,
    mtime_ns: i64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    version: u32,
    app_id: String,
    dest: String,
    files: Vec<Item>,
}

/// The index of one state folder, as read.
pub struct PreparedIndex {
    app_id: String,
    dest: String,
    files: HashMap<String, Item>,
}

impl PreparedIndex {
    /// The index in `state_dir`, or `None` when there is none that can be read: missing, not a
    /// plain file, too long, damaged or of another version. Never an error.
    pub fn read(state_dir: &Path) -> Option<PreparedIndex> {
        let bytes = open_existing(state_dir)?
            .read_small(NAME, MAX_BYTES)
            .ok()??;
        let stored: Stored = serde_json::from_slice(&bytes).ok()?;
        (stored.version == 1).then(|| PreparedIndex {
            app_id: stored.app_id,
            dest: stored.dest,
            files: stored
                .files
                .into_iter()
                .map(|item| (item.path.clone(), item))
                .collect(),
        })
    }

    /// Whether it was written for this game and this game folder.
    pub(super) fn is_for(&self, app_id: &str, dest_id: &str) -> bool {
        self.app_id == app_id && self.dest == dest_id
    }

    /// Whether the plain file `meta` at `entry`'s path still has the size and modification time
    /// it had when it held `entry`'s bytes.
    pub(super) fn vouches(&self, entry: &Entry, meta: &Meta) -> bool {
        self.files.get(&entry.path).is_some_and(|item| {
            item.size == entry.size
                && meta.len == entry.size
                && item.sha256 == entry.sha256
                && meta.mtime_ns == Some(item.mtime_ns)
        })
    }
}

/// Write the index after a complete publication of `manifest` into `dest`, from a fresh stat of
/// each file. `started` is when the publication began to hash: a file changed since then, or
/// shortly before, is left out. A failure is not the caller's: the index is only a hint.
pub(super) fn write(
    state: &Dir,
    dest: &Dir,
    dest_id: &str,
    manifest: &Manifest,
    started: SystemTime,
) {
    let settled = started
        .checked_sub(SETTLE)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|t| i64::try_from(t.as_nanos()).ok());
    let Some(settled) = settled else {
        return remove(state);
    };
    let files = manifest
        .files
        .iter()
        .filter_map(|entry| match probe(dest, &entry.path) {
            Ok(Found::Entry(meta)) if meta.kind == Kind::File && meta.len == entry.size => meta
                .mtime_ns
                .filter(|&mtime| mtime <= settled)
                .map(|mtime_ns| Item {
                    path: entry.path.clone(),
                    size: entry.size,
                    mtime_ns,
                    sha256: entry.sha256.clone(),
                }),
            _ => None,
        })
        .collect();
    let stored = Stored {
        version: 1,
        app_id: manifest.app_id.clone(),
        dest: dest_id.to_string(),
        files,
    };
    match serde_json::to_vec(&stored) {
        Ok(bytes) if bytes.len() <= MAX_BYTES => {
            let _ = state.write_atomic(NAME, &bytes);
        }
        _ => remove(state),
    }
}

/// Remove the index, if it can be.
pub(super) fn remove(state: &Dir) {
    let _ = state.remove(NAME);
    let _ = state.sync();
}
