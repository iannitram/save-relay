//! File-system helpers for publishing into a locally synced folder (#508), used by
//! `publish::publish_into_folder`: skip the clutter a sync client writes (`.DS_Store`, and on
//! Windows `desktop.ini` and `Thumbs.db`), remove and rename folders with retries while a sync
//! client may write into them or hold them open, and swap a built `<os>.new` folder into place
//! with the old copy parked in `<os>.old`.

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

/// Rename `from` to `to` by calling `rename` up to `tries` times, waiting `wait` between
/// attempts while a sync client may hold a handle inside. Zero tries, or every attempt failing,
/// is `Error::Io` naming `from`.
pub fn rename_retrying_with(
    from: &Path,
    to: &Path,
    tries: u32,
    wait: Duration,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    let mut last = io::Error::other("no attempt made");
    for attempt in 0..tries {
        match rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => last = error,
        }
        if attempt + 1 < tries {
            std::thread::sleep(wait);
        }
    }
    Err(Error::Io(format!(
        "could not rename {}: {last}",
        from.display()
    )))
}

/// A run killed between the two renames of a swap leaves no `target`, and `old` as the only copy
/// of what was live: rename it back. Anything else is left as it is.
pub fn restore_parked(target: &Path, old: &Path, tries: u32, wait: Duration) -> Result<()> {
    restore_parked_with(target, old, tries, wait, &mut |from, to| {
        std::fs::rename(from, to)
    })
}

fn restore_parked_with(
    target: &Path,
    old: &Path,
    tries: u32,
    wait: Duration,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    if !exists(target)? && exists(old)? {
        rename_retrying_with(old, target, tries, wait, rename)?;
    }
    Ok(())
}

/// Whether anything is at `path`, a link included. An answer the system cannot give is an error,
/// never "missing": a caller removes folders on the strength of it.
fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::Io(format!("{}: {error}", path.display()))),
    }
}

/// Swap the built folder `new` into `target`, parking an existing `target` in `old` first, then
/// removing the parked copy. A leftover `old` is cleared first, except when `target` is missing:
/// then it is renamed back (`restore_parked`). A missing `new` fails before anything is touched;
/// a failed final removal is a warning, not an error.
pub fn swap_into_place(
    new: &Path,
    target: &Path,
    old: &Path,
    tries: u32,
    wait: Duration,
) -> Result<Vec<String>> {
    swap_into_place_with(
        new,
        target,
        old,
        tries,
        wait,
        &mut |path| std::fs::remove_dir_all(path),
        &mut |from, to| std::fs::rename(from, to),
    )
}

/// `swap_into_place` with the removal and the rename given by the caller.
pub fn swap_into_place_with(
    new: &Path,
    target: &Path,
    old: &Path,
    tries: u32,
    wait: Duration,
    remove: &mut dyn FnMut(&Path) -> io::Result<()>,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<Vec<String>> {
    if !new.is_dir() {
        return Err(Error::Io(format!("{}: not a folder", new.display())));
    }
    restore_parked_with(target, old, tries, wait, rename)?;
    remove_tree_retrying_with(old, tries, wait, remove)?;
    let had = exists(target)?;
    if had {
        rename_retrying_with(target, old, tries, wait, rename)?;
    }
    if let Err(error) = rename_retrying_with(new, target, tries, wait, rename) {
        if had {
            // Should this fail too, the next run finds no `target` and renames `old` back.
            let _ = rename_retrying_with(old, target, tries, wait, rename);
        }
        return Err(error);
    }
    let mut warnings = Vec::new();
    if had {
        if let Err(error) = remove_tree_retrying_with(old, tries, wait, remove) {
            warnings.push(error.to_string());
        }
    }
    Ok(warnings)
}
