//! Copying one whole history entry of one game from one cloud to another (X5, ADR 0012): the
//! destination gets the complete, checked entry under `history/`, or nothing. The reconcile pass
//! (X6) is built on it. Every file is streamed through `Remote::get_to` into scratch and uploaded
//! with `Remote::put_file`, so a save over `STREAM_THRESHOLD` is never held whole (K5). The
//! incoming folder is moved into place only once every file is there; `state.json` is never
//! written here (that is X6's job).

use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::scan::{hash_bytes, FileEntry, HashingWriter, SaveSet};
use crate::transfer::RECORD;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// What `copy_entry` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyReport {
    pub files: u32,
    pub bytes: u64,
    pub skipped: bool,
}

/// Copy `history/<entry>/` of `game` from `from` to `to`.
///
/// An entry the destination already lists under `history/` is skipped and nothing is touched. The
/// entry folder is walked on `from` (the file list, the card sidecar and its picture are copied
/// too, so the copy never relies on the list). Every file the list names is checked against its
/// recorded size and SHA-256 as it is read; a mismatch leaves the destination without the entry.
/// Files go to `incoming/mirror-<entry>/` and the whole folder is moved to `history/<entry>/`
/// only when every file is there. On any error the incoming folder is deleted (best effort) and
/// the error returned; `history/` is never touched until the move.
pub fn copy_entry(
    from: &dyn Remote,
    to: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    scratch: &Path,
) -> Result<CopyReport> {
    let history = layout.history_dir(game);
    if history_lists(to, &history, entry)? {
        return Ok(CopyReport {
            files: 0,
            bytes: 0,
            skipped: true,
        });
    }
    let entry_dir = layout.entry_dir(game, entry);
    let record_path = format!("{entry_dir}/{RECORD}");
    let (record, _) = from.get(&record_path)?;
    let set: SaveSet = serde_json::from_slice(&record)
        .map_err(|error| Error::Io(format!("{record_path}: {error}")))?;
    let files = walk(from, &entry_dir)?;
    let incoming = layout.incoming_dir(game, &format!("mirror-{entry}"));
    let copied = copy_files(from, to, &entry_dir, &incoming, &files, &set, scratch).and_then(
        |(files, bytes)| {
            ensure_dir(to, &history)?;
            to.move_to(&incoming, &entry_dir)?;
            Ok((files, bytes))
        },
    );
    match copied {
        Ok((files, bytes)) => Ok(CopyReport {
            files,
            bytes,
            skipped: false,
        }),
        Err(error) => {
            let _ = to.delete(&incoming);
            Err(error)
        }
    }
}

/// Whether `history/` on `to` already lists `entry`; a folder that is not there lists nothing.
fn history_lists(to: &dyn Remote, history: &str, entry: &str) -> Result<bool> {
    match to.list(history) {
        Ok(entries) => Ok(entries.iter().any(|listed| listed.name == entry)),
        Err(Error::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Upload every file under `entry_dir` to `incoming/<relative path>`, checking each file the list
/// names against its recorded size and SHA-256. Returns how many files were copied and their
/// total size. A listed file that is not in the folder cannot match its list.
fn copy_files(
    from: &dyn Remote,
    to: &dyn Remote,
    entry_dir: &str,
    incoming: &str,
    files: &BTreeMap<String, u64>,
    set: &SaveSet,
    scratch: &Path,
) -> Result<(u32, u64)> {
    let mut count = 0;
    let mut bytes = 0;
    for (path, size) in files {
        let relative = strip_prefix(path, entry_dir);
        let expected = set.files.iter().find(|file| file.path == relative);
        copy_file(from, to, path, incoming, relative, *size, expected, scratch)?;
        count += 1;
        bytes += *size;
    }
    for file in &set.files {
        if !files.contains_key(&format!("{entry_dir}/{}", file.path)) {
            return Err(mismatch(&file.path));
        }
    }
    Ok((count, bytes))
}

/// Copy one file: stream it into `scratch` (bounded by the recorded size for a listed file, so a
/// longer answer is a mismatch), check a listed file's size and hash, then upload it from scratch
/// with `Remote::put_file`.
#[allow(clippy::too_many_arguments)]
fn copy_file(
    from: &dyn Remote,
    to: &dyn Remote,
    path: &str,
    incoming: &str,
    relative: &str,
    size: u64,
    expected: Option<&FileEntry>,
    scratch: &Path,
) -> Result<()> {
    // One file per call, so two copies into the same scratch folder (one process, many threads)
    // never write the same name; the guard removes it whatever the outcome.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let scratch_path = ScratchFile(scratch.join(format!(
        "{}-{}",
        hash_bytes(relative.as_bytes()),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )));
    let handle = File::create(&scratch_path.0)?;
    let mut writer = HashingWriter::new(BufWriter::new(handle));
    let max = expected.map_or(size, |file| file.size);
    match from.get_to(path, &mut writer, max) {
        Ok(_) => {}
        Err(Error::TooLarge(_)) => return Err(mismatch(relative)),
        Err(error) => return Err(error),
    }
    let (buffered, hash) = writer.finish();
    buffered.into_inner().map_err(|error| error.into_error())?;
    if let Some(file) = expected {
        if size != file.size || hash != file.sha256 {
            return Err(mismatch(relative));
        }
    }
    let remote_path = format!("{incoming}/{relative}");
    if let Some(parent) = parent_of(&remote_path) {
        ensure_dir(to, parent)?;
    }
    let mut source = File::open(&scratch_path.0)?;
    to.put_file(&remote_path, &mut source, size, &Precondition::Any)?;
    Ok(())
}

/// A scratch file that is deleted when it goes out of scope.
struct ScratchFile(PathBuf);

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A file whose bytes do not match its file list entry.
fn mismatch(path: &str) -> Error {
    Error::Io(format!("{path} does not match its file list"))
}

/// Every file under `root` on the cloud, as a full remote path to its size. A folder missing on
/// the cloud (`Error::NotFound`) is empty; any other listing error propagates. Sorted by path.
fn walk(remote: &dyn Remote, root: &str) -> Result<BTreeMap<String, u64>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        let entries = match remote.list(&dir) {
            Ok(entries) => entries,
            Err(Error::NotFound(_)) => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let path = join(&dir, &entry.name);
            if entry.is_dir {
                stack.push(path);
            } else {
                files.insert(path, entry.size);
            }
        }
    }
    Ok(files)
}

fn strip_prefix<'a>(path: &'a str, root: &str) -> &'a str {
    path.strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(path)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn parent_of(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}
