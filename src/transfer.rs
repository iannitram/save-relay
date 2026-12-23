//! Moving a save set between the saves folder and the server, safely. An upload goes to
//! `incoming/<entry>/` and is renamed into `history/<entry>/` only when every file is there, so
//! a broken upload never becomes a revision (SPEC.md). A download writes each file to a part
//! name, fsyncs it and checks its hash; then the whole set is put in place as one step, with the
//! old files moved aside until it is done, so a failure puts the pre-pull files back (S10).
//!
//! A save card (`card::CARD_FILE`) and its picture go into `history/<entry>/` after the MOVE
//! and before `state.json` (`put_card`): a crash in between leaves an entry with no card,
//! which reads as `card: null`, never a broken revision.

use crate::card::{is_reserved, Card, PictureKind, CARD_FILE};
use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::scan::{FileEntry, HashingReader, HashingWriter, SaveSet};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// The suffix of a file being downloaded, before it is renamed into place (also the part file
/// `sync::picture` writes through).
pub const PART: &str = ".save-relay-part";

/// `saves_dir` joined with a `/` save path, segment by segment.
pub(crate) fn local_path(saves_dir: &Path, path: &str) -> PathBuf {
    let mut full = saves_dir.to_path_buf();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        full.push(segment);
    }
    full
}

/// A save path from a record can never lead out of the saves folder: it must have at least one
/// segment (an all-slash path would name the folder itself, whose part file lands beside it),
/// and every segment must be a plain name on this OS (no `..`, `.`, drive prefix, root or `\`
/// separator), so `local_path` stays strictly under `saves_dir`. Anything else is
/// `Error::StateInvalid`.
pub(crate) fn check_save_path(path: &str) -> Result<()> {
    let mut segments = path.split('/').filter(|s| !s.is_empty()).peekable();
    let plain = segments.peek().is_some()
        && segments.all(|segment| {
            let mut parts = Path::new(segment).components();
            matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
        });
    if plain {
        Ok(())
    } else {
        Err(Error::StateInvalid(format!("unsafe save path: {path}")))
    }
}

fn io_err(path: &Path, err: std::io::Error) -> Error {
    Error::Io(format!("{}: {err}", path.display()))
}

/// Refuse any symlink below the saves root on the path to a save. The root itself may be a
/// symlink because players can move their saves folder.
pub(crate) fn check_no_link(saves_dir: &Path, target: &Path) -> Result<()> {
    check_no_link_with(saves_dir, target, |path| {
        fs::symlink_metadata(path).map(|metadata| metadata.file_type().is_symlink())
    })
}

fn check_no_link_with(
    saves_dir: &Path,
    target: &Path,
    mut is_link: impl FnMut(&Path) -> std::io::Result<bool>,
) -> Result<()> {
    let relative = target
        .strip_prefix(saves_dir)
        .map_err(|_| Error::StateInvalid(format!("unsafe save path: {}", target.display())))?;
    let mut current = saves_dir.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match is_link(&current) {
            Ok(true) => {
                return Err(Error::Io(format!(
                    "{}: symbolic link in save path",
                    current.display()
                )));
            }
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err(&current, error)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod symlink_path_tests {
    use super::*;

    #[test]
    fn path_check_probes_components_and_stops_at_a_link() {
        let root = Path::new("saves");
        let target = root.join("folder").join("file");
        let mut probed = Vec::new();
        let result = check_no_link_with(root, &target, |path| {
            probed.push(path.to_path_buf());
            Ok(path == root.join("folder"))
        });
        assert!(matches!(result, Err(Error::Io(message)) if message.contains("folder")));
        assert_eq!(probed, vec![root.join("folder")]);
    }
}

/// `set` without the reserved names (`card::is_reserved`): a sidecar or a part file is never a
/// save, so an upload leaves it out, and a download neither fetches, replaces nor deletes it.
pub fn without_reserved(set: &SaveSet) -> SaveSet {
    SaveSet {
        files: set
            .files
            .iter()
            .filter(|file| !is_reserved(&file.path))
            .cloned()
            .collect(),
    }
}

/// The picture kind a file name in a card names, if it is one of the two.
fn kind_of(name: &str) -> Option<PictureKind> {
    [PictureKind::Jpeg, PictureKind::Png]
        .into_iter()
        .find(|kind| kind.file_name() == name)
}

fn upload_files(
    remote: &dyn Remote,
    incoming: &str,
    saves_dir: &Path,
    set: &SaveSet,
) -> Result<()> {
    ensure_dir(remote, incoming)?;
    for file in &set.files {
        if let Some((folders, _)) = file.path.rsplit_once('/') {
            ensure_dir(remote, &format!("{incoming}/{folders}"))?;
        }
        let local = local_path(saves_dir, &file.path);
        upload_file(remote, &format!("{incoming}/{}", file.path), &local, file)?;
    }
    let record = serde_json::to_vec(set).map_err(|e| Error::Io(format!("file list: {e}")))?;
    remote.put(&format!("{incoming}/{RECORD}"), &record, &Precondition::Any)?;
    Ok(())
}

/// Upload the save file at `local` to `path` through `Remote::put_file`, read as a stream (K5:
/// a file over the service's threshold is never held in memory whole) and hashed as it is
/// read. Bytes that do not hash to `file.sha256` (the game wrote meanwhile) are
/// `Error::Io("<path> changed while uploading")`; the caller drops the incoming folder.
fn upload_file(remote: &dyn Remote, path: &str, local: &Path, file: &FileEntry) -> Result<()> {
    let handle = fs::File::open(local).map_err(|e| io_err(local, e))?;
    let len = handle.metadata().map_err(|e| io_err(local, e))?.len();
    let changed = || Error::Io(format!("{} changed while uploading", file.path));
    if len != file.size {
        return Err(changed());
    }
    let mut reader = HashingReader::new(handle);
    match remote.put_file(path, &mut reader, len, &Precondition::Any) {
        Ok(_) => {}
        // A file that changed size under the reader is the game writing, not a disk fault.
        Err(Error::Io(message))
            if message.contains("got shorter") || message.contains("changed size") =>
        {
            return Err(changed());
        }
        Err(error) => return Err(error),
    }
    if reader.finish(len).as_deref() != Some(file.sha256.as_str()) {
        return Err(changed());
    }
    Ok(())
}

/// Download every changed file into a part file; fills `staged` with (part, target).
fn stage_downloads(
    remote: &dyn Remote,
    entry_dir: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
    staged: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<()> {
    for file in &wanted.files {
        let unchanged = local
            .files
            .iter()
            .any(|l| l.path == file.path && l.sha256 == file.sha256);
        let remote_path = format!("{entry_dir}/{}", file.path);
        let mismatch = || Error::Server(format!("hash mismatch: {}", file.path));
        if unchanged {
            // Still read and checked, as a stream into nothing: the server's copy must be whole.
            if !remote_hash_matches(remote, &remote_path, file)? {
                return Err(mismatch());
            }
            continue;
        }
        let target = local_path(saves_dir, &file.path);
        check_no_link(saves_dir, &target)?;
        let mut part_name = target.as_os_str().to_os_string();
        part_name.push(PART);
        let part = PathBuf::from(part_name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
        }
        staged.push((part.clone(), target));
        let handle = fs::File::create(&part).map_err(|e| io_err(&part, e))?;
        // Streamed into the part file, hashed on the way, bounded by the recorded size (K5).
        let mut writer = HashingWriter::new(std::io::BufWriter::new(handle));
        match remote.get_to(&remote_path, &mut writer, file.size) {
            Ok(_) => {}
            Err(Error::TooLarge(_)) => return Err(mismatch()),
            Err(error) => return Err(error),
        }
        let (buffered, hash) = writer.finish();
        if hash != file.sha256 {
            return Err(mismatch());
        }
        let handle = buffered
            .into_inner()
            .map_err(|e| io_err(&part, e.into_error()))?;
        set_file_time(&handle, UNIX_EPOCH + Duration::from_secs(file.mtime))
            .map_err(|e| io_err(&part, e))?;
        handle.sync_all().map_err(|e| io_err(&part, e))?;
    }
    Ok(())
}

/// Give the downloaded `file` its recorded modified time. The 3DS console's standard library
/// cannot set a file's time, and a download there goes on without it: the console writes the
/// bytes into a save archive, and its conflict rule is handed the save time directly.
fn set_file_time(file: &fs::File, time: std::time::SystemTime) -> std::io::Result<()> {
    let set = || {
        #[cfg(not(target_os = "horizon"))]
        if crate::local::card_rules_apply() {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        file.set_modified(time)
    };
    match set() {
        Err(error)
            if error.kind() == std::io::ErrorKind::Unsupported
                && crate::local::card_rules_apply() =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Whether the server's copy of `file` at `path` hashes to `file.sha256`, read as a stream and
/// bounded by `file.size` (a longer answer is a mismatch). Nothing is kept.
pub(crate) fn remote_hash_matches(
    remote: &dyn Remote,
    path: &str,
    file: &FileEntry,
) -> Result<bool> {
    let mut sink = HashingWriter::new(std::io::sink());
    match remote.get_to(path, &mut sink, file.size) {
        Ok(_) => Ok(sink.finish().1 == file.sha256),
        Err(Error::TooLarge(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The file inside every history entry that lists its save files (a `SaveSet` as JSON), so any
/// entry can be restored without reading the others. Written into `incoming/<entry>/` before the
/// MOVE, so an entry and its list appear together.
pub const RECORD: &str = ".save-relay-files.json";

/// What a transfer changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub uploaded: u32,
    pub downloaded: u32,
    pub deleted: u32,
}

/// Upload every file of `set` from `saves_dir` into `incoming/<entry>/` (creating folders),
/// then `set` itself as `RECORD`, then move the folder to `history/<entry>/`. On any failure: delete the incoming folder (best effort)
/// and return the error; `history/` is untouched. A file whose bytes no longer hash to its
/// `sha256` (the game wrote meanwhile) is `Error::Io`. A reserved name in `set` is left out
/// (`without_reserved`), so the record lists only saves.
pub fn upload_entry(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    saves_dir: &Path,
    set: &SaveSet,
) -> Result<Counts> {
    let set = without_reserved(set);
    let incoming = layout.incoming_dir(game, entry);
    let moved = upload_files(remote, &incoming, saves_dir, &set).and_then(|()| {
        ensure_dir(remote, &layout.history_dir(game))?;
        remote.move_to(&incoming, &layout.entry_dir(game, entry))
    });
    match moved {
        Ok(()) => Ok(Counts {
            uploaded: set.files.len() as u32,
            ..Counts::default()
        }),
        Err(err) => {
            let _ = remote.delete(&incoming);
            Err(err)
        }
    }
}

/// Names compare without case where the usual file system folds case (NTFS, and APFS by
/// default); elsewhere they compare exactly.
pub(crate) const FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// The prefix of a file moved aside while a download runs. A name that starts with
/// `.save-relay-` is reserved, so a leftover aside file (after a crash) is never a save.
const ASIDE: &str = ".save-relay-prev-";

#[cfg(test)]
thread_local! {
    /// Test hook: how many renames may still succeed before one fails (`None`: no injection).
    static RENAMES_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Test hook: while set, every delete of a leftover is refused, as a held file is on Windows.
    static DELETES_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test hook: while set, the hard link and the native no-replace move both report the
    /// volume cannot do them (an SD card, a FUSE mount), so `publish_no_replace` takes its
    /// last step.
    static NO_REPLACE_UNAVAILABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the test hook makes this rename fail.
#[cfg(test)]
fn injected_failure() -> bool {
    RENAMES_LEFT.with(|cell| match cell.get() {
        Some(0) => true,
        Some(left) => {
            cell.set(Some(left - 1));
            false
        }
        None => false,
    })
}

#[cfg(not(test))]
fn injected_failure() -> bool {
    false
}

/// A test hook run at a named point of a guarded commit.
#[cfg(test)]
type GuardHook = Option<Box<dyn Fn(&str)>>;

#[cfg(test)]
thread_local! {
    /// Test hook: runs at the named points of a guarded commit, where a
    /// running game could write a save.
    static GUARD_HOOK: std::cell::RefCell<GuardHook> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn guard_point(point: &str) {
    GUARD_HOOK.with(|hook| {
        if let Some(run) = &*hook.borrow() {
            run(point);
        }
    });
}

#[cfg(not(test))]
fn guard_point(_point: &str) {}

/// `fs::rename`, retried on Windows while another program briefly holds the file (antivirus, the
/// search indexer, a backup tool: a sharing or lock violation, or access denied) with
/// `craft_atomic`'s bounded back-off (7 retries, 10 ms doubling to 200 ms). On other OSes it is
/// one attempt. Every rename of a save file, and of the files save-relay keeps beside them,
/// goes through here.
///
/// Adapted from iannitram/ACNH-Universal (MIT) `crates/core/src/platform.rs` `rename_retrying`,
/// commit bd88d3908f8fefa0117bd021898f37453c9eebdf, over craft-libs `crates/atomic`
/// `retry_rename` at the commit `Cargo.toml` pins.
pub(crate) fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    craft_atomic::retry_rename(craft_atomic::RenameRetry::platform(), || {
        fs::rename(from, to)
    })
}

/// [`rename_retrying`], which a test can make fail (`injected_failure`, never retried).
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    if injected_failure() {
        return Err(std::io::Error::other("injected rename failure"));
    }
    rename_retrying(from, to)
}

/// Publish without replacing a destination, using the same bounded Windows retry as renames.
/// `gamefiles::fsx::Dir::publish` requires held directories and can fail syncing *after* a move;
/// here the caller must know whether publication happened, and already has full paths.
///
/// Three steps, strongest first, and only the last one leaves a window:
/// 1. the native no-replace move (`renameat2(RENAME_NOREPLACE)`, Windows `MoveFileExW` without
///    `MOVEFILE_REPLACE_EXISTING`), which refuses when `to` exists without a link + unlink pair;
/// 2. a hard link, which the file system itself refuses when `to` exists;
/// 3. when the volume supports neither (exFAT/FAT32 SD cards, Android app storage and other
///    FUSE mounts, some network shares: any error that is not "already exists"), check that
///    `to` is absent and then rename. A file the game creates in the few instructions between
///    that check and the rename is replaced; the check just before placement and the recheck after
///    it still catch every other late write. A pull must keep working on such a volume, so this is
///    a narrow, documented window and never a refusal.
fn publish_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    craft_atomic::retry_rename(
        craft_atomic::RenameRetry::platform(),
        || match native_no_replace(from, to) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
            Err(_) => replace_if_absent(from, to),
        },
    )
}

/// Steps 1 and 2 of [`publish_no_replace`]: an error other than `AlreadyExists` means this
/// volume or call does not support them.
fn native_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if NO_REPLACE_UNAVAILABLE.with(std::cell::Cell::get) {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    match move_no_replace(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
        Err(_) => fs::hard_link(from, to),
    }
}

/// Step 3 of [`publish_no_replace`]: refuse when anything is at `to` now, else a replacing
/// rename (nothing is there to replace unless the game wins the race described there).
fn replace_if_absent(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.symlink_metadata().is_ok() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}

#[cfg(all(unix, not(target_os = "horizon")))]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let wide =
        |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
    let source = wide(from);
    let target = wide(to);
    // No MOVEFILE_REPLACE_EXISTING: a destination appearing during the move is preserved.
    // SAFETY: both buffers are NUL-terminated and live through the call.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// The 3DS (`horizon`) has no `renameat2`: rustix does not support it, and the console never
// publishes game files through this path.
#[cfg(not(any(all(unix, not(target_os = "horizon")), windows)))]
fn move_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Where `path` goes while it is set aside: the same folder, under an `ASIDE` name.
fn aside_path(path: &Path) -> PathBuf {
    aside_named(path, "")
}

/// An `ASIDE` name with `suffix` after the file name, which steps around a leftover that will
/// not go (`-1`, `-2`, ...).
fn aside_named(path: &Path, suffix: &str) -> PathBuf {
    let mut name = std::ffi::OsString::from(ASIDE);
    name.push(path.file_name().unwrap_or(std::ffi::OsStr::new("")));
    name.push(suffix);
    path.with_file_name(name)
}

/// Remove `path`, clearing a read-only attribute first: Windows refuses to delete a read-only
/// file, so a read-only save moved aside would otherwise leave a read-only `.save-relay-prev-*`
/// behind and block every later pull. On Unix a read-only file in a writable folder is removed on
/// the first try (deleting needs no write bit on the file), so nothing is changed. The error is
/// returned, never ignored.
// The one `set_readonly(false)` here only compiles on Windows, where it clears the read-only
// attribute; the Unix "world writable" caveat the lint names cannot apply to it.
#[allow(clippy::permissions_set_readonly_false)]
fn remove_clearing_read_only(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if DELETES_REFUSED.with(|cell| cell.get()) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        // Windows refuses a read-only file with `PermissionDenied`; make it writable and retry.
        // On Unix this arm is never needed: a refused unlink is a folder permission, which
        // clearing the file's write bit would not fix (and `set_readonly(false)` would make it
        // world writable).
        #[cfg(windows)]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let mut permissions = fs::symlink_metadata(path)?.permissions();
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
            fs::remove_file(path)
        }
        Err(error) => Err(error),
    }
}

/// Clear every `ASIDE` leftover in `dir` (a read-only one made writable first). Run at the start
/// of a commit, before anything is set aside, so every name here is an earlier run's. A leftover
/// that will not go is named in `notes`; `free_aside_path` then steps around it.
fn clear_leftovers(dir: &Path, notes: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(ASIDE) {
            continue;
        }
        let path = entry.path();
        if let Err(error) = remove_clearing_read_only(&path) {
            notes.push(format!(
                "{} could not be removed ({error}); the next save clears it",
                path.display()
            ));
        }
    }
}

/// The name `path` is set aside under: the `ASIDE` name, or the first free numbered one when a
/// leftover still holds that name (`clear_leftovers` has already tried it).
fn free_aside_path(path: &Path) -> PathBuf {
    let aside = aside_path(path);
    if aside.symlink_metadata().is_err() {
        return aside;
    }
    (1..100)
        .map(|n| aside_named(path, &format!("-{n}")))
        .find(|candidate| candidate.symlink_metadata().is_err())
        .unwrap_or(aside)
}

/// Move `path` aside if a file is there (a name already moved, by a case-only twin, is nothing
/// to do). Each move is recorded as (original, aside) so a rollback can put it back.
fn set_aside(path: &Path, moved: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
    if path.symlink_metadata().is_err() {
        return Ok(());
    }
    let aside = free_aside_path(path);
    rename(path, &aside).map_err(|e| io_err(path, e))?;
    moved.push((path.to_path_buf(), aside));
    Ok(())
}

/// Undo a download that failed: remove the files already placed, put every set-aside file back,
/// and remove the part files not placed yet. Best effort; the caller returns the first error.
/// Whether every set-aside file is back in place. Kept unchanged for unguarded commits.
fn rollback_unguarded(
    placed: &[PathBuf],
    staged: &[(PathBuf, PathBuf)],
    moved: &[(PathBuf, PathBuf)],
) -> bool {
    for target in placed.iter().rev() {
        let _ = fs::remove_file(target);
    }
    let mut whole = true;
    for (original, aside) in moved.iter().rev() {
        whole &= rename_retrying(aside, original).is_ok();
    }
    for (part, _) in &staged[placed.len()..] {
        let _ = fs::remove_file(part);
    }
    whole
}

struct RolledBack {
    whole: bool,
    unrestored: Vec<PathBuf>,
    guarded: bool,
}

/// Compare bytes before undoing a guarded publication: the game may already have replaced or
/// rewritten it. A missing, unreadable or non-regular entry is never ours to delete.
fn has_downloaded_bytes(path: &Path, entry: &FileEntry) -> bool {
    let matches = || -> std::io::Result<bool> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() != entry.size {
            return Ok(false);
        }
        let mut reader = HashingReader::new(fs::File::open(path)?);
        std::io::copy(&mut reader, &mut std::io::sink())?;
        Ok(reader.finish(entry.size).as_deref() == Some(entry.sha256.as_str()))
    };
    matches().unwrap_or(false)
}

fn rollback(
    placed: &[PathBuf],
    parts: &[(PathBuf, PathBuf)],
    moved: &[(PathBuf, PathBuf)],
    guard: Option<(&Path, &SaveSet)>,
) -> RolledBack {
    let Some((saves_dir, wanted)) = guard else {
        return RolledBack {
            whole: rollback_unguarded(placed, parts, moved),
            unrestored: Vec::new(),
            guarded: false,
        };
    };
    let mut whole = true;
    for target in placed.iter().rev() {
        if target
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let ours = wanted.files.iter().any(|entry| {
            local_path(saves_dir, &entry.path) == *target && has_downloaded_bytes(target, entry)
        });
        // A check-then-remove window like the two in publication: the game can rewrite the
        // target in the few instructions between this byte check and the remove, and that write
        // is lost. The OS gives no way to close it, so it is accepted like the check-then-rename
        // window of `publish_no_replace` and the final window before the asides go.
        whole &= ours && fs::remove_file(target).is_ok();
    }
    let mut unrestored = Vec::new();
    for (original, aside) in moved.iter().rev() {
        // Preserve K4's existing link-only cleanup: unlink the refused leaf symlink, never
        // its referent. Regular files and directories created by the game stay untouched.
        // Publication still refuses any new occupant appearing after this check.
        if original
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            let _ = fs::remove_file(original);
        }
        if publish_no_replace(aside, original).is_ok() {
            let _ = remove_clearing_read_only(aside);
        } else {
            whole = false;
            unrestored.push(aside.clone());
        }
    }
    for (part, _) in parts {
        let _ = fs::remove_file(part);
    }
    RolledBack {
        whole,
        unrestored,
        guarded: true,
    }
}

/// Files downloaded and checked, waiting in part files to be renamed into place
/// (`commit_staged`). Dropping it without committing removes the part files.
#[derive(Debug)]
pub struct Staged {
    parts: Vec<(PathBuf, PathBuf)>,
    local: SaveSet,
    wanted: SaveSet,
    saves_dir: PathBuf,
    /// Names compare without case (`FOLD_CASE`, or what a test asks for).
    fold: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        for (part, _) in &self.parts {
            let _ = fs::remove_file(part);
        }
    }
}

/// The first half of `download_entry`: check every path of `wanted`, download each file whose
/// hash differs from `local`'s into `<name>.save-relay-part`, fsync it, check its SHA-256 (a
/// mismatch is `Error::Server`) and set its modification time to the entry's `mtime`. Nothing is
/// replaced yet; `restore` does this before it publishes anything.
pub fn stage_entry(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
) -> Result<Staged> {
    stage(
        remote, layout, game, entry, wanted, saves_dir, local, FOLD_CASE,
    )
}

/// `stage_entry` with the name comparison given (`fold`: case-insensitive names).
#[allow(clippy::too_many_arguments)]
fn stage(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
    fold: bool,
) -> Result<Staged> {
    // Reserved names (a sidecar, a part file) are neither fetched nor replaced nor deleted.
    let wanted = without_reserved(wanted);
    let local = without_reserved(local);
    for file in wanted.files.iter().chain(&local.files) {
        check_save_path(&file.path)?;
    }
    let entry_dir = layout.entry_dir(game, entry);
    let mut staged = Staged {
        parts: Vec::new(),
        local: local.clone(),
        wanted: wanted.clone(),
        saves_dir: saves_dir.to_path_buf(),
        fold,
    };
    // A failure leaves part files in `staged.parts`; dropping `staged` removes them.
    stage_downloads(
        remote,
        &entry_dir,
        &wanted,
        saves_dir,
        &local,
        &mut staged.parts,
    )?;
    Ok(staged)
}

/// The second half of `download_entry`: make `saves_dir` hold exactly the staged `wanted`. The
/// whole change is one step: every old file that changes or goes is first moved aside, then the
/// parts are renamed into place, then the aside files are removed. A failure at any point puts
/// the pre-pull files back and leaves no part file (S10). Files whose names differ only by case
/// count as the same name on a case-folding file system (S11). Creates folders as needed.
/// The notes name any leftover that could not be removed (the save is replaced regardless).
pub fn commit_staged(staged: Staged) -> Result<(Counts, Vec<String>)> {
    commit(staged, None).map(|(counts, _, leftovers)| (counts, leftovers))
}

/// Where a guarded commit keeps the files it replaces (K6): `root` is
/// `<data>/save-relay/safety/<game>`, and the copy goes into `root/<entry_stamp(now)>/` (`-2`,
/// `-3`... when that is taken).
#[derive(Debug, Clone, Copy)]
pub struct Safety<'a> {
    pub root: &'a Path,
    pub now: u64,
}

/// `commit_staged` for a pull (K6). Before anything is moved: every file the commit would
/// overwrite or delete is copied, with its relative path, into a new folder under
/// `safety.root`, and every old save it moves must still have the size, modification time and
/// SHA-256 the scan saw (checked before and after the copy). Publication refuses an occupied
/// target; kept saves, every aside and placed download, and deletion targets are checked again
/// after placement. Each scanned old path is set aside at most once, including case twins.
/// Rollback preserves game writes and names unrestored asides, keeping the safety copy.
/// A failed copy, or a save the game wrote
/// meanwhile, is `Error::Io` with nothing replaced (the part files and the partial copy are
/// removed). Returns the counts, the copy's folder (`None` when nothing was replaced) and the
/// leftover notes.
pub fn commit_staged_guarded(staged: Staged, safety: Safety<'_>) -> Result<Committed> {
    commit(staged, Some(Guard::Make(safety)))
}

/// The guard work of a guarded commit: a pull makes it as part of the commit; a restore makes it
/// first with `preflight`, so a refusal leaves the server untouched.
#[derive(Debug)]
pub(crate) enum Guard<'a> {
    /// Make the safety copy and run the game-write checks as the commit begins (a pull).
    Make(Safety<'a>),
    /// The safety copy was already made and checked (a restore's `preflight`).
    Done(Guarded),
}

/// A guarded commit's safety copy, made by `preflight` before the commit runs. Dropped without a
/// commit, it removes the copy: a copy is kept only when the files were replaced (or a rollback
/// could not put them back).
#[derive(Debug)]
pub(crate) struct Guarded {
    copy: Option<PathBuf>,
}

impl Guarded {
    /// Take the copy out, so dropping what is left removes nothing.
    fn into_copy(mut self) -> Option<PathBuf> {
        self.copy.take()
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        if let Some(dir) = &self.copy {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// The old files a commit moves aside and the ones it deletes.
fn move_targets(
    local: &SaveSet,
    wanted: &SaveSet,
    parts: &[(PathBuf, PathBuf)],
    saves_dir: &Path,
    fold: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let same_name = |a: &str, b: &str| {
        if fold {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        }
    };
    let mut removed = Vec::new();
    let mut to_move = Vec::new();
    for old in &local.files {
        let kept = wanted
            .files
            .iter()
            .any(|w| w.path == old.path && w.sha256 == old.sha256);
        if kept {
            continue;
        }
        let path = local_path(saves_dir, &old.path);
        if !wanted.files.iter().any(|w| same_name(&w.path, &old.path)) {
            removed.push(path.clone());
        }
        to_move.push(path);
    }
    to_move.extend(parts.iter().map(|(_, target)| target.clone()));
    (to_move, removed)
}

/// The check-and-copy half of a guarded commit: check moved and kept saves against the scan
/// (size, modification time and SHA-256), check absent targets, and copy the files it would
/// replace into a new folder under `safety.root`. Pulls and restores use the same checks.
fn preflight_inner(
    saves_dir: &Path,
    local: &SaveSet,
    wanted: &SaveSet,
    parts: &[(PathBuf, PathBuf)],
    fold: bool,
    safety: Safety<'_>,
) -> Result<Guarded> {
    let (to_move, removed) = move_targets(local, wanted, parts, saves_dir, fold);
    // K4: a symlink below the saves folder is refused before it can be followed for the copy.
    for path in &to_move {
        check_no_link(saves_dir, path)?;
    }
    let mut watched: Vec<(PathBuf, &FileEntry)> = local
        .files
        .iter()
        .map(|entry| (local_path(saves_dir, &entry.path), entry))
        .filter(|(path, _)| to_move.contains(path))
        .collect();
    watched.extend(kept_saves(saves_dir, local, wanted));
    let absent = absent_targets(saves_dir, local, &to_move, fold);
    // #459's preflight owns #458's before/after-copy checks for both pulls and restores.
    // Only deletion targets may already be missing; use that same rule at set-aside, rather
    // than running a second, stricter preflight. A prepared restore reuses this copy; the
    // later commit checks cover writes during the intervening server work and placement.
    let check = || {
        check_before_set_aside(&watched, &removed)?;
        check_still_absent(&absent)
    };
    let copy = check()
        .and_then(|()| safety_copy(safety, saves_dir, &to_move))
        .and_then(|dir| match check() {
            Ok(()) => Ok(dir),
            Err(error) => {
                if let Some(dir) = dir {
                    let _ = fs::remove_dir_all(dir);
                }
                Err(error)
            }
        })?;
    Ok(Guarded { copy })
}

/// Do a guarded commit's check-and-copy without replacing anything. A restore runs this before
/// it touches the server, so a game write or a failed copy refuses with the server unchanged;
/// `commit_staged_prepared` then replaces the files. The `Guarded` keeps the copy until then, and
/// removes it if it is dropped instead.
pub(crate) fn preflight(staged: &Staged, safety: Safety<'_>) -> Result<Guarded> {
    preflight_inner(
        &staged.saves_dir,
        &staged.local,
        &staged.wanted,
        &staged.parts,
        staged.fold,
        safety,
    )
}

/// `commit_staged` for a restore (K6): `preflight` has already made and checked the copy.
pub(crate) fn commit_staged_prepared(staged: Staged, prepared: Guarded) -> Result<Committed> {
    commit(staged, Some(Guard::Done(prepared)))
}

fn changed_during_pull(relative: &str) -> Error {
    Error::Io(format!(
        "{relative} changed during the pull: the game may be writing its saves; nothing was replaced. Quit the game and pull again"
    ))
}

/// Scan entries kept as they are: a rewrite or deletion would mix old and new saves.
fn kept_saves<'a>(
    saves_dir: &Path,
    local: &'a SaveSet,
    wanted: &SaveSet,
) -> Vec<(PathBuf, &'a FileEntry)> {
    local
        .files
        .iter()
        .filter(|entry| {
            wanted
                .files
                .iter()
                .any(|w| w.path == entry.path && w.sha256 == entry.sha256)
        })
        .map(|entry| (local_path(saves_dir, &entry.path), entry))
        .collect()
}

/// Whether each old save still has the size, modification time and hash of `local`'s scan.
/// Each path here is expected to exist: a missing or unreadable save stops the pull too.
fn check_unwritten(old: &[(PathBuf, &FileEntry)]) -> Result<()> {
    for (path, entry) in old {
        let metadata = path
            .symlink_metadata()
            .map_err(|_| changed_during_pull(&entry.path))?;
        let mtime = metadata.modified().ok().map(crate::scan::epoch_seconds);
        if metadata.len() != entry.size || mtime != Some(entry.mtime) {
            return Err(changed_during_pull(&entry.path));
        }
        if !metadata.is_file() {
            return Err(changed_during_pull(&entry.path));
        }
        let file = fs::File::open(path).map_err(|_| changed_during_pull(&entry.path))?;
        let mut reader = HashingReader::new(file);
        std::io::copy(&mut reader, &mut std::io::sink())
            .map_err(|_| changed_during_pull(&entry.path))?;
        if reader.finish(entry.size).as_deref() != Some(entry.sha256.as_str()) {
            return Err(changed_during_pull(&entry.path));
        }
    }
    Ok(())
}

/// Before moving anything, only a file the pull itself deletes may already be gone.
/// Kept and replaced files, and every recorded aside, are always expected to exist.
fn check_before_set_aside(old: &[(PathBuf, &FileEntry)], removed: &[PathBuf]) -> Result<()> {
    for (path, entry) in old {
        if removed.contains(path)
            && path
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        check_unwritten(&[(path.clone(), *entry)])?;
    }
    Ok(())
}

/// Check every recorded aside, including multiple moves if a caller ever supplies them.
fn check_moved_unwritten(
    saves_dir: &Path,
    local: &SaveSet,
    moved: &[(PathBuf, PathBuf)],
) -> Result<()> {
    for (original, aside) in moved {
        let entry = local
            .files
            .iter()
            .find(|entry| local_path(saves_dir, &entry.path) == *original)
            .ok_or_else(|| {
                changed_during_pull(
                    &original
                        .strip_prefix(saves_dir)
                        .unwrap_or(original)
                        .to_string_lossy()
                        .replace('\\', "/"),
                )
            })?;
        check_unwritten(&[(aside.clone(), entry)])?;
    }
    Ok(())
}

/// Download targets in `to_move` that were not in `local`'s scan, comparing names under `fold`.
fn absent_targets(
    saves_dir: &Path,
    local: &SaveSet,
    to_move: &[PathBuf],
    fold: bool,
) -> Vec<(PathBuf, String)> {
    let key = |relative: &str| {
        if fold {
            relative.to_lowercase()
        } else {
            relative.to_string()
        }
    };
    let on_disk: std::collections::BTreeSet<String> =
        local.files.iter().map(|entry| key(&entry.path)).collect();
    let mut absent = Vec::new();
    for path in to_move {
        let relative = path
            .strip_prefix(saves_dir)
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| path.display().to_string());
        if on_disk.contains(&key(&relative)) {
            continue;
        }
        absent.push((path.clone(), relative));
    }
    absent
}

/// Whether each path that the scan did not hold is still absent. A file the game creates at a
/// download target meanwhile would be replaced without a safety copy, so it stops the pull like
/// a write to one of the saves the pull replaces. A symlink is left to `check_no_link`.
fn check_still_absent(absent: &[(PathBuf, String)]) -> Result<()> {
    for (path, relative) in absent {
        if path
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.file_type().is_symlink())
        {
            return Err(changed_during_pull(relative));
        }
    }
    Ok(())
}

/// Whether any `absent` target was moved aside during the set-aside loop (a file the game
/// created between the pre-loop check and `set_aside`).
fn check_absent_not_moved(
    absent: &[(PathBuf, String)],
    moved: &[(PathBuf, PathBuf)],
) -> Result<()> {
    for (path, relative) in absent {
        if moved.iter().any(|(original, _)| original == path) {
            return Err(changed_during_pull(relative));
        }
    }
    Ok(())
}

/// Copy each existing file of `paths` (all under `saves_dir`) into a new folder under
/// `safety.root`, keeping its path below `saves_dir`. `None` when none exists. On a failure
/// the new folder is removed.
fn safety_copy(safety: Safety<'_>, saves_dir: &Path, paths: &[PathBuf]) -> Result<Option<PathBuf>> {
    let present: Vec<&PathBuf> = paths
        .iter()
        .filter(|path| path.symlink_metadata().is_ok_and(|m| m.is_file()))
        .collect();
    if present.is_empty() {
        return Ok(None);
    }
    let failed = |path: &Path, error: std::io::Error| {
        Error::Io(format!(
            "could not keep a safety copy in {}: {error}; nothing was replaced",
            path.display()
        ))
    };
    fs::create_dir_all(safety.root).map_err(|e| failed(safety.root, e))?;
    let stamp = crate::stamp::entry_stamp(safety.now);
    let mut dir = safety.root.join(&stamp);
    let mut n = 1;
    loop {
        match fs::create_dir(&dir) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => {
                n += 1;
                dir = safety.root.join(format!("{stamp}-{n}"));
            }
            Err(error) => return Err(failed(&dir, error)),
        }
    }
    for path in present {
        // A path outside the saves folder is refused; joined as it is, it would be copied onto
        // itself. The bytes go into a new file of our own (`fs::copy` would carry a read-only
        // save's permissions), flushed through that writable handle.
        let copied = path
            .strip_prefix(saves_dir)
            .map_err(std::io::Error::other)
            .and_then(|relative| {
                let to = dir.join(relative);
                to.parent().map_or(Ok(()), fs::create_dir_all)?;
                let mut out = fs::File::create(&to)?;
                std::io::copy(&mut fs::File::open(path)?, &mut out)?;
                out.sync_all()
            });
        if let Err(error) = copied {
            let _ = fs::remove_dir_all(&dir);
            return Err(failed(&dir, error));
        }
    }
    guard_point("copied");
    Ok(Some(dir))
}

/// After a rollback, the pull's `error`. When `whole`, the files a safety copy holds are back
/// in place and the copy is removed; otherwise it is kept and the error names its folder.
fn drop_copy(copy: &Option<PathBuf>, rollback: RolledBack, error: Error) -> Error {
    if rollback.guarded && !rollback.whole {
        let mut message = error.to_string().replace("; nothing was replaced", "");
        message.push_str("; the pull was NOT fully restored");
        for aside in rollback.unrestored {
            if aside.symlink_metadata().is_ok() {
                message.push_str(&format!("; old save remains at {}", aside.display()));
            } else {
                message.push_str(&format!(
                    "; the old save set aside at {} is gone; it is kept in the safety copy folder",
                    aside.display()
                ));
            }
        }
        if let Some(dir) = copy {
            message.push_str(&format!(
                "; the saves as they were are kept in {}",
                dir.display()
            ));
        }
        return Error::Io(message);
    }
    match (copy, error) {
        (Some(dir), error) => {
            let _ = fs::remove_dir_all(dir);
            error
        }
        (_, error) => error,
    }
}

/// The commit's result: the counts, the safety copy (if any), and the notes for leftovers that
/// could not be removed (a leftover does not fail a commit that replaced the save).
type Committed = (Counts, Option<PathBuf>, Vec<String>);

fn commit(mut staged: Staged, guard: Option<Guard<'_>>) -> Result<Committed> {
    let parts = std::mem::take(&mut staged.parts);
    let (local, wanted) = (&staged.local, &staged.wanted);
    let saves_dir: &Path = &staged.saves_dir;
    let rollback_guard = guard.as_ref().map(|_| (saves_dir, wanted));
    let fold = staged.fold;
    // Set aside: each old file not kept as it is, then whatever sits on a download's target.
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let (to_move, removed) = move_targets(local, wanted, &parts, saves_dir, fold);
    // K4: refuse any symlink below `saves_dir` before copying or touching anything on disk.
    for path in &to_move {
        if let Err(err) = check_no_link(saves_dir, path) {
            rollback(&[], &parts, &[], rollback_guard);
            return Err(err);
        }
    }
    // K6: keep what is about to be replaced, and refuse when the game wrote since the scan.
    let mut copy = None;
    let mut guarded = false;
    match guard {
        None => {}
        Some(Guard::Make(safety)) => {
            guarded = true;
            match preflight_inner(saves_dir, local, wanted, &parts, fold, safety) {
                Ok(prepared) => copy = prepared.into_copy(),
                Err(error) => {
                    rollback(&[], &parts, &[], rollback_guard);
                    return Err(error);
                }
            }
        }
        Some(Guard::Done(prepared)) => {
            guarded = true;
            copy = prepared.into_copy();
        }
    }
    let kept = if guarded {
        kept_saves(saves_dir, local, wanted)
    } else {
        Vec::new()
    };
    let absent = if guarded {
        absent_targets(saves_dir, local, &to_move, fold)
    } else {
        Vec::new()
    };
    // Leftovers of earlier runs go first, in every folder this commit touches (nothing is set aside
    // yet, so each name found is an earlier run's).
    let mut leftovers = Vec::new();
    let mut folders: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    for path in local
        .files
        .iter()
        .map(|entry| local_path(saves_dir, &entry.path))
        .chain(to_move.iter().cloned())
    {
        folders.extend(path.parent().map(Path::to_path_buf));
    }
    folders.insert(saves_dir.to_path_buf());
    for dir in &folders {
        clear_leftovers(dir, &mut leftovers);
    }
    // A file the game creates at a target that was absent in the scan is caught here, just before
    // the first move: once set aside it would pass unseen.
    if guarded {
        if let Err(err) = check_still_absent(&absent) {
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &[], rollback_guard),
                err,
            ));
        }
    }
    guard_point("before_set_aside");
    let mut visited = std::collections::BTreeSet::new();
    for path in &to_move {
        if guarded {
            // Only scanned old saves can be moved by a guarded pull. Never revisit a path
            // (including a case twin), or move a new file sitting at a part target.
            let key = if fold {
                path.to_string_lossy().to_lowercase()
            } else {
                path.to_string_lossy().into_owned()
            };
            if !visited.insert(key) {
                continue;
            }
            let Some(entry) = local
                .files
                .iter()
                .find(|entry| local_path(saves_dir, &entry.path) == *path)
            else {
                continue;
            };
            if let Err(err) = check_before_set_aside(&[(path.clone(), entry)], &removed) {
                return Err(drop_copy(
                    &copy,
                    rollback(&[], &parts, &moved, rollback_guard),
                    err,
                ));
            }
        }
        if let Err(err) = check_no_link(saves_dir, path) {
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &moved, rollback_guard),
                err,
            ));
        }
        if let Err(err) = set_aside(path, &mut moved) {
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &moved, rollback_guard),
                err,
            ));
        }
        if guarded && !removed.contains(path) && !moved.iter().any(|(original, _)| original == path)
        {
            let relative = path
                .strip_prefix(saves_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &moved, rollback_guard),
                changed_during_pull(&relative),
            ));
        }
        #[cfg(test)]
        guard_point("set_aside");
    }
    guard_point("moved");
    // K4 (a link below the saves folder) must be checked BEFORE the K6 answers;
    // this order is a requirement.
    for path in &to_move {
        if let Err(err) = check_no_link(saves_dir, path) {
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &moved, rollback_guard),
                err,
            ));
        }
    }
    // A save written between the check above and its move aside is caught here, on the moved
    // file (a rename keeps the size and time), and the whole pull is rolled back.
    if guarded {
        let originals: Vec<_> = moved
            .iter()
            .map(|(original, _)| {
                (
                    original.clone(),
                    original
                        .strip_prefix(saves_dir)
                        .unwrap_or(original)
                        .to_string_lossy()
                        .replace('\\', "/"),
                )
            })
            .collect();
        if let Err(err) = check_moved_unwritten(saves_dir, local, &moved)
            .and_then(|()| check_unwritten(&kept))
            .and_then(|()| check_absent_not_moved(&absent, &moved))
            .and_then(|()| check_still_absent(&absent))
            .and_then(|()| check_still_absent(&originals))
        {
            return Err(drop_copy(
                &copy,
                rollback(&[], &parts, &moved, rollback_guard),
                err,
            ));
        }
    }
    // Guarded publication must fail if the game recreated even an originally present target.
    let mut placed: Vec<PathBuf> = Vec::new();
    guard_point("before_place");
    for (part, target) in &parts {
        if let Err(err) = check_no_link(saves_dir, target) {
            let whole = rollback(&placed, &parts, &moved, rollback_guard);
            return Err(drop_copy(&copy, whole, err));
        }
        let publication = if guarded {
            if injected_failure() {
                Err(std::io::Error::other("injected rename failure"))
            } else {
                publish_no_replace(part, target)
            }
        } else {
            rename(part, target)
        };
        if let Err(e) = publication {
            let error = if guarded
                && (e.kind() == std::io::ErrorKind::AlreadyExists
                    || target.symlink_metadata().is_ok())
            {
                changed_during_pull(
                    &target
                        .strip_prefix(saves_dir)
                        .unwrap_or(target)
                        .to_string_lossy()
                        .replace('\\', "/"),
                )
            } else {
                io_err(target, e)
            };
            let whole = rollback(&placed, &parts, &moved, rollback_guard);
            return Err(drop_copy(&copy, whole, error));
        }
        placed.push(target.clone());
        if guarded {
            // A hard-link publication leaves the part name; a native move already removed it.
            let unlinked =
                craft_atomic::retry_rename(craft_atomic::RenameRetry::platform(), || {
                    match fs::remove_file(part) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        result => result,
                    }
                });
            if let Err(error) = unlinked {
                return Err(drop_copy(
                    &copy,
                    rollback(&placed, &parts, &moved, rollback_guard),
                    io_err(part, error),
                ));
            }
        }
        guard_point("placed");
    }
    if guarded {
        // Check every download, whether its target existed in the scan or not, and every
        // deletion target's absence before discarding any old save.
        let checked = check_unwritten(&kept).and_then(|()| {
            check_moved_unwritten(saves_dir, local, &moved)?;
            for path in &removed {
                check_no_link(saves_dir, path)?;
                let relative = path
                    .strip_prefix(saves_dir)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/");
                check_still_absent(&[(path.clone(), relative)])?;
            }
            for path in &placed {
                if !wanted.files.iter().any(|entry| {
                    local_path(saves_dir, &entry.path) == *path && has_downloaded_bytes(path, entry)
                }) {
                    let relative = path
                        .strip_prefix(saves_dir)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    return Err(changed_during_pull(&relative));
                }
            }
            Ok(())
        });
        if let Err(error) = checked {
            return Err(drop_copy(
                &copy,
                rollback(&placed, &parts, &moved, rollback_guard),
                error,
            ));
        }
        // The smallest remaining window is between this final check and deleting the asides:
        // a running game cannot be made to participate in a filesystem transaction.
    }
    // Commit: the old files are gone for good, then their emptied folders go. The save is replaced
    // already, so a delete that fails does not fail the pull: the leftover is named in the notes
    // and the next commit's start-up clears it.
    for (_, aside) in &moved {
        if let Err(error) = remove_clearing_read_only(aside) {
            leftovers.push(format!(
                "{} could not be removed ({error}); the next save clears it",
                aside.display()
            ));
        }
    }
    for path in &removed {
        let mut folder = path.parent().map(Path::to_path_buf);
        while let Some(dir) = folder {
            if dir == saves_dir || !dir.starts_with(saves_dir) || fs::remove_dir(&dir).is_err() {
                break;
            }
            folder = dir.parent().map(Path::to_path_buf);
        }
    }
    Ok((
        Counts {
            downloaded: parts.len() as u32,
            deleted: removed.len() as u32,
            ..Counts::default()
        },
        copy,
        leftovers,
    ))
}

/// Make `saves_dir` hold exactly `wanted` (the files of history entry `entry`): `stage_entry`,
/// then `commit_staged`. A hash mismatch is `Error::Server` and nothing is replaced.
pub fn download_entry(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
) -> Result<Counts> {
    download(
        remote, layout, game, entry, wanted, saves_dir, local, FOLD_CASE,
    )
}

/// `download_entry` for a pull (K6): `stage_entry`, then `commit_staged_guarded`.
#[allow(clippy::too_many_arguments)]
pub fn download_entry_guarded(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
    safety: Safety<'_>,
) -> Result<Committed> {
    commit_staged_guarded(
        stage(
            remote, layout, game, entry, wanted, saves_dir, local, FOLD_CASE,
        )?,
        safety,
    )
}

/// `download_entry` with the name comparison given (`fold`: case-insensitive names).
#[allow(clippy::too_many_arguments)]
fn download(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    wanted: &SaveSet,
    saves_dir: &Path,
    local: &SaveSet,
    fold: bool,
) -> Result<Counts> {
    commit_staged(stage(
        remote, layout, game, entry, wanted, saves_dir, local, fold,
    )?)
    .map(|(counts, _)| counts)
}

/// The file list of history entry `entry` (its `RECORD`). Missing: `Error::NotFound`;
/// unreadable: `Error::StateInvalid`.
pub fn read_record(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
) -> Result<SaveSet> {
    let (bytes, _) = remote.get(&format!("{}/{RECORD}", layout.entry_dir(game, entry)))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| Error::StateInvalid(format!("{entry}/{RECORD}: {e}")))
}

/// Write `card` as `history/<entry>/` + `card::CARD_FILE`, and the picture first when given
/// (`(file name, bytes)`, the name being `card::PictureKind::file_name`). Called by `sync::push`
/// after `upload_entry` and before `state.json`; `upload_entry` is unchanged. A picture name
/// that is not one of the two is `Error::StateInvalid`.
pub fn put_card(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    card: &Card,
    picture: Option<(&str, &[u8])>,
) -> Result<()> {
    let dir = layout.entry_dir(game, entry);
    if let Some((name, bytes)) = picture {
        if kind_of(name).is_none() {
            return Err(Error::StateInvalid(format!("not a picture name: {name}")));
        }
        remote.put(&format!("{dir}/{name}"), bytes, &Precondition::Any)?;
    }
    remote.put(
        &format!("{dir}/{CARD_FILE}"),
        card.to_json().as_bytes(),
        &Precondition::Any,
    )?;
    Ok(())
}

/// The card of history entry `entry`. Missing or unreadable is `Ok(None)` (old entries have
/// none); only a server failure is an error.
pub fn read_card(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
) -> Result<Option<Card>> {
    match remote.get(&format!("{}/{CARD_FILE}", layout.entry_dir(game, entry))) {
        Ok((bytes, _)) => Ok(std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| Card::from_json(text).ok())),
        Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The picture named by `card.picture` in entry `entry`: its bytes and MIME type
/// (`card::PictureKind::mime`). No picture is `Error::NotFound`.
pub fn get_picture(
    remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
    card: &Card,
) -> Result<(Vec<u8>, String)> {
    let missing = || Error::NotFound(format!("a picture in {entry}"));
    let kind = card
        .picture
        .as_deref()
        .and_then(kind_of)
        .ok_or_else(missing)?;
    let path = format!("{}/{}", layout.entry_dir(game, entry), kind.file_name());
    match remote.get(&path) {
        Ok((bytes, _)) => Ok((bytes, kind.mime().to_string())),
        Err(Error::NotFound(_)) => Err(missing()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::MemoryRemote;
    use crate::scan::scan;

    const GAME: &str = "fixture";

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = crate::gamefiles::readonly::remove_tree_writable(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn folder(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("save-relay-transfer-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    /// Publish `files` as one history entry on `remote`; returns the entry name and its set.
    fn publish(remote: &MemoryRemote, tag: &str, files: &[(&str, &[u8])]) -> (String, SaveSet) {
        let src = folder(&format!("{tag}-src"));
        for (path, bytes) in files {
            fs::write(src.join(path), bytes).unwrap();
        }
        let set = scan(&src, &["**".to_string()], &[]).unwrap();
        let layout = Layout::new("root").unwrap();
        let entry = format!("{tag}-entry");
        ensure_dir(remote, &layout.history_dir(GAME)).unwrap();
        upload_entry(remote, &layout, GAME, &entry, &src, &set).unwrap();
        (entry, set)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// S10: the third place fails after two files were placed; the folder must hold the old
    /// revision, whole, with no part, aside or new file left.
    #[test]
    fn a_rename_failure_midway_leaves_the_old_revision_whole() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(
            &remote,
            "midway",
            &[
                ("a.sav", b"new-a"),
                ("b.sav", b"new-b"),
                ("c.sav", b"new-c"),
            ],
        );
        let saves = folder("midway-saves");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        fs::write(saves.join("b.sav"), b"old-b").unwrap();
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        // Moving the two old files aside takes two renames, then placing a and b takes two more:
        // the fifth rename, placing c, fails only if the first four succeed.
        RENAMES_LEFT.with(|cell| cell.set(Some(4)));
        let result = download_entry(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
        );
        RENAMES_LEFT.with(|cell| cell.set(None));
        assert!(result.is_err());
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
    }

    /// K6: two old saves, `new-*` on the server, and a guarded pull run with `hook` at its
    /// `copied` / `moved` points and `renames` successful renames (`None`: no failure). Returns
    /// the result, the saves folder and the safety root.
    fn guarded_pull(
        tag: &str,
        renames: Option<usize>,
        hook: impl Fn(&str, &Path) + 'static,
    ) -> (Result<Committed>, TempDir, TempDir) {
        guarded_pull_with(tag, renames, false, hook)
    }

    /// `guarded_pull`, with `a.sav` made read-only before the scan when `read_only`.
    fn guarded_pull_with(
        tag: &str,
        renames: Option<usize>,
        read_only: bool,
        hook: impl Fn(&str, &Path) + 'static,
    ) -> (Result<Committed>, TempDir, TempDir) {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, tag, &[("a.sav", b"new-a"), ("b.sav", b"new-b")]);
        let saves = folder(&format!("{tag}-saves"));
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        fs::write(saves.join("b.sav"), b"old-b").unwrap();
        if read_only {
            let mut permissions = fs::metadata(saves.join("a.sav")).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(saves.join("a.sav"), permissions).unwrap();
        }
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        let root = folder(&format!("{tag}-safety"));
        let dir = saves.to_path_buf();
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(move |point| hook(point, &dir))));
        RENAMES_LEFT.with(|cell| cell.set(renames));
        let result = download_entry_guarded(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
            Safety {
                root: &root,
                now: 1_793_476_260,
            },
        );
        RENAMES_LEFT.with(|cell| cell.set(None));
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        (result, saves, root)
    }

    /// A guarded pull of `wanted_files` over a saves folder holding `local_files`, run with `hook`
    /// at its `copied` / `moved` points. Returns the result, the saves folder and the safety root.
    fn guarded_pull_from(
        tag: &str,
        wanted_files: &[(&str, &[u8])],
        local_files: &[(&str, &[u8])],
        hook: impl Fn(&str, &Path) + 'static,
    ) -> (Result<Committed>, TempDir, TempDir) {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, tag, wanted_files);
        let saves = folder(&format!("{tag}-saves"));
        for (path, bytes) in local_files {
            fs::write(saves.join(path), bytes).unwrap();
        }
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        let root = folder(&format!("{tag}-safety"));
        let dir = saves.to_path_buf();
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(move |point| hook(point, &dir))));
        RENAMES_LEFT.with(|cell| cell.set(None));
        let result = download_entry_guarded(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
            Safety {
                root: &root,
                now: 1_793_476_260,
            },
        );
        RENAMES_LEFT.with(|cell| cell.set(None));
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        (result, saves, root)
    }

    /// The game appends to `path` (a running game writing a save).
    fn game_writes(path: &Path) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, b"+progress").unwrap();
    }

    /// Restore must run the full K6 preflight before doing any server work, including checks
    /// for saves it keeps and download targets absent in the scan, on both sides of the copy.
    #[test]
    fn restore_preflight_checks_kept_saves_and_absent_targets() {
        for when in ["before", "copied"] {
            for changed in ["b.sav", "c.sav"] {
                let tag = format!("restore-preflight-{when}-{changed}");
                let remote = MemoryRemote::new();
                let (entry, wanted) = publish(
                    &remote,
                    &tag,
                    &[
                        ("a.sav", b"new-a"),
                        ("b.sav", b"same-b"),
                        ("c.sav", b"new-c"),
                    ],
                );
                let saves = folder(&format!("{tag}-saves"));
                fs::write(saves.join("a.sav"), b"old-a").unwrap();
                fs::write(saves.join("b.sav"), b"same-b").unwrap();
                let local = scan(&saves, &["**".into()], &[]).unwrap();
                let staged = stage_entry(
                    &remote,
                    &Layout::new("root").unwrap(),
                    GAME,
                    &entry,
                    &wanted,
                    &saves,
                    &local,
                )
                .unwrap();
                let root = folder(&format!("{tag}-safety"));
                let path = saves.join(changed);
                if when == "before" {
                    fs::write(&path, b"game-progress").unwrap();
                } else {
                    GUARD_HOOK.with(|cell| {
                        *cell.borrow_mut() = Some(Box::new(move |point| {
                            if point == "copied" {
                                fs::write(&path, b"game-progress").unwrap();
                            }
                        }));
                    });
                }
                let result = preflight(
                    &staged,
                    Safety {
                        root: &root,
                        now: 1_793_476_260,
                    },
                );
                GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
                assert!(
                    matches!(result, Err(Error::Io(ref message))
                    if message.contains(&format!("{changed} changed during the pull"))),
                    "{result:?}"
                );
                drop(staged);
                assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
                assert_eq!(fs::read(saves.join(changed)).unwrap(), b"game-progress");
                assert!(names(&root).is_empty());
                assert!(names(&saves)
                    .iter()
                    .all(|name| !name.contains("save-relay")));
            }
        }
    }

    /// A restore's prepared copy is reused once, while its commit still has K6's publication
    /// and rollback checks. A game save recreated just before publication must survive.
    #[test]
    fn prepared_restore_reuses_its_copy_and_preserves_late_game_writes() {
        for collision in [false, true] {
            let tag = format!("prepared-restore-{collision}");
            let remote = MemoryRemote::new();
            let (entry, wanted) =
                publish(&remote, &tag, &[("a.sav", b"new-a"), ("b.sav", b"new-b")]);
            let saves = folder(&format!("{tag}-saves"));
            fs::write(saves.join("a.sav"), b"old-a").unwrap();
            fs::write(saves.join("b.sav"), b"old-b").unwrap();
            let local = scan(&saves, &["**".into()], &[]).unwrap();
            let staged = stage_entry(
                &remote,
                &Layout::new("root").unwrap(),
                GAME,
                &entry,
                &wanted,
                &saves,
                &local,
            )
            .unwrap();
            let root = folder(&format!("{tag}-safety"));
            let prepared = preflight(
                &staged,
                Safety {
                    root: &root,
                    now: 1_793_476_260,
                },
            )
            .unwrap();
            let copy = prepared.copy.clone().unwrap();
            let dir = saves.to_path_buf();
            GUARD_HOOK.with(|cell| {
                *cell.borrow_mut() = Some(Box::new(move |point| {
                    assert_ne!(point, "copied", "a prepared restore must not copy twice");
                    if collision && point == "before_place" {
                        fs::write(dir.join("a.sav"), b"game-progress").unwrap();
                    }
                }));
            });
            let result = commit_staged_prepared(staged, prepared);
            GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
            assert_eq!(names(&root).len(), 1);
            assert_eq!(fs::read(copy.join("a.sav")).unwrap(), b"old-a");
            if collision {
                let message = k6_message(result, "a.sav");
                assert!(message.contains("NOT fully restored"), "{message}");
                assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game-progress");
                assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
                assert_eq!(
                    fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
                    b"old-a"
                );
            } else {
                let (counts, kept_copy, _) = result.unwrap();
                assert_eq!(kept_copy, Some(copy));
                assert_eq!(counts.downloaded, 2);
                assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
                assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"new-b");
                assert_eq!(names(&saves), ["a.sav", "b.sav"]);
            }
        }
    }

    fn assert_changed_error(result: Result<Committed>) {
        match result {
            Err(Error::Io(message)) => assert!(
                message.contains("a.sav changed during the pull"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_rewrite_with_unchanged_size_and_mtime_is_detected() {
        let saves = folder("same-size-rewrite");
        let path = saves.join("a.sav");
        fs::write(&path, b"old").unwrap();
        let time = fs::metadata(&path).unwrap().modified().unwrap();
        let local = scan(&saves, &["**".into()], &[]).unwrap();
        let mut file = fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, b"new").unwrap();
        file.set_modified(time).unwrap();
        assert!(matches!(check_unwritten(&[(path, &local.files[0])]),
            Err(Error::Io(message)) if message.contains("a.sav changed during the pull")));
    }

    /// K6: a save written after the safety copy (the check after the copy) stops the pull; the
    /// copy is removed and nothing is replaced.
    #[test]
    fn a_write_after_the_safety_copy_stops_the_pull() {
        let (result, saves, root) = guarded_pull("after-copy", None, |point, saves| {
            if point == "copied" {
                game_writes(&saves.join("a.sav"));
            }
        });
        assert_changed_error(result);
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a+progress");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(
            names(&root).is_empty(),
            "no copy of a pull that did not happen"
        );
    }

    /// K6: a save written after its last check but before its move aside is caught on the
    /// moved file; the set-aside files go back, the parts go, and the copy is removed.
    #[test]
    fn a_write_caught_on_the_moved_aside_file_rolls_the_pull_back() {
        let (result, saves, root) = guarded_pull("after-aside", None, |point, saves| {
            if point == "moved" {
                game_writes(&aside_path(&saves.join("a.sav")));
            }
        });
        assert_changed_error(result);
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a+progress");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty());
    }

    /// K6: a file the game creates at a download target that was absent in the scan, after the
    /// safety copy, stops the pull; the new file stays with its bytes, and nothing is replaced.
    #[test]
    fn a_file_created_at_a_download_target_after_the_copy_stops_the_pull() {
        let (result, saves, root) = guarded_pull_from(
            "create-target",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"old-a")],
            |point, saves| {
                if point == "copied" {
                    fs::write(saves.join("b.sav"), b"late-b").unwrap();
                }
            },
        );
        match result {
            Err(Error::Io(message)) => assert!(
                message.contains("b.sav changed during the pull"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"], "no part file is left");
        assert!(
            names(&root).is_empty(),
            "no copy of a pull that did not happen"
        );
    }

    /// K6 + S11: a case-only rename (`Save.sav` -> `save.sav`) is not treated as an absent target
    /// when `fold` is true, and is treated as absent when `fold` is false.
    #[test]
    fn absent_targets_folds_case_when_requested() {
        let saves = Path::new("saves");
        let local = SaveSet {
            files: vec![FileEntry {
                path: "Save.sav".into(),
                size: 3,
                mtime: 0,
                sha256: "0".into(),
            }],
        };
        let to_move = vec![
            local_path(saves, "Save.sav"),
            local_path(saves, "save.sav"),
            local_path(saves, "new.sav"),
        ];
        assert_eq!(
            absent_targets(saves, &local, &to_move, true),
            vec![(local_path(saves, "new.sav"), "new.sav".to_string())]
        );
        assert_eq!(
            absent_targets(saves, &local, &to_move, false),
            vec![
                (local_path(saves, "save.sav"), "save.sav".to_string()),
                (local_path(saves, "new.sav"), "new.sav".to_string()),
            ]
        );
    }

    /// K6: a file created at an absent target during the set-aside loop (and moved aside by
    /// `set_aside`) is caught by `check_absent_not_moved` with the same error message.
    #[test]
    fn an_absent_target_moved_aside_is_reported_as_changed() {
        let saves = Path::new("saves");
        let absent = vec![(local_path(saves, "b.sav"), "b.sav".to_string())];
        let a = local_path(saves, "a.sav");
        let b = local_path(saves, "b.sav");
        assert!(check_absent_not_moved(&absent, &[(a.clone(), aside_path(&a))]).is_ok());
        let moved = vec![(a.clone(), aside_path(&a)), (b.clone(), aside_path(&b))];
        match check_absent_not_moved(&absent, &moved) {
            Err(Error::Io(message)) => assert!(
                message.contains("b.sav changed during the pull"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }

    /// K6: a save the pull keeps as it is (same sha256 in the scan and the wanted list) that the
    /// game rewrites during the pull stops the pull, so old and new saves are never mixed.
    #[test]
    fn a_kept_save_rewritten_during_the_pull_stops_it() {
        let (result, saves, root) = guarded_pull_from(
            "kept-rewritten",
            &[("a.sav", b"new-a"), ("b.sav", b"same-b")],
            &[("a.sav", b"old-a"), ("b.sav", b"same-b")],
            |point, saves| {
                if point == "copied" {
                    game_writes(&saves.join("b.sav"));
                }
            },
        );
        match result {
            Err(Error::Io(message)) => assert!(
                message.contains("b.sav changed during the pull"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"same-b+progress");
        assert_eq!(names(&saves), ["a.sav", "b.sav"], "no part file is left");
        assert!(
            names(&root).is_empty(),
            "no copy of a pull that did not happen"
        );
    }

    fn k6_message(result: Result<Committed>, relative: &str) -> String {
        let Err(Error::Io(message)) = result else {
            panic!("expected a K6 error, got {result:?}");
        };
        assert!(
            message.contains(&format!("{relative} changed during the pull")),
            "{message}"
        );
        assert!(
            message.contains("the game may be writing its saves"),
            "{message}"
        );
        assert!(
            message.contains("Quit the game and pull again"),
            "{message}"
        );
        message
    }

    /// Finding 1: the game recreates a.sav after its first set-aside, before the duplicate
    /// part-target visit; the new save must stay at its original name and stop the pull.
    #[test]
    fn duplicate_set_aside_entries_never_delete_a_game_written_save() {
        let first = std::cell::Cell::new(true);
        let (result, saves, root) = guarded_pull("duplicate-aside", None, move |point, saves| {
            if point == "set_aside" && first.replace(false) {
                fs::write(saves.join("a.sav"), b"game-a").unwrap();
            }
        });
        assert!(
            result.is_err(),
            "finding 1: duplicate set-aside silently accepted the game save"
        );
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
            b"old-a"
        );
        assert_eq!(names(&saves), [".save-relay-prev-a.sav", "a.sav", "b.sav"]);
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
    }

    /// Finding 2: unlink a kept save after the copy, after set-aside, or after placement;
    /// every expected-present check must abort rather than accept a missing kept save.
    #[test]
    fn deleted_kept_files_are_never_silently_ignored() {
        for when in ["copied", "moved", "placed"] {
            let (result, saves, root) = guarded_pull_from(
                &format!("deleted-kept-{when}"),
                &[("a.sav", b"same-a"), ("b.sav", b"new-b")],
                &[("a.sav", b"same-a"), ("b.sav", b"old-b")],
                move |point, saves| {
                    if point == when {
                        fs::remove_file(saves.join("a.sav")).unwrap();
                    }
                },
            );
            assert!(
                result.is_err(),
                "finding 2: missing kept save was ignored at {when}"
            );
            k6_message(result, "a.sav");
            assert!(!saves.join("a.sav").exists());
            assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
            assert_eq!(names(&saves), ["b.sav"]);
            assert!(names(&root).is_empty());
        }
    }

    /// Finding 3: after b.sav is placed, the game recreates a.sav, a deletion target already
    /// set aside; the final check must abort and preserve both the game save and old aside.
    #[test]
    fn recreated_deletion_targets_are_rechecked_after_placement() {
        let (result, saves, root) = guarded_pull_from(
            "recreated-deletion",
            &[("b.sav", b"new-b")],
            &[("a.sav", b"old-a"), ("b.sav", b"old-b")],
            |point, saves| {
                if point == "placed" {
                    fs::write(saves.join("a.sav"), b"game-a").unwrap();
                }
            },
        );
        assert!(
            result.is_err(),
            "finding 3: recreated deletion target escaped the final check"
        );
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
            b"old-a"
        );
        assert_eq!(names(&saves), [".save-relay-prev-a.sav", "a.sav", "b.sav"]);
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
    }

    /// Finding 5: rewrite the first originally-present download with the same size and mtime
    /// while the second download is pending; the final hash check must preserve the rewrite.
    #[test]
    fn originally_present_downloads_are_hashed_again_after_placement() {
        let first = std::cell::Cell::new(true);
        let (result, saves, root) =
            guarded_pull("present-after-placement", None, move |point, saves| {
                if point == "placed" && first.replace(false) {
                    let path = saves.join("a.sav");
                    let time = fs::metadata(&path).unwrap().modified().unwrap();
                    fs::write(&path, b"game!").unwrap();
                    fs::File::options()
                        .write(true)
                        .open(path)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                }
            });
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game!");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
            b"old-a"
        );
        assert_eq!(names(&root).len(), 1);
    }

    /// A replaced save disappearing before its move is an error, but a local-only save the
    /// pull itself deletes may disappear at the same point without blocking the pull.
    #[test]
    fn only_deletion_targets_may_be_missing_before_set_aside() {
        for when in ["copied", "before_set_aside"] {
            let (result, saves, root) =
                guarded_pull("missing-replaced", None, move |point, saves| {
                    if point == when {
                        fs::remove_file(saves.join("a.sav")).unwrap();
                    }
                });
            k6_message(result, "a.sav");
            assert!(!saves.join("a.sav").exists());
            assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
            assert!(names(&root).is_empty());

            let (result, saves, _root) = guarded_pull_from(
                "missing-deletion",
                &[("b.sav", b"new-b")],
                &[("a.sav", b"old-a"), ("b.sav", b"old-b")],
                move |point, saves| {
                    if point == when {
                        fs::remove_file(saves.join("a.sav")).unwrap();
                    }
                },
            );
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(names(&saves), ["b.sav"]);
            assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"new-b");
        }
    }

    /// The game removes an aside while publication is running; every recorded aside must
    /// still exist and match its scan before cleanup, so the safety copy remains recoverable.
    #[test]
    fn a_missing_aside_after_placement_stops_the_pull() {
        let first = std::cell::Cell::new(true);
        let (result, saves, root) = guarded_pull("missing-aside", None, move |point, saves| {
            if point == "placed" && first.replace(false) {
                fs::remove_file(aside_path(&saves.join("a.sav"))).unwrap();
            }
        });
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(names(&saves), ["b.sav"]);
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
    }

    /// The unrestored-aside message follows the aside: when an external process removed it
    /// before the rollback, the message says it is gone and names the safety copy, never
    /// "old save remains at" a file that is gone; an aside still in place keeps the wording.
    #[test]
    fn the_unrestored_aside_message_says_where_the_old_save_is() {
        let first = std::cell::Cell::new(true);
        let (result, saves, root) =
            guarded_pull("gone-aside-message", None, move |point, saves| {
                if point == "placed" && first.replace(false) {
                    fs::remove_file(aside_path(&saves.join("a.sav"))).unwrap();
                }
            });
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert!(!message.contains("old save remains at"), "{message}");
        let gone = aside_path(&saves.join("a.sav"));
        assert!(message.contains(&gone.display().to_string()), "{message}");
        assert!(message.contains("is gone"), "{message}");
        assert!(message.contains("safety copy"), "{message}");
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert!(message.contains(&copies[0]), "{message}");
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
        assert_eq!(names(&saves), ["b.sav"]);

        let (result, saves, _root) = guarded_pull("kept-aside-message", None, |point, saves| {
            if point == "moved" {
                fs::write(saves.join("a.sav"), b"late-a").unwrap();
            }
        });
        let message = k6_message(result, "a.sav");
        let aside = aside_path(&saves.join("a.sav"));
        assert!(message.contains("old save remains at"), "{message}");
        assert!(message.contains(&aside.display().to_string()), "{message}");
        assert!(!message.contains("is gone"), "{message}");
        assert_eq!(fs::read(aside).unwrap(), b"old-a");
    }

    /// Finding 1, case twins: drive a folded Save.sav -> save.sav replacement and recreate
    /// the target after the old spelling moves; the second spelling must never be set aside.
    #[test]
    fn case_twin_set_aside_entries_never_revisit_a_game_written_save() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, "guarded-fold", &[("save.sav", b"new")]);
        let saves = folder("guarded-fold-saves");
        fs::write(saves.join("Save.sav"), b"old").unwrap();
        let local = scan(&saves, &["**".into()], &[]).unwrap();
        let staged = stage(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
            true,
        )
        .unwrap();
        let root = folder("guarded-fold-safety");
        let dir = saves.to_path_buf();
        let visits = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = visits.clone();
        GUARD_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |point| {
                if point == "set_aside" {
                    count.set(count.get() + 1);
                    fs::write(dir.join("save.sav"), b"game").unwrap();
                }
            }))
        });
        let result = commit_staged_guarded(
            staged,
            Safety {
                root: &root,
                now: 1_793_476_260,
            },
        );
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        assert_eq!(visits.get(), 1, "visit each folded path once");
        assert!(
            matches!(result, Err(Error::Io(message)) if message.contains("changed during the pull"))
        );
        assert_eq!(fs::read(saves.join("save.sav")).unwrap(), b"game");
        // Linux can restore the distinct old spelling; a case-folding volume retains its aside.
        let restored = if saves.join("Save.sav").exists()
            && fs::read(saves.join("Save.sav")).unwrap() == b"old"
        {
            saves.join("Save.sav")
        } else {
            aside_path(&saves.join("Save.sav"))
        };
        assert_eq!(fs::read(restored).unwrap(), b"old");
    }

    /// Finding 6: a nested target appears just before publication; its collision message
    /// uses the save set's forward-slash relative path on every host platform.
    #[test]
    fn nested_publication_collisions_use_forward_slashes() {
        let saves = folder("nested-collision-saves");
        fs::create_dir(saves.join("slot")).unwrap();
        let target = saves.join("slot/a.sav");
        fs::write(&target, b"new-a").unwrap();
        let wanted = scan(&saves, &["**".into()], &[]).unwrap();
        let part = saves.join("slot/a.save-relay-part");
        fs::rename(&target, &part).unwrap();
        let local = SaveSet { files: Vec::new() };
        let staged = Staged {
            parts: vec![(part, target.clone())],
            local,
            wanted,
            saves_dir: saves.to_path_buf(),
            fold: FOLD_CASE,
        };
        let root = folder("nested-collision-safety");
        GUARD_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |point| {
                if point == "before_place" {
                    fs::write(&target, b"game-a").unwrap();
                }
            }))
        });
        let result = commit_staged_guarded(
            staged,
            Safety {
                root: &root,
                now: 1_793_476_260,
            },
        );
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        k6_message(result, "slot/a.sav");
        assert_eq!(fs::read(saves.join("slot/a.sav")).unwrap(), b"game-a");
        assert_eq!(names(&saves.join("slot")), ["a.sav"]);
    }

    #[test]
    fn a_late_absent_target_is_not_replaced_during_publication() {
        let (result, saves, root) = guarded_pull_from(
            "late-absent-publication",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"old-a")],
            |point, saves| {
                if point == "before_place" {
                    fs::write(saves.join("b.sav"), b"late-b").unwrap();
                }
            },
        );
        k6_message(result, "b.sav");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(
            names(&saves),
            ["a.sav", "b.sav"],
            "parts and asides are gone"
        );
        assert!(names(&root).is_empty(), "every original was restored");
    }

    #[test]
    fn a_recreated_original_survives_publication_and_rollback() {
        let (result, saves, root) = guarded_pull("recreated-original", None, |point, saves| {
            if point == "moved" {
                fs::write(saves.join("a.sav"), b"late-a").unwrap();
            }
        });
        let message = k6_message(result, "a.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert!(!message.contains("nothing was replaced"), "{message}");
        let aside = aside_path(&saves.join("a.sav"));
        assert!(message.contains(&aside.display().to_string()), "{message}");
        assert_eq!(fs::read(aside).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"late-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), [".save-relay-prev-a.sav", "a.sav", "b.sav"]);
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert!(message.contains(&copies[0]), "{message}");
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
    }

    #[test]
    fn an_absent_target_abort_does_not_overwrite_a_recreated_original() {
        let (result, saves, root) = guarded_pull_from(
            "abort-collision",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"old-a")],
            |point, saves| {
                if point == "moved" {
                    fs::write(saves.join("a.sav"), b"late-a").unwrap();
                    fs::write(saves.join("b.sav"), b"late-b").unwrap();
                }
            },
        );
        let message = k6_message(result, "b.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert!(!message.contains("nothing was replaced"), "{message}");
        let aside = aside_path(&saves.join("a.sav"));
        assert!(message.contains(&aside.display().to_string()), "{message}");
        assert_eq!(fs::read(aside).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"late-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(names(&saves), [".save-relay-prev-a.sav", "a.sav", "b.sav"]);
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert!(message.contains(&copies[0]), "{message}");
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
    }

    #[test]
    fn a_kept_save_rewritten_while_placing_rolls_back_the_downloads() {
        let (result, saves, root) = guarded_pull_from(
            "kept-during-publication",
            &[("a.sav", b"same-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"same-a"), ("b.sav", b"old-b")],
            |point, saves| {
                if point == "before_place" {
                    game_writes(&saves.join("a.sav"));
                }
            },
        );
        k6_message(result, "a.sav");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"same-a+progress");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty());
    }

    #[test]
    fn a_same_size_kept_rewrite_after_placement_is_hashed_again() {
        let (result, saves, root) = guarded_pull_from(
            "kept-hash-after-publication",
            &[("a.sav", b"same-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"same-a"), ("b.sav", b"old-b")],
            |point, saves| {
                if point == "placed" {
                    let path = saves.join("a.sav");
                    let time = fs::metadata(&path).unwrap().modified().unwrap();
                    fs::write(&path, b"game-a").unwrap();
                    fs::File::options()
                        .write(true)
                        .open(path)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                }
            },
        );
        k6_message(result, "a.sav");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty());
    }

    #[test]
    fn rollback_keeps_a_same_size_game_rewrite_of_a_placed_file() {
        let first = std::cell::Cell::new(true);
        let (result, saves, root) = guarded_pull("placed-rewrite", None, move |point, saves| {
            if point == "placed" && first.replace(false) {
                fs::write(saves.join("a.sav"), b"game!").unwrap();
                fs::write(saves.join("b.sav"), b"late-b").unwrap();
            }
        });
        let message = k6_message(result, "b.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"game!");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
            b"old-a"
        );
        assert_eq!(
            fs::read(aside_path(&saves.join("b.sav"))).unwrap(),
            b"old-b"
        );
        assert_eq!(
            names(&saves),
            [
                ".save-relay-prev-a.sav",
                ".save-relay-prev-b.sav",
                "a.sav",
                "b.sav"
            ]
        );
        assert_eq!(names(&root).len(), 1);
    }

    #[test]
    fn an_originally_absent_download_rewritten_after_placement_stops_the_pull() {
        let (result, saves, root) = guarded_pull_from(
            "absent-after-publication",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"old-a")],
            |point, saves| {
                if point == "placed" && saves.join("b.sav").is_file() {
                    fs::write(saves.join("b.sav"), b"late-b").unwrap();
                }
            },
        );
        let message = k6_message(result, "b.sav");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert_eq!(names(&root).len(), 1);
    }

    #[test]
    fn a_target_created_just_before_set_aside_is_restored_with_its_bytes() {
        let (result, saves, root) = guarded_pull_from(
            "create-before-set-aside",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
            &[("a.sav", b"old-a")],
            |point, saves| {
                if point == "before_set_aside" {
                    fs::write(saves.join("b.sav"), b"late-b").unwrap();
                }
            },
        );
        k6_message(result, "b.sav");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty());
    }

    #[test]
    fn guarded_and_unguarded_commits_publish_the_same_bytes_without_interference() {
        let (result, guarded, root) = guarded_pull("normal-publication", None, |_, _| {});
        let (guarded_counts, copy, notes) = result.unwrap();
        assert!(notes.is_empty());
        let copy = copy.unwrap();
        assert!(copy.starts_with(&*root));
        assert_eq!(fs::read(copy.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(copy.join("b.sav")).unwrap(), b"old-b");
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(
            &remote,
            "normal-unguarded",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
        );
        let saves = folder("normal-unguarded-saves");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        fs::write(saves.join("b.sav"), b"old-b").unwrap();
        let local = scan(&saves, &["**".into()], &[]).unwrap();
        let (counts, notes) = commit_staged(
            stage_entry(
                &remote,
                &Layout::new("root").unwrap(),
                GAME,
                &entry,
                &wanted,
                &saves,
                &local,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(counts.downloaded, guarded_counts.downloaded);
        assert_eq!(counts.deleted, guarded_counts.deleted);
        assert!(notes.is_empty());
        for (name, expected) in [("a.sav", b"new-a"), ("b.sav", b"new-b")] {
            assert_eq!(fs::read(saves.join(name)).unwrap(), expected);
            assert_eq!(fs::read(guarded.join(name)).unwrap(), expected);
        }
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert_eq!(names(&guarded), ["a.sav", "b.sav"]);
    }

    /// Runs `body` with the volume reporting neither a hard link nor a native no-replace move.
    fn without_native_no_replace(body: impl FnOnce()) {
        NO_REPLACE_UNAVAILABLE.with(|cell| cell.set(true));
        body();
        NO_REPLACE_UNAVAILABLE.with(|cell| cell.set(false));
    }

    /// An SD card (exFAT/FAT32) or FUSE storage has neither primitive: a guarded pull must still
    /// replace the saves, keep its safety copy and clean up, not refuse.
    #[test]
    fn a_pull_still_works_on_a_volume_without_hard_links_or_no_replace_moves() {
        without_native_no_replace(|| {
            let (result, saves, root) = guarded_pull_from(
                "no-native-no-replace",
                &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
                &[("a.sav", b"old-a")],
                |_, _| {},
            );
            let (counts, copy, leftovers) = result.unwrap();
            assert_eq!(counts.downloaded, 2);
            assert!(leftovers.is_empty(), "{leftovers:?}");
            assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
            assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"new-b");
            let copy = copy.expect("the safety copy is kept");
            assert_eq!(fs::read(copy.join("a.sav")).unwrap(), b"old-a");
            assert_eq!(
                names(&saves),
                ["a.sav", "b.sav"],
                "no part or aside is left"
            );
            assert_eq!(names(&root).len(), 1);
        });
    }

    /// Without the native primitives the last step still checks the destination: a file the
    /// game created before placement is refused and left alone, as with a hard link.
    #[test]
    fn the_last_step_still_refuses_a_target_created_before_placement() {
        without_native_no_replace(|| {
            let (result, saves, root) = guarded_pull_from(
                "no-native-late-absent",
                &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
                &[("a.sav", b"old-a")],
                |point, saves| {
                    if point == "before_place" {
                        fs::write(saves.join("b.sav"), b"late-b").unwrap();
                    }
                },
            );
            k6_message(result, "b.sav");
            assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
            assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"late-b");
            assert_eq!(names(&saves), ["a.sav", "b.sav"]);
            assert!(names(&root).is_empty(), "every original was restored");
        });
    }

    /// The same, for the rollback: a recreated original is never overwritten by the restore.
    #[test]
    fn the_last_step_keeps_a_recreated_original_during_rollback() {
        without_native_no_replace(|| {
            let (result, saves, _root) =
                guarded_pull("no-native-recreated", None, |point, saves| {
                    if point == "moved" {
                        fs::write(saves.join("a.sav"), b"late-a").unwrap();
                    }
                });
            let message = k6_message(result, "a.sav");
            assert!(message.contains("NOT fully restored"), "{message}");
            assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"late-a");
            assert_eq!(
                fs::read(aside_path(&saves.join("a.sav"))).unwrap(),
                b"old-a"
            );
        });
    }

    #[test]
    fn native_publication_fallback_does_not_replace_an_existing_target() {
        let saves = folder("native-no-replace");
        let source = saves.join("part");
        let target = saves.join("save");
        fs::write(&source, b"download").unwrap();
        fs::write(&target, b"game").unwrap();
        assert!(move_no_replace(&source, &target).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"download");
        assert_eq!(fs::read(&target).unwrap(), b"game");
        fs::remove_file(&target).unwrap();
        move_no_replace(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"download");
        assert!(!source.exists());
    }

    #[test]
    fn an_unguarded_commit_keeps_its_replacing_publication() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, "unguarded-replace", &[("a.sav", b"new-a")]);
        let saves = folder("unguarded-replace-saves");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        let local = scan(&saves, &["**".into()], &[]).unwrap();
        let staged = stage_entry(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
        )
        .unwrap();
        let dir = saves.to_path_buf();
        GUARD_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |point| {
                if point == "before_place" {
                    fs::write(dir.join("a.sav"), b"late-a").unwrap();
                }
            }))
        });
        let result = commit_staged(staged);
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        let (counts, notes) = result.unwrap();
        assert_eq!(counts.downloaded, 1);
        assert!(notes.is_empty());
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
        assert_eq!(names(&saves), ["a.sav"]);
    }

    /// K6: a failed rename while placing the new files rolls the pull back whole and removes
    /// the safety copy (two moves aside and one placement succeed, the second placement fails).
    #[test]
    fn a_failed_placement_rolls_back_and_drops_the_copy() {
        let (result, saves, root) = guarded_pull("placement", Some(3), |_, _| {});
        assert!(result.is_err());
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty());
    }

    /// K6: when the rollback cannot put a save back (something now sits at its name), the
    /// safety copy is kept: it is the only copy of that save under its own name.
    #[test]
    fn an_incomplete_rollback_keeps_the_copy() {
        let (result, _saves, root) = guarded_pull("stuck", Some(2), |point, saves| {
            if point == "moved" {
                fs::create_dir(saves.join("a.sav")).unwrap();
                fs::write(saves.join("a.sav").join("x"), b"x").unwrap();
            }
        });
        let copies = names(&root);
        assert_eq!(copies.len(), 1, "the copy is kept");
        match result {
            Err(Error::Io(message)) => assert!(message.contains(&copies[0]), "{message}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
        assert_eq!(
            fs::read(root.join(&copies[0]).join("b.sav")).unwrap(),
            b"old-b"
        );
    }

    /// K6: a read-only save (0444 on Unix, the read-only attribute on Windows) is still
    /// replaced, and its safety copy is a file of our own that can be written (`fs::copy` would
    /// carry the read-only permission and the flush would be refused).
    #[test]
    fn a_read_only_save_is_kept_and_replaced() {
        let (result, saves, root) = guarded_pull_with("read-only", None, true, |_, _| {});
        let (_, copy, _) = result.unwrap();
        let copy = copy.expect("a copy is named");
        assert!(copy.starts_with(&*root));
        assert_eq!(fs::read(copy.join("a.sav")).unwrap(), b"old-a");
        let kept = fs::metadata(copy.join("a.sav")).unwrap();
        assert!(!kept.permissions().readonly(), "the copy is our own file");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"new-b");
    }

    /// S11: on a case-folding file system `Save.sav` and `save.sav` are one file. The download
    /// replaces it and nothing is counted as deleted.
    #[test]
    fn a_case_only_difference_does_not_delete_the_download() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, "fold", &[("save.sav", b"new")]);
        let saves = folder("fold-saves");
        fs::write(saves.join("Save.sav"), b"old").unwrap();
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        let counts = download(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
            true,
        )
        .unwrap();
        assert_eq!(counts.deleted, 0);
        assert_eq!(fs::read(saves.join("save.sav")).unwrap(), b"new");
        assert_eq!(names(&saves), ["save.sav"]);
    }

    /// A read-only leftover `.save-relay-prev-*` from an earlier failed cleanup is cleared
    /// (made writable first on Windows) at the start of the commit, so it never blocks a pull.
    #[test]
    fn a_leftover_read_only_aside_does_not_block_a_download() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, "leftover", &[("a.sav", b"new-a")]);
        let saves = folder("leftover-saves");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        let leftover = aside_path(&saves.join("a.sav"));
        fs::write(&leftover, b"stale").unwrap();
        let mut permissions = fs::metadata(&leftover).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&leftover, permissions).unwrap();
        // The leftover is reserved, so the scan leaves it out of the local set.
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        download_entry(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
        )
        .unwrap();
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
        assert_eq!(names(&saves), ["a.sav"]);
    }

    /// A moved-aside file that cannot be deleted does not fail the commit: the save is replaced
    /// and the note names the leftover. The next commit's start-up clears every aside leftover,
    /// the numbered ones included.
    #[test]
    fn a_leftover_that_will_not_go_is_noted_and_the_next_commit_clears_it() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(&remote, "lingering", &[("a.sav", b"new-a")]);
        let saves = folder("lingering-saves");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        // Two earlier leftovers hold the first names, so the save is set aside under `-2`.
        fs::write(saves.join(".save-relay-prev-a.sav"), b"stale").unwrap();
        fs::write(saves.join(".save-relay-prev-a.sav-1"), b"stale").unwrap();
        let layout = Layout::new("root").unwrap();
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        DELETES_REFUSED.with(|cell| cell.set(true));
        let (_, leftovers) = commit_staged(
            stage(
                &remote, &layout, GAME, &entry, &wanted, &saves, &local, false,
            )
            .unwrap(),
        )
        .unwrap();
        DELETES_REFUSED.with(|cell| cell.set(false));
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"new-a");
        assert_eq!(leftovers.len(), 3, "{leftovers:?}");
        assert!(leftovers[0].contains(".save-relay-prev-a.sav"));
        assert_eq!(names(&saves).len(), 4, "three leftovers and the save");

        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        let (_, leftovers) = commit_staged(
            stage(
                &remote, &layout, GAME, &entry, &wanted, &saves, &local, false,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_eq!(names(&saves), ["a.sav"]);
    }

    #[test]
    fn a_k4_link_refusal_wins_over_a_k6_change_on_another_file() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        #[cfg(not(any(unix, windows)))]
        fn symlink(_target: &Path, _link: impl AsRef<Path>) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "this target has no symlink support",
            ))
        }

        let outside = folder("link-priority-outside");
        let target = outside.join("secret");
        fs::write(&target, b"outside").unwrap();
        let probe = outside.join("probe");
        if let Err(error) = symlink(&target, &probe) {
            eprintln!("skipped: symlinks unavailable: {error}");
            return;
        }
        fs::remove_file(probe).unwrap();

        let (result, saves, root) = guarded_pull("link-priority", None, move |point, saves| {
            if point == "moved" {
                symlink(&target, saves.join("a.sav")).unwrap();
                fs::create_dir(saves.join("b.sav")).unwrap();
                fs::write(saves.join("b.sav/x"), b"game-b").unwrap();
            }
        });
        let copies = names(&root);
        assert_eq!(copies.len(), 1, "incomplete rollback keeps the copy");
        match result {
            Err(Error::Io(message)) => {
                assert!(message.contains("a.sav"), "{message}");
                assert!(message.contains("symbolic link"), "{message}");
                assert!(!message.contains("changed during the pull"), "{message}");
                assert!(message.contains("NOT fully restored"), "{message}");
                assert!(message.contains(&copies[0]), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav/x")).unwrap(), b"game-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("b.sav"))).unwrap(),
            b"old-b"
        );
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
        assert_eq!(
            fs::read(root.join(&copies[0]).join("b.sav")).unwrap(),
            b"old-b"
        );
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"outside");
    }

    /// With no link to refuse, the post-move K4 pass still leaves a recreated directory
    /// to K6, preserving the game data, the unrestored aside and the safety copy.
    #[test]
    fn a_recreated_directory_without_a_link_still_returns_the_k6_answer() {
        let (result, saves, root) = guarded_pull("directory-k6", None, |point, saves| {
            if point == "moved" {
                fs::create_dir(saves.join("b.sav")).unwrap();
                fs::write(saves.join("b.sav/x"), b"game-b").unwrap();
            }
        });
        let message = k6_message(result, "b.sav");
        assert!(!message.contains("symbolic link"), "{message}");
        assert!(message.contains("NOT fully restored"), "{message}");
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav/x")).unwrap(), b"game-b");
        assert_eq!(
            fs::read(aside_path(&saves.join("b.sav"))).unwrap(),
            b"old-b"
        );
        let copies = names(&root);
        assert_eq!(copies.len(), 1);
        assert!(message.contains(&copies[0]), "{message}");
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
        assert_eq!(
            fs::read(root.join(&copies[0]).join("b.sav")).unwrap(),
            b"old-b"
        );
    }

    /// K4 + K6: a symlink appearing after the safety copy (before set_aside) stops the pull,
    /// rolls back any already-moved file, and drops the safety copy.
    #[cfg(unix)]
    #[test]
    fn a_symlink_appearing_before_set_aside_rolls_back_and_drops_the_copy() {
        let remote = MemoryRemote::new();
        let (entry, wanted) = publish(
            &remote,
            "link-before-aside",
            &[("a.sav", b"new-a"), ("b.sav", b"new-b")],
        );
        let saves = folder("link-before-aside-saves");
        let outside = folder("link-before-aside-outside");
        fs::write(saves.join("a.sav"), b"old-a").unwrap();
        fs::write(outside.join("secret"), b"outside").unwrap();
        let local = scan(&saves, &["**".to_string()], &[]).unwrap();
        let root = folder("link-before-aside-safety");
        let dir = saves.to_path_buf();
        let target = outside.join("secret");
        GUARD_HOOK.with(|cell| {
            *cell.borrow_mut() = Some(Box::new(move |point| {
                if point == "copied" {
                    std::os::unix::fs::symlink(&target, dir.join("b.sav")).unwrap();
                }
            }))
        });
        let result = download_entry_guarded(
            &remote,
            &Layout::new("root").unwrap(),
            GAME,
            &entry,
            &wanted,
            &saves,
            &local,
            Safety {
                root: &root,
                now: 1_793_476_260,
            },
        );
        GUARD_HOOK.with(|cell| *cell.borrow_mut() = None);
        match result {
            Err(Error::Io(message)) => {
                assert!(message.contains("b.sav"), "{message}");
                assert!(message.contains("symbolic link"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"outside");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty(), "complete rollback drops the copy");
    }

    /// K4 + K6: a symlink appearing before placement stops the pull, rolls every set-aside save
    /// back, and drops the safety copy when rollback succeeds whole.
    #[cfg(unix)]
    #[test]
    fn a_symlink_appearing_before_placement_rolls_back_and_drops_the_copy() {
        let outside = folder("link-before-place-outside");
        fs::write(outside.join("secret"), b"outside").unwrap();
        let target = outside.join("secret");
        let (result, saves, root) = guarded_pull("link-before-place", None, move |point, saves| {
            if point == "moved" {
                std::os::unix::fs::symlink(&target, saves.join("a.sav")).unwrap();
            }
        });
        match result {
            Err(Error::Io(message)) => {
                assert!(message.contains("a.sav"), "{message}");
                assert!(message.contains("symbolic link"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(saves.join("a.sav")).unwrap(), b"old-a");
        assert_eq!(fs::read(saves.join("b.sav")).unwrap(), b"old-b");
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"outside");
        assert_eq!(names(&saves), ["a.sav", "b.sav"]);
        assert!(names(&root).is_empty(), "complete rollback drops the copy");
    }

    /// K4 + K6: when rollback after a `check_no_link` failure cannot put a set-aside save back,
    /// the safety copy is kept and named in the error.
    #[cfg(unix)]
    #[test]
    fn a_symlink_before_placement_with_incomplete_rollback_keeps_the_copy() {
        let outside = folder("link-stuck-outside");
        fs::write(outside.join("secret"), b"outside").unwrap();
        let target = outside.join("secret");
        let (result, _saves, root) = guarded_pull("link-stuck", None, move |point, saves| {
            if point == "moved" {
                std::os::unix::fs::symlink(&target, saves.join("a.sav")).unwrap();
                fs::create_dir(saves.join("b.sav")).unwrap();
                fs::write(saves.join("b.sav").join("x"), b"x").unwrap();
            }
        });
        let copies = names(&root);
        assert_eq!(copies.len(), 1, "incomplete rollback keeps the copy");
        match result {
            Err(Error::Io(message)) => {
                assert!(message.contains("a.sav"), "{message}");
                assert!(message.contains("symbolic link"), "{message}");
                assert!(message.contains(&copies[0]), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fs::read(root.join(&copies[0]).join("a.sav")).unwrap(),
            b"old-a"
        );
        assert_eq!(
            fs::read(root.join(&copies[0]).join("b.sav")).unwrap(),
            b"old-b"
        );
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"outside");
    }
}
