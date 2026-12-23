//! Lock and unlock the installed game files (#497, step 1): `lock_file`, `unlock_file`,
//! `lock_files`, `unlock_tree`, `remove_tree_writable`. Locking makes a regular file or
//! folder read-only (Unix: every write bit cleared; Windows: the read-only attribute) and
//! unlocking restores owner write. A link is refused everywhere: it is never locked and never
//! followed, so it keeps pointing at whatever it pointed at. These work by path and are for a
//! caller that removes a tree it owns. The engine's read-only install (`Options::read_only`)
//! does not use them: it decides what to lock with `lock_set` and locks through its no-follow
//! handles (`fsx::Dir::set_read_only`).

use super::manifest::fold_segment;
use crate::error::{Error, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// The player's own paths in a game folder: nothing in or above them is ever locked.
const PLAYERS_OWN: [&str; 4] = ["user", "root/user", "root/config.ini", "logs"];

/// The folders above `rel`, outermost first.
pub(crate) fn above(rel: &str) -> impl Iterator<Item = &str> {
    rel.match_indices('/').map(|(at, _)| &rel[..at])
}

/// The folders above `files` that are in or above one of `keep` (the protected folders inside
/// the game folder), outermost first. A read-only install never locks them, and gives the
/// owner's write back to one an earlier run locked before the folder below it was protected.
pub(crate) fn open_set(files: &[&str], keep: &[String]) -> Vec<String> {
    let fold = |path: &str| -> Vec<String> { path.split('/').map(fold_segment).collect() };
    let kept: Vec<Vec<String>> = keep.iter().map(|k| fold(k)).collect();
    files
        .iter()
        .flat_map(|f| above(f))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|folder| {
            let key = fold(folder);
            kept.iter()
                .any(|k| k.starts_with(&key) || key.starts_with(k))
        })
        .map(str::to_string)
        .collect()
}

/// What a read-only install locks: `(files, folders)`, the folders deepest first. `files` are
/// the manifest's paths; `listings` holds the names found in each folder above one of them;
/// `keep` are the protected folders inside the game folder. A file in the player's own paths or
/// in a kept folder is left out. A folder is locked only when it is neither in nor above one of
/// those and holds nothing but locked files and locked folders. The game folder itself never is.
/// All paths are relative, with `/`.
pub(crate) fn lock_set(
    files: &[&str],
    listings: &HashMap<String, Vec<String>>,
    keep: &[String],
) -> (Vec<String>, Vec<String>) {
    let fold = |path: &str| -> Vec<String> { path.split('/').map(fold_segment).collect() };
    let kept: Vec<Vec<String>> = PLAYERS_OWN
        .iter()
        .copied()
        .chain(keep.iter().map(String::as_str))
        .map(fold)
        .collect();
    let inside = |key: &[String]| kept.iter().any(|k| key.starts_with(k));
    let holds_kept = |key: &[String]| kept.iter().any(|k| k.starts_with(key));
    let files: Vec<String> = files
        .iter()
        .filter(|f| !inside(&fold(f)))
        .map(|f| f.to_string())
        .collect();
    let mut locked: HashSet<String> = files.iter().cloned().collect();
    let mut candidates: Vec<&str> = files
        .iter()
        .flat_map(|f| above(f))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    candidates.sort_by_key(|f| std::cmp::Reverse(f.matches('/').count()));
    let mut folders = Vec::new();
    for folder in candidates {
        let key = fold(folder);
        if inside(&key) || holds_kept(&key) {
            continue;
        }
        let only_locked = listings.get(folder).is_some_and(|names| {
            names
                .iter()
                .all(|name| locked.contains(&format!("{folder}/{name}")))
        });
        if only_locked {
            locked.insert(folder.to_string());
            folders.push(folder.to_string());
        }
    }
    (files, folders)
}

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

#[cfg(test)]
mod lock_set_tests {
    use super::*;

    fn run(files: &[&str], listings: &[(&str, &[&str])], keep: &[&str]) -> (String, String) {
        let listings = listings
            .iter()
            .map(|(f, names)| (f.to_string(), names.iter().map(|n| n.to_string()).collect()))
            .collect();
        let keep: Vec<String> = keep.iter().map(|k| k.to_string()).collect();
        let (files, folders) = lock_set(files, &listings, &keep);
        (files.join(" "), folders.join(" "))
    }

    #[test]
    fn folders_of_manifest_files_only_are_locked_deepest_first() {
        let (files, folders) = run(
            &["a.bin", "d/e/f.bin", "d/g.bin", "h/i.bin"],
            &[
                ("d", &["e", "g.bin"]),
                ("d/e", &["f.bin"]),
                ("h", &["i.bin", "notes.txt"]),
            ],
            &[],
        );
        assert_eq!(files, "a.bin d/e/f.bin d/g.bin h/i.bin");
        assert_eq!(folders, "d/e d");
    }

    #[test]
    fn folders_in_or_above_a_protected_folder_are_the_open_set_outermost_first() {
        let keep = vec!["Data/saves".to_string(), "mods/own".to_string()];
        let open = open_set(
            &[
                "data/a.bin",
                "data/x/b.bin",
                "mods/own/deep/c.bin",
                "lib/d.bin",
                "user/e.bin",
            ],
            &keep,
        );
        assert_eq!(open, ["data", "mods", "mods/own", "mods/own/deep"]);
        assert!(open_set(&["data/a.bin"], &[]).is_empty());
    }

    #[test]
    fn a_folder_over_an_unlocked_folder_stays_writable() {
        let (_, folders) = run(
            &["d/e/f.bin"],
            &[("d", &["e"]), ("d/e", &["f.bin", "mine"])],
            &[],
        );
        assert_eq!(folders, "");
    }

    #[test]
    fn nothing_in_or_above_the_players_paths_is_locked() {
        let (files, folders) = run(
            &[
                "root/data.bin",
                "game/saves/slot",
                "game/a.bin",
                "Logs/x.log",
            ],
            &[
                ("root", &["data.bin"]),
                ("game", &["saves", "a.bin"]),
                ("game/saves", &["slot"]),
                ("Logs", &["x.log"]),
            ],
            &["game/Saves"],
        );
        // `root/` is above `root/config.ini`, `game/` above a kept folder.
        assert_eq!(files, "root/data.bin game/a.bin");
        assert_eq!(folders, "");
    }
}
