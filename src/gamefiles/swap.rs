//! File-system helpers for publishing into a locally synced folder (#508, step 1): skip the
//! clutter a sync client writes (`.DS_Store`, and on Windows `desktop.ini` and `Thumbs.db`),
//! remove a folder with retries while a sync client may write into it, and swap a built
//! `<os>.new` folder into place with the old copy parked in `<os>.old`. The `--into-folder`
//! command that uses these is a later step; nothing calls them yet.

use crate::error::{Error, Result};
use std::io;
use std::path::Path;
use std::time::Duration;

/// Whether `name` is clutter a sync client leaves behind: `.DS_Store` always, `desktop.ini` and
/// `Thumbs.db` (any ASCII case) only when `windows`.
pub fn is_sync_clutter(name: &str, windows: bool) -> bool {
    name == ".DS_Store"
        || (windows
            && (name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("Thumbs.db")))
}

/// Remove `path` by calling `remove` up to `tries` times, waiting `wait` between attempts while a
/// sync client may be writing into it. `Ok(())` or a `NotFound` error ends it with `Ok(())`; any
/// other error is retried. Zero tries, or every attempt failing, is `Error::Io`.
pub fn remove_tree_retrying_with(
    path: &Path,
    tries: u32,
    wait: Duration,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> Result<()> {
    if tries == 0 {
        return Err(Error::Io(format!(
            "could not remove {}: no attempt made",
            path.display()
        )));
    }
    let mut last = None;
    for attempt in 0..tries {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => last = Some(error),
        }
        if attempt + 1 < tries {
            std::thread::sleep(wait);
        }
    }
    let last = last.expect("a failed attempt was remembered");
    Err(Error::Io(format!(
        "could not remove {}: {last}",
        path.display()
    )))
}

/// `remove_tree_retrying_with` over `std::fs::remove_dir_all`.
pub fn remove_tree_retrying(path: &Path, tries: u32, wait: Duration) -> Result<()> {
    remove_tree_retrying_with(path, tries, wait, &mut |p| std::fs::remove_dir_all(p))
}

/// Swap the built folder `new` into `target`, parking an existing `target` in `old` first, then
/// removing the parked copy. A leftover `old` is cleared first. A missing `new` fails before
/// anything is touched; a failed final removal is a warning, not an error.
pub fn swap_into_place(
    new: &Path,
    target: &Path,
    old: &Path,
    tries: u32,
    wait: Duration,
) -> Result<Vec<String>> {
    if !new.is_dir() {
        return Err(Error::Io(format!("{}: not a folder", new.display())));
    }
    remove_tree_retrying(old, tries, wait)?;
    let had = target.exists();
    if had {
        std::fs::rename(target, old)
            .map_err(|error| Error::Io(format!("{}: {error}", target.display())))?;
    }
    if let Err(error) = std::fs::rename(new, target) {
        if had {
            let _ = std::fs::rename(old, target);
        }
        return Err(Error::Io(format!("{}: {error}", new.display())));
    }
    let mut warnings = Vec::new();
    if had {
        if let Err(error) = remove_tree_retrying(old, tries, wait) {
            warnings.push(error.to_string());
        }
    }
    Ok(warnings)
}
