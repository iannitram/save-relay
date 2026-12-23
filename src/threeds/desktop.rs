//! The desktop client's file side (#397): a title's save set is collected from Azahar's SD card
//! into a staged folder the engine syncs, and a pulled set is applied back, by the rules of
//! `docs/3ds-layouts.md`, "What each side does".
//!
//! An apply is all or nothing. The new folders are written beside the old ones and checked, a
//! journal names them with the hashes of their files, and then they are swapped in by rename. A
//! run cut short leaves the journal, and [`recover`] puts the old folders back and, when the
//! journal holds it, the last-synced record from before the pull, so the next pull fetches the
//! save again. [`recover`] deletes only folders that still hold what the swap wrote: a card
//! someone played on since stays as it is, with the folders from before set aside
//! ([`KEPT`]). No symbolic link is followed below the SD card folder.

use super::emulator::{refuse_running, Processes};
use super::layout::{
    self, check_archive_path, from_set_path, Archive, ArchiveFile, ExtdataId, TitleId,
    APPLICATION_HIGH, EXTDATA_USER, SAVE_ARCHIVE, SAVE_METADATA,
};
use crate::error::{Error, Result};
use crate::local::LocalStore;
use crate::scan::hash_bytes;
use crate::state::LastSynced;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Where an apply that found no extdata folder keeps the extdata until the game makes one,
/// inside the title's `data/` folder (as the Android fork does).
pub const PENDING_EXTDATA: &str = "00000001.save-relay-extdata-pending";
/// The file of an extdata folder that shows the game made it.
const EXTDATA_METADATA: &str = "metadata";
const NEW: &str = ".save-relay-new";
const OLD: &str = ".save-relay-old";
/// The end of the name of a folder [`recover`] set aside: what a folder held before a cut-short
/// apply, when the card was played on before the apply could be undone. A second one of the same
/// folder ends in `-2`, and so on. Nothing here reads or removes these.
pub const KEPT: &str = ".save-relay-kept";

/// One file's bytes and modification time (newest-wins reads it).
struct Contents {
    bytes: Vec<u8>,
    modified: SystemTime,
}

/// A folder's files by relative `/` path.
type Tree = BTreeMap<String, Contents>;
/// The folders a swap replaces, relative to the SD card folder, with their new files; `None`
/// removes the folder.
type Changes = Vec<(String, Option<Tree>)>;

fn io(path: &Path) -> impl Fn(std::io::Error) -> Error + '_ {
    move |error| Error::Io(format!("{}: {error}", path.display()))
}

fn refused(refusal: impl std::fmt::Display) -> Error {
    Error::StateInvalid(refusal.to_string())
}

/// What is at `path`, without following a link there: `None` when nothing is. A link is refused.
fn entry_at(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(refused(format!(
            "{} is a symbolic link, which is never followed",
            path.display()
        ))),
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(path)(error)),
    }
}

/// `root` joined with the `/`-separated `relative`, with no link on the way.
fn inside(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(refused(format!("{relative:?} leaves its folder")));
        }
        path.push(segment);
        entry_at(&path)?;
    }
    Ok(path)
}

/// The files under `dir`; empty when it is missing. A link, or anything that is neither a file
/// nor a folder, is refused.
fn read_tree(dir: &Path) -> Result<Tree> {
    fn go(dir: &Path, prefix: &str, tree: &mut Tree) -> Result<()> {
        for entry in fs::read_dir(dir).map_err(io(dir))? {
            let entry = entry.map_err(io(dir))?;
            let path = entry.path();
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| refused(format!("{}: the name is not text", path.display())))?;
            let relative = format!("{prefix}{name}");
            let Some(meta) = entry_at(&path)? else {
                continue;
            };
            if meta.is_dir() {
                go(&path, &format!("{relative}/"), tree)?;
            } else if meta.is_file() {
                check_archive_path(&relative).map_err(refused)?;
                let contents = Contents {
                    bytes: fs::read(&path).map_err(io(&path))?,
                    modified: meta.modified().map_err(io(&path))?,
                };
                tree.insert(relative, contents);
            } else {
                return Err(refused(format!("{} is not a file", path.display())));
            }
        }
        Ok(())
    }
    let mut tree = Tree::new();
    if entry_at(dir)?.is_some() {
        go(dir, "", &mut tree)?;
    }
    Ok(tree)
}

/// Writes `tree` into the new folder `dir`, keeping each file's time, then reads it back and
/// compares sizes and hashes.
fn write_tree(dir: &Path, tree: &Tree) -> Result<()> {
    fs::create_dir_all(dir).map_err(io(dir))?;
    for (relative, contents) in tree {
        let path = inside(dir, relative)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io(parent))?;
        }
        let mut file = fs::File::create_new(&path).map_err(io(&path))?;
        file.write_all(&contents.bytes).map_err(io(&path))?;
        file.set_modified(contents.modified).map_err(io(&path))?;
        file.sync_all().map_err(io(&path))?;
    }
    let written = read_tree(dir)?;
    let same = written.len() == tree.len()
        && written.iter().zip(tree).all(|((a, x), (b, y))| {
            a == b && x.bytes.len() == y.bytes.len() && hash_bytes(&x.bytes) == hash_bytes(&y.bytes)
        });
    if !same {
        return Err(Error::Io(format!(
            "{}: what was written is not what was read",
            dir.display()
        )));
    }
    Ok(())
}

/// A layout path without its `sdmc/`: relative to the SD card folder.
fn card_path(user_relative: &str) -> String {
    user_relative
        .strip_prefix("sdmc/")
        .unwrap_or(user_relative)
        .to_string()
}

/// The title's `data/` folder, relative to the SD card folder.
fn data_dir(title: TitleId) -> String {
    card_path(&layout::emulator_title_data_dir(title))
}

fn pending_dir(title: TitleId) -> String {
    format!("{}/{PENDING_EXTDATA}", data_dir(title))
}

/// The extdata folder of `id`, relative to the SD card folder, as it is named on disk: any case.
/// `None` when there is none; two that differ only in case are refused.
fn extdata_folder(sdmc: &Path, id: ExtdataId) -> Result<Option<String>> {
    let wanted = card_path(&layout::emulator_extdata_dir(id));
    let (parent, name) = wanted.rsplit_once('/').unwrap_or(("", &wanted));
    let dir = inside(sdmc, parent)?;
    if entry_at(&dir)?.is_none() {
        return Ok(None);
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(&dir).map_err(io(&dir))? {
        let entry = entry.map_err(io(&dir))?;
        if let Some(on_disk) = entry.file_name().to_str() {
            if on_disk.eq_ignore_ascii_case(name) {
                found.push(format!("{parent}/{on_disk}"));
            }
        }
    }
    if found.len() > 1 {
        return Err(refused(format!(
            "extdata {id} has two folders that differ only in case"
        )));
    }
    let folder = found.pop();
    if let Some(folder) = &folder {
        inside(sdmc, folder)?;
    }
    Ok(folder)
}

/// True when the game made `folder`: its `metadata` file is there.
fn has_metadata(sdmc: &Path, folder: &str) -> Result<bool> {
    let path = inside(sdmc, &format!("{folder}/{EXTDATA_METADATA}"))?;
    Ok(entry_at(&path)?.is_some_and(|m| m.is_file()))
}

/// What must hold before a title is synced, so that nothing is pulled that could not be applied:
/// the game has made its save archive, and each extdata folder that is there has its metadata.
pub fn check_ready(sdmc: &Path, title: TitleId, extdata: &[ExtdataId]) -> Result<()> {
    let metadata = inside(sdmc, &format!("{}/{SAVE_METADATA}", data_dir(title)))?;
    if !entry_at(&metadata)?.is_some_and(|m| m.is_file()) {
        return Err(refused(format!(
            "{title} has no {SAVE_METADATA} here: start the game once"
        )));
    }
    for &id in extdata {
        if let Some(folder) = extdata_folder(sdmc, id)? {
            if !has_metadata(sdmc, &folder)? {
                return Err(refused(format!(
                    "extdata {id} has a folder without its metadata: start the game once"
                )));
            }
        }
    }
    Ok(())
}

/// The application titles whose game has made a save archive on this card, sorted.
pub fn titles(sdmc: &Path) -> Result<Vec<TitleId>> {
    let sample = TitleId::new(u64::from(APPLICATION_HIGH) << 32).map_err(refused)?;
    let data = data_dir(sample);
    let high = data
        .rsplitn(3, '/')
        .nth(2)
        .ok_or_else(|| refused("no title folder"))?;
    let dir = inside(sdmc, high)?;
    let mut found = Vec::new();
    if entry_at(&dir)?.is_none() {
        return Ok(found);
    }
    for entry in fs::read_dir(&dir).map_err(io(&dir))? {
        let name = entry.map_err(io(&dir))?.file_name();
        let Some(low) = name
            .to_str()
            .filter(|n| n.len() == 8)
            .and_then(|n| u32::from_str_radix(n, 16).ok())
        else {
            continue;
        };
        let title =
            TitleId::new((u64::from(APPLICATION_HIGH) << 32) | u64::from(low)).map_err(refused)?;
        if check_ready(sdmc, title, &[]).is_ok() {
            found.push(title);
        }
    }
    found.sort();
    Ok(found)
}

/// Replaces `staging` with the title's save set from the card: the save archive, and each
/// extdata of `extdata` from its folder's `user/`, or from the copy still waiting for the folder.
/// Each file keeps its time. Archive metadata, `icon` and `boss/` are never read into it.
pub fn collect(sdmc: &Path, title: TitleId, extdata: &[ExtdataId], staging: &Path) -> Result<()> {
    check_ready(sdmc, title, extdata)?;
    let mut set = Tree::new();
    let mut take = |archive: Archive, tree: Tree| -> Result<()> {
        for (path, contents) in tree {
            let file = ArchiveFile::new(archive, &path).map_err(refused)?;
            set.insert(file.set_path(), contents);
        }
        Ok(())
    };
    let save = inside(sdmc, &format!("{}/{SAVE_ARCHIVE}", data_dir(title)))?;
    take(Archive::SaveData, read_tree(&save)?)?;
    for &id in extdata {
        let from = match extdata_folder(sdmc, id)? {
            Some(folder) => format!("{folder}/{EXTDATA_USER}"),
            None => format!("{}/{id}", pending_dir(title)),
        };
        take(Archive::ExtData(id), read_tree(&inside(sdmc, &from)?)?)?;
    }
    if staging.exists() {
        fs::remove_dir_all(staging).map_err(io(staging))?;
    }
    write_tree(staging, &set)
}

// ---- the journal ----

#[derive(Debug, Default, Serialize, Deserialize)]
struct Journal {
    sdmc: PathBuf,
    /// The pull this apply belongs to: the game's last-synced record from before it.
    #[serde(default)]
    record: Option<Record>,
    #[serde(default)]
    targets: Vec<Target>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    game: String,
    before: Option<LastSynced>,
}

/// One folder being swapped, relative to the SD card folder.
#[derive(Debug, Serialize, Deserialize)]
struct Target {
    path: String,
    existed: bool,
    /// The hash of each file the swap puts there; `None` when the swap removes the folder.
    #[serde(default)]
    new: Option<BTreeMap<String, String>>,
}

fn hashes(tree: &Tree) -> BTreeMap<String, String> {
    tree.iter()
        .map(|(path, contents)| (path.clone(), hash_bytes(&contents.bytes)))
        .collect()
}

/// The journal holds the SD card folder, so it must name the same folder from anywhere.
fn absolute(sdmc: &Path) -> Result<()> {
    if sdmc.is_absolute() {
        return Ok(());
    }
    Err(refused(format!(
        "the SD card folder {} is not an absolute path",
        sdmc.display()
    )))
}

fn load(journal: &Path) -> Result<Option<Journal>> {
    match fs::read(journal) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| refused(format!("{}: {error}", journal.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(journal)(error)),
    }
}

fn save(journal: &Path, data: &Journal) -> Result<()> {
    if let Some(parent) = journal.parent() {
        fs::create_dir_all(parent).map_err(io(parent))?;
    }
    let temporary = journal.with_extension("tmp");
    let bytes = serde_json::to_vec(data).map_err(refused)?;
    let mut file = fs::File::create(&temporary).map_err(io(&temporary))?;
    file.write_all(&bytes).map_err(io(&temporary))?;
    file.sync_all().map_err(io(&temporary))?;
    drop(file);
    fs::rename(&temporary, journal).map_err(io(journal))
}

/// Ends the journal: what it describes is complete, or nothing was changed.
pub fn finish(journal: &Path) -> Result<()> {
    match fs::remove_file(journal) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(io(journal)(error)),
        _ => Ok(()),
    }
}

/// Before a pull: notes the game's last-synced record, so a pull whose save never reaches the
/// card is forgotten by [`recover`]. [`finish`] or [`apply`] ends it.
pub fn begin_pull(journal: &Path, sdmc: &Path, store: &LocalStore, game: &str) -> Result<()> {
    absolute(sdmc)?;
    save(
        journal,
        &Journal {
            sdmc: sdmc.to_path_buf(),
            record: Some(Record {
                game: game.to_string(),
                before: store.load_last(game)?,
            }),
            targets: Vec::new(),
        },
    )
}

/// For `forget`: drops the last-synced record a journal holds, so [`recover`] does not bring a
/// forgotten record back. A cut-short swap in the journal stays, to be undone. True when the
/// journal held a record.
pub fn forget_pull(journal: &Path) -> Result<bool> {
    let Some(mut data) = load(journal)? else {
        return Ok(false);
    };
    if data.record.take().is_none() {
        return Ok(false);
    }
    if data.targets.is_empty() {
        finish(journal)?;
    } else {
        save(journal, &data)?;
    }
    Ok(true)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove(path: &Path) -> Result<()> {
    if entry_at(path)?.is_some() {
        fs::remove_dir_all(path).map_err(io(path))?;
    }
    Ok(())
}

/// What [`recover`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// There was a journal, and it is dealt with.
    pub journal: bool,
    /// The folders set aside ([`KEPT`]) because the card was played on after the cut.
    pub kept: Vec<PathBuf>,
}

/// A free name beside `path` for the folder set aside.
fn kept_name(path: &Path) -> Result<PathBuf> {
    let mut name = suffixed(path, KEPT);
    let mut count = 1;
    while entry_at(&name)?.is_some() {
        count += 1;
        name = suffixed(path, &format!("{KEPT}-{count}"));
    }
    Ok(name)
}

/// Deals with what a cut-short run left, and restores the last-synced record from before its
/// pull. Refused while Azahar runs, unless nothing was renamed yet.
///
/// When every swapped-in folder still holds exactly what the swap wrote, the apply is undone:
/// the old folders go back and the new ones go. A new folder is first moved back to the name
/// it had before the swap and deleted there, never where it stands, so an undo that is itself
/// cut short leaves whole folders for the next run to finish with. When one does not, someone played on the card
/// since: nothing of theirs is deleted. The card stays as it is, a folder the swap had not yet
/// put back gets its old one, and the other old folders are set aside under [`KEPT`] names,
/// returned in [`Recovery::kept`]. With the record restored, the next sync settles that card against the
/// service by the route's rule, which keeps the losing copy.
///
/// An error, with the journal kept, when the journal's SD card folder is not there, or a folder
/// that existed is gone together with its old copy: nothing can be put back yet.
pub fn recover(journal: &Path, store: &LocalStore, processes: &Processes) -> Result<Recovery> {
    undo(journal, store, processes, &|_| Ok(()))
}

/// [`recover`], cut short where `step` fails: it is called after each rename and each delete,
/// counted from 1.
fn undo(
    journal: &Path,
    store: &LocalStore,
    processes: &Processes,
    step: &dyn Fn(usize) -> Result<()>,
) -> Result<Recovery> {
    let Some(data) = load(journal)? else {
        return Ok(Recovery::default());
    };
    let mut kept = Vec::new();
    if !data.targets.is_empty() {
        absolute(&data.sdmc)?;
        if !data.sdmc.is_dir() {
            return Err(refused(format!(
                "an apply to the SD card folder {} was cut short and that folder is not there; \
                 bring it back, then run the command again",
                data.sdmc.display()
            )));
        }
        // Read everything before anything is moved.
        let mut found = Vec::new();
        let mut renamed = false;
        let mut played = false;
        for target in &data.targets {
            let path = inside(&data.sdmc, &target.path)?;
            let old = entry_at(&suffixed(&path, OLD))?.is_some();
            let live = entry_at(&path)?.is_some();
            if target.existed && !old && !live {
                return Err(refused(format!(
                    "{} is gone, and so is its copy from before a cut-short apply; put the \
                     folder back, or remove {} to go on without it",
                    path.display(),
                    journal.display()
                )));
            }
            if old || (!target.existed && live) {
                renamed = true;
                let written = match &target.new {
                    Some(new) if live => hashes(&read_tree(&path)?) == *new,
                    _ => !live,
                };
                played |= !written;
            }
            found.push((path, old, live));
        }
        // Nothing renamed yet means only new folders to remove: safe while Azahar runs.
        if renamed {
            refuse_running(processes)?;
        }
        let steps = std::cell::Cell::new(0);
        let done = || {
            steps.set(steps.get() + 1);
            step(steps.get())
        };
        for ((path, old, live), target) in found.iter().zip(&data.targets).rev() {
            let before = suffixed(path, OLD);
            let discard = suffixed(path, NEW);
            if played {
                if *old && (*live || target.new.is_none()) {
                    let aside = kept_name(path)?;
                    fs::rename(&before, &aside).map_err(io(&before))?;
                    kept.push(aside);
                } else if *old {
                    fs::rename(&before, path).map_err(io(path))?;
                }
            } else if *old || !target.existed {
                // The folder the swap put there is never deleted where it stands: a delete
                // that stops halfway would leave part of a save as the live one. It goes back
                // to its name from before the swap, and is deleted there.
                if *live {
                    remove(&discard)?;
                    done()?;
                    fs::rename(path, &discard).map_err(io(path))?;
                    done()?;
                }
                if *old {
                    fs::rename(&before, path).map_err(io(path))?;
                    done()?;
                }
            }
            remove(&discard)?;
            done()?;
        }
    }
    if let Some(record) = &data.record {
        match &record.before {
            Some(last) => store.save_last(last)?,
            None => store.clear_last(&record.game)?,
        }
    }
    finish(journal)?;
    Ok(Recovery {
        journal: true,
        kept,
    })
}

/// Swaps each target for its new contents (`None`: the folder goes), under the journal.
fn swap(
    journal: &Path,
    sdmc: &Path,
    changes: Changes,
    processes: &Processes,
    step: &dyn Fn(usize) -> Result<()>,
) -> Result<()> {
    let mut data = load(journal)?.unwrap_or_default();
    if !data.targets.is_empty() {
        return Err(refused(
            "an earlier apply was cut short; run the command again",
        ));
    }
    absolute(sdmc)?;
    data.sdmc = sdmc.to_path_buf();
    refuse_running(processes)?;
    let mut prepared = Vec::new();
    for (relative, tree) in &changes {
        let path = inside(sdmc, relative)?;
        remove(&suffixed(&path, NEW))?;
        remove(&suffixed(&path, OLD))?;
        data.targets.push(Target {
            path: relative.clone(),
            existed: entry_at(&path)?.is_some(),
            new: tree.as_ref().map(hashes),
        });
        prepared.push((path, tree.is_some()));
    }
    save(journal, &data)?;
    for ((path, _), (_, tree)) in prepared.iter().zip(&changes) {
        if let Some(tree) = tree {
            write_tree(&suffixed(path, NEW), tree)?;
        }
    }
    step(0)?;
    refuse_running(processes)?;
    let mut steps = 0;
    for (path, has_new) in &prepared {
        if entry_at(path)?.is_some() {
            fs::rename(path, suffixed(path, OLD)).map_err(io(path))?;
        }
        steps += 1;
        step(steps)?;
        if *has_new {
            fs::rename(suffixed(path, NEW), path).map_err(io(path))?;
        }
        steps += 1;
        step(steps)?;
    }
    finish(journal)?;
    for (path, _) in &prepared {
        // Committed: a folder that cannot be removed now is removed before the next swap.
        let _ = remove(&suffixed(path, OLD));
    }
    Ok(())
}

/// [`swap`], undone at once when it fails.
fn swap_or_undo(
    journal: &Path,
    sdmc: &Path,
    changes: Result<Changes>,
    store: &LocalStore,
    processes: &Processes,
) -> Result<()> {
    let done = changes.and_then(|changes| swap(journal, sdmc, changes, processes, &|_| Ok(())));
    if done.is_err() {
        // What cannot be undone now stays in the journal for the next run.
        let _ = recover(journal, store, processes);
    }
    done
}

/// Plans an apply of the staged set: everything is checked before a byte is written.
fn plan(
    staging: &Path,
    sdmc: &Path,
    title: TitleId,
    expected: &[ExtdataId],
) -> Result<(Changes, Vec<ExtdataId>)> {
    let mut save_data = Tree::new();
    let mut ext: BTreeMap<ExtdataId, Tree> = BTreeMap::new();
    for (path, contents) in read_tree(staging)? {
        let file = from_set_path(&path).map_err(refused)?;
        match file.archive {
            Archive::SaveData => save_data.insert(file.path, contents),
            Archive::ExtData(id) => ext.entry(id).or_default().insert(file.path, contents),
        };
    }
    if save_data.is_empty() {
        return Err(refused(if ext.is_empty() {
            "the staged 3DS save set is empty"
        } else {
            "a 3DS save set with extdata has no savedata/ file"
        }));
    }
    if let Some(id) = ext.keys().find(|id| !expected.contains(id)) {
        let wanted: Vec<String> = expected.iter().map(ToString::to_string).collect();
        return Err(refused(format!(
            "the save set's extdata {id} is not this device's ({})",
            wanted.join(", ")
        )));
    }
    check_ready(sdmc, title, expected)?;
    let mut changes = vec![(
        format!("{}/{SAVE_ARCHIVE}", data_dir(title)),
        Some(save_data),
    )];
    let mut pending = Vec::new();
    for (id, tree) in ext {
        let waiting = format!("{}/{id}", pending_dir(title));
        match extdata_folder(sdmc, id)? {
            Some(folder) => {
                changes.push((format!("{folder}/{EXTDATA_USER}"), Some(tree)));
                // The folder is there now: an older waiting copy must not land later.
                if entry_at(&inside(sdmc, &waiting)?)?.is_some() {
                    changes.push((waiting, None));
                }
            }
            None => {
                changes.push((waiting, Some(tree)));
                pending.push(id);
            }
        }
    }
    Ok((changes, pending))
}

/// Applies the staged (pulled) set: `data/00000001/` and each extdata folder's `user/` are
/// replaced whole, the metadata stays, and extdata whose folder is missing waits in
/// [`PENDING_EXTDATA`]. Returns the ids left waiting. Refused, with nothing written: a path
/// outside the contract, extdata without a save, an extdata id not in `expected`, no
/// `00000001.metadata`, an extdata folder without its `metadata`, and a running Azahar. A pull
/// noted by [`begin_pull`] is kept when this succeeds and forgotten when it fails.
pub fn apply(
    staging: &Path,
    sdmc: &Path,
    title: TitleId,
    expected: &[ExtdataId],
    journal: &Path,
    store: &LocalStore,
    processes: &Processes,
) -> Result<Vec<ExtdataId>> {
    let mut pending = Vec::new();
    let changes = plan(staging, sdmc, title, expected).map(|(changes, waiting)| {
        pending = waiting;
        changes
    });
    swap_or_undo(journal, sdmc, changes, store, processes)?;
    drop_empty_pending(sdmc, title);
    Ok(pending)
}

/// [`apply`] without its undo, cut short where `step` fails (0 before the first rename, then one
/// after each rename): the card and the journal are left as a run that ended there leaves them.
/// For tests of what the next run does.
#[doc(hidden)]
pub fn apply_cut_short(
    staging: &Path,
    sdmc: &Path,
    title: TitleId,
    expected: &[ExtdataId],
    journal: &Path,
    processes: &Processes,
    step: &dyn Fn(usize) -> Result<()>,
) -> Result<()> {
    let (changes, _) = plan(staging, sdmc, title, expected)?;
    swap(journal, sdmc, changes, processes, step)
}

fn drop_empty_pending(sdmc: &Path, title: TitleId) {
    if let Ok(dir) = inside(sdmc, &pending_dir(title)) {
        // Fails harmlessly while something still waits.
        let _ = fs::remove_dir(dir);
    }
}

/// Moves each waiting extdata copy into its folder once the game has made it with its
/// `metadata`. Returns the ids still waiting.
pub fn retry_pending(
    sdmc: &Path,
    title: TitleId,
    journal: &Path,
    store: &LocalStore,
    processes: &Processes,
) -> Result<Vec<ExtdataId>> {
    let root = inside(sdmc, &pending_dir(title))?;
    let mut waiting = Vec::new();
    if entry_at(&root)?.is_none() {
        return Ok(waiting);
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(&root).map_err(io(&root))? {
        let name = entry.map_err(io(&root))?.file_name();
        // A folder a cut-short run left beside a waiting copy is not an id.
        if let Some(id) = name.to_str().and_then(|n| ExtdataId::parse_key(n).ok()) {
            ids.push(id);
        }
    }
    ids.sort();
    for id in ids {
        let copy = format!("{}/{id}", pending_dir(title));
        match extdata_folder(sdmc, id)? {
            Some(folder) if has_metadata(sdmc, &folder)? => {
                let changes = read_tree(&inside(sdmc, &copy)?).map(|tree| {
                    vec![
                        (format!("{folder}/{EXTDATA_USER}"), Some(tree)),
                        (copy, None),
                    ]
                });
                swap_or_undo(journal, sdmc, changes, store, processes)?;
            }
            _ => waiting.push(id),
        }
    }
    drop_empty_pending(sdmc, title);
    Ok(waiting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::AppDirs;
    use crate::state::FORMAT;

    /// A fresh folder under the temporary folder, removed when it goes out of scope.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(test: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("save-relay-3ds-swap-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        read_tree(dir)
            .unwrap()
            .into_iter()
            .map(|(path, contents)| (path, contents.bytes))
            .collect()
    }

    fn record(revision: u64) -> LastSynced {
        LastSynced {
            format: FORMAT,
            game: "3ds-00040000e0000000".into(),
            revision,
            time: "2026-10-31T19:51:00Z".into(),
            saves_folder: None,
            entry: None,
            files: Vec::new(),
        }
    }

    fn tree(path: &str, bytes: &[u8]) -> Tree {
        Tree::from([(
            path.to_string(),
            Contents {
                bytes: bytes.to_vec(),
                modified: SystemTime::UNIX_EPOCH,
            },
        )])
    }

    /// A replaced folder, a new one and a removed one.
    fn changes() -> Changes {
        vec![
            ("a/save".into(), Some(tree("main", b"new"))),
            ("a/waiting/id".into(), Some(tree("x", b"new waiting"))),
            ("a/gone".into(), None),
        ]
    }

    /// Cut short after every step of the swap, `recover` gives back the old folders and the
    /// old record; run to the end, the new folders and the new record stay.
    #[test]
    fn a_swap_cut_short_at_any_step_is_undone_and_a_finished_one_stays() {
        let none = || Ok(vec!["init".to_string()]);
        for cut in 0..=7 {
            let scratch = scratch(&format!("cut-{cut}"));
            let dir = &scratch.0;
            let card = dir.join("card");
            let journal = dir.join("state/journal.json");
            let store = LocalStore::new(AppDirs {
                config: dir.join("config"),
                data: dir.join("data"),
            });
            put(&card.join("a/save/main"), b"old");
            put(&card.join("a/save/extra"), b"old extra");
            put(&card.join("a/gone/y"), b"old y");
            let before = snapshot(&card);
            store.save_last(&record(1)).unwrap();
            begin_pull(&journal, &card, &store, &record(1).game).unwrap();
            store.save_last(&record(2)).unwrap();

            let done = swap(&journal, &card, changes(), &none, &|step| {
                if step == cut {
                    Err(Error::Io("cut".into()))
                } else {
                    Ok(())
                }
            });
            // Steps 0 to 6 exist: three folders, two renames each.
            assert_eq!(done.is_err(), cut <= 6, "cut {cut}: {done:?}");
            let recovered = recover(&journal, &store, &none).unwrap();
            assert_eq!(recovered.journal, cut <= 6);
            assert!(recovered.kept.is_empty());
            let revision = store.load_last(&record(1).game).unwrap().unwrap().revision;
            if cut <= 6 {
                assert_eq!(snapshot(&card), before, "cut {cut}");
                assert_eq!(revision, 1);
            } else {
                assert_eq!(
                    snapshot(&card),
                    [
                        ("a/save/main".to_string(), b"new".to_vec()),
                        ("a/waiting/id/x".to_string(), b"new waiting".to_vec()),
                    ]
                );
                assert_eq!(revision, 2);
            }
            assert!(!journal.exists());
        }
    }

    /// Every folder a run made for itself below `dir`, by its path.
    fn leftovers(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if name.contains(".save-relay-") {
                    found.push(path.clone());
                }
                found.extend(leftovers(&path));
            }
        }
        found
    }

    /// The undo itself cut short after any of its steps: the folder from before is back before
    /// anything of the new one is deleted, so the next run never finds part of a save in the
    /// live folder, and it finishes the undo even when a delete had stopped halfway.
    #[test]
    fn an_undo_cut_short_at_any_step_is_finished_by_the_next_run() {
        let none = || Ok(vec!["init".to_string()]);
        let old = [
            ("extra".to_string(), b"old extra".to_vec()),
            ("main".to_string(), b"old".to_vec()),
        ];
        let new = [("main".to_string(), b"new".to_vec())];
        let mut cuts = 0;
        for cut in 0..=6 {
            for undo_cut in 1.. {
                let scratch = scratch(&format!("undo-{cut}-{undo_cut}"));
                let dir = &scratch.0;
                let card = dir.join("card");
                let journal = dir.join("journal.json");
                let store = LocalStore::new(AppDirs {
                    config: dir.join("config"),
                    data: dir.join("data"),
                });
                put(&card.join("a/save/main"), b"old");
                put(&card.join("a/save/extra"), b"old extra");
                put(&card.join("a/gone/y"), b"old y");
                let before = snapshot(&card);
                store.save_last(&record(1)).unwrap();
                begin_pull(&journal, &card, &store, &record(1).game).unwrap();
                store.save_last(&record(2)).unwrap();
                swap(&journal, &card, changes(), &none, &cut_at(cut)).unwrap_err();

                if undo(&journal, &store, &none, &cut_at(undo_cut)).is_ok() {
                    // Past the last step of this undo.
                    assert_eq!(snapshot(&card), before, "cut {cut}");
                    break;
                }
                cuts += 1;
                let at = format!("cut {cut}, undo cut {undo_cut}");
                assert!(journal.exists(), "{at}");
                let live = card.join("a/save");
                let aside = suffixed(&live, NEW);
                let live = live.is_dir().then(|| snapshot(&live));
                let aside = aside.is_dir().then(|| snapshot(&aside));
                assert!(
                    live.as_deref() == Some(&old[..])
                        || live.as_deref() == Some(&new[..])
                        || (live.is_none() && aside.as_deref() == Some(&new[..])),
                    "{at}: the new save went before the old one was back"
                );
                // A delete that stopped halfway: the folders to discard lost their files.
                for folder in leftovers(&card) {
                    if folder.to_string_lossy().ends_with(NEW) {
                        for (file, _) in snapshot(&folder) {
                            fs::remove_file(folder.join(file)).unwrap();
                        }
                    }
                }

                let recovered = recover(&journal, &store, &none).unwrap();
                assert!(recovered.journal, "{at}");
                assert!(recovered.kept.is_empty(), "{at}: {:?}", recovered.kept);
                assert_eq!(snapshot(&card), before, "{at}");
                assert_eq!(leftovers(&card), Vec::<PathBuf>::new(), "{at}");
                let revision = store.load_last(&record(1).game).unwrap().unwrap().revision;
                assert_eq!(revision, 1, "{at}");
                assert!(!journal.exists(), "{at}");
            }
        }
        assert!(cuts > 20, "only {cuts} cuts were tried");
    }

    #[test]
    fn a_first_pull_that_is_forgotten_leaves_no_record_and_recovery_waits_for_azahar() {
        let scratch = scratch("first");
        let dir = &scratch.0;
        let card = dir.join("card");
        let journal = dir.join("journal.json");
        let store = LocalStore::new(AppDirs {
            config: dir.join("config"),
            data: dir.join("data"),
        });
        let game = record(1).game;
        let none = || Ok(vec!["init".to_string()]);
        let running = || Ok(vec!["azahar".to_string()]);
        put(&card.join("a/save/main"), b"old");

        begin_pull(&journal, &card, &store, &game).unwrap();
        store.save_last(&record(1)).unwrap();
        assert!(
            recover(&journal, &store, &running).unwrap().journal,
            "nothing was swapped"
        );
        assert!(store.load_last(&game).unwrap().is_none());

        // Cut short mid swap, then found with Azahar running: nothing is moved yet.
        swap(&journal, &card, changes(), &none, &|step| {
            if step == 2 {
                Err(Error::Io("cut".into()))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        let cut = snapshot(&card);
        assert!(matches!(
            recover(&journal, &store, &running),
            Err(Error::Busy(_))
        ));
        assert_eq!(snapshot(&card), cut);
        assert!(recover(&journal, &store, &none).unwrap().journal);
        assert_eq!(
            snapshot(&card),
            [("a/save/main".to_string(), b"old".to_vec())]
        );
    }

    /// After `forget`, neither a pull that was only noted nor one cut short mid swap brings
    /// the record back, and the cut-short swap is still undone.
    #[test]
    fn a_forgotten_pull_is_not_restored_and_its_swap_is_still_undone() {
        let none = || Ok(vec!["init".to_string()]);
        for swapped in [false, true] {
            let scratch = scratch(&format!("forget-{swapped}"));
            let dir = &scratch.0;
            let card = dir.join("card");
            let journal = dir.join("journal.json");
            let store = LocalStore::new(AppDirs {
                config: dir.join("config"),
                data: dir.join("data"),
            });
            let game = record(1).game;
            put(&card.join("a/save/main"), b"old");
            put(&card.join("a/gone/y"), b"old y");
            let before = snapshot(&card);
            assert!(!forget_pull(&journal).unwrap(), "no journal");
            store.save_last(&record(1)).unwrap();
            begin_pull(&journal, &card, &store, &game).unwrap();
            store.save_last(&record(2)).unwrap();
            if swapped {
                swap(&journal, &card, changes(), &none, &cut_at(2)).unwrap_err();
            }

            store.clear_last(&game).unwrap();
            assert!(forget_pull(&journal).unwrap());
            assert_eq!(journal.exists(), swapped);
            assert!(!forget_pull(&journal).unwrap(), "nothing left to forget");
            assert_eq!(recover(&journal, &store, &none).unwrap().journal, swapped);
            assert_eq!(snapshot(&card), before);
            assert!(store.load_last(&game).unwrap().is_none());
            assert!(!journal.exists());
        }
    }

    fn cut_at(cut: usize) -> impl Fn(usize) -> Result<()> {
        move |step| {
            if step == cut {
                Err(Error::Io("cut".into()))
            } else {
                Ok(())
            }
        }
    }

    /// Played on between the cut and the recovery, the card keeps what was played: nothing of it
    /// is deleted, the folders from before are set aside, and the pull is still forgotten.
    #[test]
    fn a_card_played_on_after_the_cut_is_kept_and_the_old_folders_are_set_aside() {
        let none = || Ok(vec!["init".to_string()]);
        // After the old save folder was moved away, after the new one came in, and at the end.
        for cut in [1, 2, 6] {
            let scratch = scratch(&format!("played-{cut}"));
            let dir = &scratch.0;
            let card = dir.join("card");
            let journal = dir.join("journal.json");
            let store = LocalStore::new(AppDirs {
                config: dir.join("config"),
                data: dir.join("data"),
            });
            put(&card.join("a/save/main"), b"old");
            put(&card.join("a/gone/y"), b"old y");
            store.save_last(&record(1)).unwrap();
            begin_pull(&journal, &card, &store, &record(1).game).unwrap();
            store.save_last(&record(2)).unwrap();
            swap(&journal, &card, changes(), &none, &cut_at(cut)).unwrap_err();
            put(&card.join("a/save/main"), b"PLAYED FOR HOURS");

            let recovered = recover(&journal, &store, &none).unwrap();
            assert!(recovered.journal);
            let all = snapshot(&card);
            let held = |path: &str| {
                all.iter()
                    .find(|(found, _)| found == path)
                    .map(|(_, bytes)| bytes.as_slice())
            };
            assert_eq!(held("a/save/main"), Some(&b"PLAYED FOR HOURS"[..]), "{cut}");
            assert_eq!(
                held("a/save.save-relay-kept/main"),
                Some(&b"old"[..]),
                "{cut}"
            );
            let mut kept = vec![card.join("a/save.save-relay-kept")];
            if cut == 6 {
                // The folder the swap removed is not put back among what was played.
                assert_eq!(held("a/gone.save-relay-kept/y"), Some(&b"old y"[..]));
                assert_eq!(held("a/gone/y"), None);
                assert_eq!(held("a/waiting/id/x"), Some(&b"new waiting"[..]));
                kept.insert(0, card.join("a/gone.save-relay-kept"));
            } else {
                assert_eq!(held("a/gone/y"), Some(&b"old y"[..]));
                assert_eq!(held("a/waiting/id/x"), None);
            }
            assert_eq!(recovered.kept, kept, "{cut}");
            assert!(
                all.iter()
                    .all(|(path, _)| !path.contains(NEW) && !path.contains(OLD)),
                "{cut}: {all:?}"
            );
            let revision = store.load_last(&record(1).game).unwrap().unwrap().revision;
            assert_eq!(revision, 1, "the pull is forgotten");
            assert!(!journal.exists());

            // A second cut-short apply that is played on keeps its old folder beside the first.
            swap(&journal, &card, changes(), &none, &cut_at(2)).unwrap_err();
            put(&card.join("a/save/main"), b"PLAYED AGAIN");
            let again = recover(&journal, &store, &none).unwrap();
            assert_eq!(again.kept, [card.join("a/save.save-relay-kept-2")]);
            assert_eq!(
                fs::read(card.join("a/save.save-relay-kept-2/main")).unwrap(),
                b"PLAYED FOR HOURS"
            );
            assert_eq!(fs::read(card.join("a/save/main")).unwrap(), b"PLAYED AGAIN");
        }
    }

    /// The SD card of a cut-short apply is away, or a folder is gone with its old copy: nothing
    /// can be put back, so the journal stays until it can.
    #[test]
    fn recovery_waits_for_the_card_and_keeps_the_journal_when_a_folder_is_lost() {
        let scratch = scratch("away");
        let dir = &scratch.0;
        let card = dir.join("card");
        let journal = dir.join("journal.json");
        let store = LocalStore::new(AppDirs {
            config: dir.join("config"),
            data: dir.join("data"),
        });
        let none = || Ok(vec!["init".to_string()]);
        put(&card.join("a/save/main"), b"old");
        swap(&journal, &card, changes(), &none, &cut_at(1)).unwrap_err();

        let away = dir.join("card away");
        fs::rename(&card, &away).unwrap();
        for _ in 0..2 {
            match recover(&journal, &store, &none) {
                Err(Error::StateInvalid(message)) => {
                    assert!(message.contains("is not there"), "{message}")
                }
                other => panic!("{other:?}"),
            }
            assert!(journal.exists());
        }
        // Another card in its place, without the folders: still nothing to put back.
        fs::create_dir_all(card.join("a")).unwrap();
        match recover(&journal, &store, &none) {
            Err(Error::StateInvalid(message)) => assert!(message.contains("is gone"), "{message}"),
            other => panic!("{other:?}"),
        }
        assert!(journal.exists());
        fs::remove_dir_all(&card).unwrap();

        fs::rename(&away, &card).unwrap();
        assert!(recover(&journal, &store, &none).unwrap().journal);
        assert_eq!(
            snapshot(&card),
            [("a/save/main".to_string(), b"old".to_vec())]
        );
    }

    /// The journal names the SD card folder, so a path that depends on the current folder is
    /// refused before anything is written.
    #[test]
    fn a_relative_sd_card_folder_is_refused() {
        let scratch = scratch("relative");
        let dir = &scratch.0;
        let journal = dir.join("journal.json");
        let store = LocalStore::new(AppDirs {
            config: dir.join("config"),
            data: dir.join("data"),
        });
        let none = || Ok(vec!["init".to_string()]);
        let card = Path::new("save-relay-no-such-card");
        assert!(begin_pull(&journal, card, &store, "3ds-00040000e0000000").is_err());
        assert!(swap(&journal, card, changes(), &none, &|_| Ok(())).is_err());
        assert!(!journal.exists());
        assert!(!card.exists());
    }

    /// Azahar started between the first check and the swap: the new folders are taken away again
    /// and nothing on the card is replaced.
    #[test]
    fn azahar_started_before_the_swap_is_refused_with_nothing_replaced() {
        let scratch = scratch("second-check");
        let dir = &scratch.0;
        let card = dir.join("card");
        let journal = dir.join("journal.json");
        let store = LocalStore::new(AppDirs {
            config: dir.join("config"),
            data: dir.join("data"),
        });
        put(&card.join("a/save/main"), b"old");
        put(&card.join("a/gone/y"), b"old y");
        let before = snapshot(&card);
        let calls = std::cell::Cell::new(0);
        let started_later = || {
            calls.set(calls.get() + 1);
            Ok(vec![
                if calls.get() == 1 { "init" } else { "azahar" }.to_string()
            ])
        };
        let done = swap_or_undo(&journal, &card, Ok(changes()), &store, &started_later);
        assert!(matches!(done, Err(Error::Busy(_))), "{done:?}");
        assert_eq!(calls.get(), 2);
        assert_eq!(snapshot(&card), before);
        assert!(!journal.exists());
    }
}
