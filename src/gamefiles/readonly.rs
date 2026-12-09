//! Lock and unlock the installed game files (#497, step 1): `lock_file`, `unlock_file`,
//! `lock_files`, `unlock_tree`, `remove_tree_writable`. Locking makes a regular file or
//! folder read-only (Unix: every write bit cleared; Windows: the read-only attribute) and
//! unlocking restores owner write. A link is refused everywhere: it is never locked and never
//! followed, so it keeps pointing at whatever it pointed at. Nothing calls these yet (later
//! steps: the `Options` switch, unlocking before an update replaces a file, and the no-follow
//! handle versions).

use crate::error::{Error, Result};
use std::fs;
use std::path::Path;

/// Make `path` read-only (`readonly = true`) or writable again (`readonly = false`). The path
/// must already be a regular file or folder: the callers refuse links first.
fn set(path: &Path, readonly: bool) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode();
        if readonly {
            permissions.set_mode(mode & !0o222);
        } else {
            permissions.set_mode(mode | 0o200);
        }
    }
    #[cfg(not(unix))]
    {
        // Only Windows reaches this: clearing the attribute restores write.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(readonly);
    }
    fs::set_permissions(path, permissions)
}

/// Refuse anything that is not a regular file: a missing path, a folder or a link.
fn require_regular_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(Error::Io(format!("{}: not a regular file", path.display()))),
        Err(error) => Err(Error::Io(format!("{}: {error}", path.display()))),
    }
}

/// The path rules for the entries of `lock_files`: not empty, no leading `/`, no `\` or `:`,
/// and no empty, `.` or `..` `/`-separated part.
fn check_relative(entry: &str) -> Result<()> {
    if entry.is_empty()
        || entry.starts_with('/')
        || entry.contains('\\')
        || entry.contains(':')
        || entry.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Error::Usage(format!("not a relative path: {entry}")));
    }
    Ok(())
}

/// Lock `path`: make it read-only. Locking a file that is already locked is fine.
pub fn lock_file(path: &Path) -> Result<()> {
    require_regular_file(path)?;
    set(path, true).map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
    Ok(())
}

/// Unlock `path`: restore write access. Unlocking a file that is not locked is fine.
pub fn unlock_file(path: &Path) -> Result<()> {
    require_regular_file(path)?;
    set(path, false).map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
    Ok(())
}

/// Lock the files named by `relative`, each under `root`. Every entry is checked first, so a
/// bad path locks nothing; the entries are forward-slash relative paths below `root`.
pub fn lock_files(root: &Path, relative: &[&str]) -> Result<()> {
    for entry in relative {
        check_relative(entry)?;
    }
    for entry in relative {
        lock_file(&root.join(entry))?;
    }
    Ok(())
}

/// Unlock every file and folder below `root`, not following links: a link is neither changed
/// nor followed. A missing root is fine.
pub fn unlock_tree(root: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(root) {
        if metadata.is_file() || metadata.is_dir() {
            set(root, false).map_err(|error| Error::Io(format!("{}: {error}", root.display())))?;
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(root)
                .map_err(|error| Error::Io(format!("{}: {error}", root.display())))?
            {
                let entry =
                    entry.map_err(|error| Error::Io(format!("{}: {error}", root.display())))?;
                unlock_tree(&entry.path())?;
            }
        }
    }
    Ok(())
}

/// Remove `root` after unlocking: a read-only file cannot be deleted on Windows (#464), so
/// the lock is cleared first. A missing path is fine.
pub fn remove_tree_writable(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Err(_) => Ok(()),
        Ok(metadata) => {
            unlock_tree(root)?;
            if metadata.is_dir() {
                fs::remove_dir_all(root)
                    .map_err(|error| Error::Io(format!("{}: {error}", root.display())))?;
            } else {
                fs::remove_file(root)
                    .map_err(|error| Error::Io(format!("{}: {error}", root.display())))?;
            }
            Ok(())
        }
    }
}
