//! A verified safety copy of a folder (#496 step 1): `copy_verified` stages a copy under
//! `root`, reads every file back and compares it with the source, then renames the
//! staging folder into place under `root/<stamp>` (`-2`, `-3`, ... while that name is
//! taken). `prune` drops staging leftovers and keeps only the newest `keep` copies;
//! `count_files` counts the regular files below a folder. Pure std plus
//! `crate::{Error, Result}`; no new crate.

use crate::error::{Error, Result};
use crate::stamp::entry_stamp;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// How many copies a root keeps (the "fewer after" check of #496 uses it).
pub const GAMEFILES_SAFETY_KEEP: usize = 10;

/// The prefix of the staging folder names: `root/.backup-staging-<stamp>`.
const STAGING: &str = ".backup-staging-";

/// An `Error::Io` whose text names the path and the cause.
fn io_error(path: &Path, error: io::Error) -> Error {
    Error::Io(format!("safety copy {}: {error}", path.display()))
}

/// The `Error::Io` for an entry that is not a plain folder or file.
fn not_plain(path: &Path) -> Error {
    io_error(path, io::Error::other("not a plain folder or file"))
}

/// Copy the folder at `source` into a new folder under `root`: the copy is built in
/// `root/.backup-staging-<stamp>` (a staging folder left by a killed run is cleared
/// first), every file is copied and then read back, both files compared byte for byte,
/// and the staging folder is renamed to `root/<stamp>` (or `root/<stamp>-2`, ... while
/// that name is taken). The returned path is the final folder.
pub fn copy_verified(source: &Path, root: &Path, now: u64) -> Result<PathBuf> {
    fs::create_dir_all(root).map_err(|e| io_error(root, e))?;
    let stamp = entry_stamp(now);
    let staging = root.join(format!("{STAGING}{stamp}"));
    match fs::remove_dir_all(&staging) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(&staging, e)),
    }
    if let Err(error) = stage_copy(source, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let mut name = stamp.clone();
    let mut n = 1;
    while root.join(&name).symlink_metadata().is_ok() {
        n += 1;
        name = format!("{stamp}-{n}");
    }
    let final_path = root.join(&name);
    if let Err(e) = fs::rename(&staging, &final_path) {
        let _ = fs::remove_dir_all(&staging);
        return Err(io_error(&staging, e));
    }
    Ok(final_path)
}

/// The staging half of a copy: the staging folder exists (so an empty source still
/// gives a folder), then the tree below `source` is copied into it.
fn stage_copy(source: &Path, staging: &Path) -> Result<()> {
    fs::create_dir_all(staging).map_err(|e| io_error(staging, e))?;
    copy_tree(source, staging)
}

/// Copy the tree below `source` into `target`, refusing any entry that is not a plain
/// folder or file (a symlink is refused).
fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source).map_err(|e| io_error(source, e))? {
        let entry = entry.map_err(|e| io_error(source, e))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| io_error(&path, e))?;
        let target_path = target.join(entry.file_name());
        if metadata.file_type().is_dir() {
            fs::create_dir_all(&target_path).map_err(|e| io_error(&target_path, e))?;
            copy_tree(&path, &target_path)?;
        } else if metadata.file_type().is_file() {
            copy_file(&path, &target_path)?;
        } else {
            return Err(not_plain(&path));
        }
    }
    Ok(())
}

/// Copy the file at `source` into `target`, then read both files back and compare
/// them byte for byte.
fn copy_file(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error(target, e))?;
    }
    let mut out = fs::File::create(target).map_err(|e| io_error(target, e))?;
    let mut reader = fs::File::open(source).map_err(|e| io_error(source, e))?;
    std::io::copy(&mut reader, &mut out).map_err(|e| io_error(target, e))?;
    drop(out);
    let source_bytes = fs::read(source).map_err(|e| io_error(source, e))?;
    let target_bytes = fs::read(target).map_err(|e| io_error(target, e))?;
    if source_bytes != target_bytes {
        return Err(Error::Io(format!(
            "safety copy {}: the copy does not match the source",
            target.display()
        )));
    }
    Ok(())
}

/// Remove every `.backup-staging-` folder (never counted) and all but the newest `keep`
/// copies: the names sort by time (the plain stamp sorts before its `-2`, `-3`, ...
/// suffixes), so the oldest are removed first.
pub fn prune(root: &Path, keep: usize) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut copies: Vec<String> = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| io_error(root, e))? {
        let entry = entry.map_err(|e| io_error(root, e))?;
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(STAGING) {
            let path = entry.path();
            fs::remove_dir_all(&path).map_err(|e| io_error(&path, e))?;
        } else {
            copies.push(name);
        }
    }
    copies.sort();
    let drop = copies.len().saturating_sub(keep);
    for name in &copies[..drop] {
        let path = root.join(name);
        fs::remove_dir_all(&path).map_err(|e| io_error(&path, e))?;
    }
    Ok(())
}

/// The number of regular files below `dir`, recursing into folders; links and other
/// entries are not counted.
pub fn count_files(dir: &Path) -> Result<u64> {
    let metadata = fs::symlink_metadata(dir).map_err(|e| io_error(dir, e))?;
    if !metadata.file_type().is_dir() {
        return Err(io_error(dir, io::Error::other("not a folder")));
    }
    count_files_inner(dir)
}

fn count_files_inner(dir: &Path) -> Result<u64> {
    let mut count = 0;
    for entry in fs::read_dir(dir).map_err(|e| io_error(dir, e))? {
        let entry = entry.map_err(|e| io_error(dir, e))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| io_error(&path, e))?;
        if metadata.file_type().is_dir() {
            count += count_files_inner(&path)?;
        } else if metadata.file_type().is_file() {
            count += 1;
        }
    }
    Ok(count)
}
