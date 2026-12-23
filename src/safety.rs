//! A verified safety copy of folders (#496): `copy_all_verified` (and `copy_verified`, for one
//! folder) stages a copy under `root`, fsyncs and reads every file back, compares it with the
//! source, then renames the staging folder into place under `root/<stamp>` (`-2`, `-3`, ...
//! after the highest already there). A link or any other entry that is not a plain folder or
//! file is refused, never followed. `prune` drops staging leftovers and keeps only the newest
//! `keep` copies; `count_files` counts the regular files below a folder. Plain std plus
//! `crate::{Error, Result}`; no new crate.

use crate::error::{Error, Result};
use crate::gamefiles::fsx;
use crate::stamp::entry_stamp;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// How many copies a root keeps (the "fewer after" check of #496 uses it).
pub const GAMEFILES_SAFETY_KEEP: usize = 10;

/// The prefix of the staging folder names: `root/.backup-staging-<stamp>`.
const STAGING: &str = ".backup-staging-";

/// An error whose text names the path and the cause: `StorageFull` for a full volume, else
/// `Io`.
fn io_error(path: &Path, error: io::Error) -> Error {
    let text = format!("safety copy {}: {error}", path.display());
    if fsx::is_full(&error) {
        Error::StorageFull(text)
    } else {
        Error::Io(text)
    }
}

/// The error for a link or another entry a copy does not take.
fn not_plain(path: &Path) -> Error {
    io_error(
        path,
        io::Error::other("a link or special file, not a plain folder or file, is not copied"),
    )
}

/// The stamp and suffix number of a copy's name (`<stamp>` is 1, `<stamp>-7` is 7).
fn order(name: &str) -> (&str, u64) {
    match name.rsplit_once('-') {
        Some((stamp, n)) => n.parse().map_or((name, 1), |n| (stamp, n)),
        None => (name, 1),
    }
}

/// Remove every staging folder under `root` (a killed run left it) and give the names of the
/// copies, oldest first.
fn sweep_and_list(root: &Path) -> Result<Vec<String>> {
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
    copies.sort_by(|a, b| order(a).cmp(&order(b)));
    Ok(copies)
}

/// Copy the folder at `source` into a new folder under `root` and return that folder.
pub fn copy_verified(source: &Path, root: &Path, now: u64) -> Result<PathBuf> {
    copy_into(&[(source, None)], root, now)
}

/// Copy every folder of `sources` into one new folder under `root`, the first into `1/`, the
/// next into `2/`, and so on. All are copied or no copy is left.
pub fn copy_all_verified(sources: &[PathBuf], root: &Path, now: u64) -> Result<PathBuf> {
    let numbered: Vec<(&Path, Option<String>)> = sources
        .iter()
        .enumerate()
        .map(|(i, source)| (source.as_path(), Some((i + 1).to_string())))
        .collect();
    copy_into(&numbered, root, now)
}

/// Stage `sources` (each in the named subfolder, or in the copy itself), then rename once.
fn copy_into(sources: &[(&Path, Option<String>)], root: &Path, now: u64) -> Result<PathBuf> {
    fs::create_dir_all(root).map_err(|e| io_error(root, e))?;
    let copies = sweep_and_list(root)?;
    let stamp = entry_stamp(now);
    let staging = root.join(format!("{STAGING}{stamp}"));
    let staged = || -> Result<()> {
        fs::create_dir_all(&staging).map_err(|e| io_error(&staging, e))?;
        for (source, sub) in sources {
            let target = match sub {
                Some(sub) => staging.join(sub),
                None => staging.clone(),
            };
            fs::create_dir_all(&target).map_err(|e| io_error(&target, e))?;
            copy_tree(source, &target)?;
        }
        fsx::sync_folder(&staging);
        Ok(())
    };
    if let Err(error) = staged() {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    // After the highest suffix, not the first free name: a pruned name taken again would
    // sort as the oldest.
    let name = match copies
        .iter()
        .map(|c| order(c))
        .filter(|(s, _)| *s == stamp)
        .map(|(_, n)| n)
        .max()
    {
        Some(n) => format!("{stamp}-{}", n + 1),
        None => stamp.clone(),
    };
    let final_path = root.join(&name);
    if let Err(e) = fs::rename(&staging, &final_path) {
        let _ = fs::remove_dir_all(&staging);
        return Err(io_error(&staging, e));
    }
    fsx::sync_folder(root);
    Ok(final_path)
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
            fsx::sync_folder(&target_path);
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
    out.sync_all().map_err(|e| io_error(target, e))?;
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
/// copies, by stamp and then by the number of the suffix.
pub fn prune(root: &Path, keep: usize) -> Result<()> {
    prune_keeping(root, keep, None)
}

/// `prune`, never removing `newest` (a clock set back would sort it first).
pub(crate) fn prune_keeping(root: &Path, keep: usize, newest: Option<&Path>) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut copies = sweep_and_list(root)?;
    let mut over = copies.len().saturating_sub(keep);
    copies.retain(|name| newest.and_then(Path::file_name) != Some(name.as_ref()));
    for name in copies {
        if over == 0 {
            break;
        }
        let path = root.join(name);
        fs::remove_dir_all(&path).map_err(|e| io_error(&path, e))?;
        over -= 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_volume_is_storage_full() {
        let full = io::Error::from(io::ErrorKind::StorageFull);
        assert_eq!(io_error(Path::new("x"), full).code(), "storage_full");
        let other = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(io_error(Path::new("x"), other).code(), "io");
    }
}
