//! The console app's sync core (#677, #671, roadmap T12): the [`SaveArchive`] trait and the
//! [`Console`] that opens a title's archives, [`MemConsole`], an in-memory console for host
//! tests, [`collect_title_set`], which turns one title's save data and extdata into the shared
//! 3DS save set [`threeds::layout`](save_relay::threeds::layout) defines, and [`TitleArchives`],
//! [`pull_title`] and [`push_title`], which drive one title through [`save_relay::sync`] with the
//! newest-wins conflict rule ([`save_relay::threeds::tie::resolve_conflict`]) and write a pulled
//! set back into the open archives.

use save_relay::api::{Action, SyncReport};
use save_relay::card;
use save_relay::error::Error;
use save_relay::local::LocalStore;
use save_relay::sync::{pull, push, Game, Session};
use save_relay::threeds::{layout, tie};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use crate::skip;

/// Which of a title's archives to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    /// An SD-installed title's save data.
    SaveData { title_id: u64 },
    /// An extdata archive on the SD card (never shared extdata).
    ExtData { extdata_id: u64 },
}

/// One file in an archive: its relative path (`a/b.bin`) and size in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
}

/// One open archive. Same methods as today's console struct; writes reach the card at commit.
pub trait SaveArchive {
    /// Every file in the archive, sorted by path.
    fn list_files(&self) -> io::Result<Vec<FileInfo>>;
    /// The whole file at `rel`.
    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>>;
    /// Writes `data` as the whole file at `rel`, creating it and its folders when missing.
    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()>;
    /// Removes the file at `rel`.
    fn delete_file(&self, rel: &str) -> io::Result<()>;
    /// Commits the archive, so its writes reach the card.
    fn commit(&self) -> io::Result<()>;
}

/// Opens a title's archives. The console implements it over FS; tests use [`MemConsole`].
pub trait Console {
    fn open(&self, kind: ArchiveKind) -> io::Result<Box<dyn SaveArchive>>;
}

/// One title's open archives for [`pull_title`] and [`push_title`].
pub struct TitleArchives<'a> {
    pub title: layout::TitleId,
    pub name: String,
    pub save: &'a dyn SaveArchive,
    pub extdata: Vec<(layout::ExtdataId, &'a dyn SaveArchive)>,
}

/// One file of the shared save set: its save-set path (`savedata/...` or `extdata/<8 hex>/...`)
/// and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetFile {
    pub path: String,
    pub data: Vec<u8>,
}

/// Why collecting a title's save set failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// The title is on the skip list ([`skip::skipped`]); `reason` is its
    /// [`skip::Skipped::reason`].
    Skipped { title_id: u64, reason: String },
    /// A [`layout::Refused`]: the title id, an extdata id or a path is outside the 3DS contract.
    Refused(String),
    /// An archive could not be opened, listed or read.
    Io(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Skipped { title_id, reason } => {
                write!(f, "{title_id:016x} is never synced: {reason}")
            }
            SyncError::Refused(message) => f.write_str(message),
            SyncError::Io(message) => write!(f, "the console's FS service failed: {message}"),
        }
    }
}

impl std::error::Error for SyncError {}

/// The files of one in-memory archive: relative path (`a/b.bin`) to bytes.
type MemFiles = BTreeMap<String, Vec<u8>>;

/// In-memory console for host tests. `put` adds a file to an archive (an empty `data` is an
/// empty file); `opened` lists every archive opened so far, in order.
#[derive(Default)]
pub struct MemConsole {
    archives: RefCell<Vec<(ArchiveKind, MemFiles)>>,
    opened: RefCell<Vec<ArchiveKind>>,
}

impl MemConsole {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `data` as the file at `rel` in `kind`'s archive, replacing any file already there.
    pub fn put(&self, kind: ArchiveKind, rel: &str, data: &[u8]) {
        let mut archives = self.archives.borrow_mut();
        let position = match archives.iter().position(|(k, _)| *k == kind) {
            Some(position) => position,
            None => {
                archives.push((kind, MemFiles::new()));
                archives.len() - 1
            }
        };
        archives[position].1.insert(rel.to_string(), data.to_vec());
    }

    /// Every archive opened so far, in order.
    pub fn opened(&self) -> Vec<ArchiveKind> {
        self.opened.borrow().clone()
    }
}

impl Console for MemConsole {
    fn open(&self, kind: ArchiveKind) -> io::Result<Box<dyn SaveArchive>> {
        self.opened.borrow_mut().push(kind);
        let files = self
            .archives
            .borrow()
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        Ok(Box::new(MemArchive { files }))
    }
}

/// One in-memory archive: a copy of the console's files for its kind, taken when it was opened.
struct MemArchive {
    files: MemFiles,
}

impl SaveArchive for MemArchive {
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        Ok(self
            .files
            .iter()
            .map(|(path, data)| FileInfo {
                path: path.clone(),
                size: data.len() as u64,
            })
            .collect())
    }

    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        self.files.get(rel).cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{rel:?} is not in the archive"),
            )
        })
    }

    fn write_file(&self, _rel: &str, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "MemConsole does not write",
        ))
    }

    fn delete_file(&self, _rel: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "MemConsole does not delete",
        ))
    }

    fn commit(&self) -> io::Result<()> {
        Ok(())
    }
}

/// The title's save set: the SaveData archive plus each listed extdata archive, sorted by set
/// path. A title on the skip list and any title or extdata id outside the 3DS contract are
/// refused before anything is opened or read; a path outside the contract is refused as it is
/// listed, and a set with files but none under `savedata/` is refused at the end, by the same
/// rule as [`layout::check_set`].
pub fn collect_title_set(
    console: &dyn Console,
    title_id: u64,
    extdata_ids: &[u64],
) -> Result<Vec<SetFile>, SyncError> {
    if let Some(skipped) = skip::skipped(title_id) {
        return Err(SyncError::Skipped {
            title_id,
            reason: skipped.reason.to_string(),
        });
    }
    layout::TitleId::new(title_id).map_err(|r| SyncError::Refused(r.to_string()))?;
    let mut extdata = Vec::with_capacity(extdata_ids.len());
    for &id in extdata_ids {
        extdata.push(layout::ExtdataId::new(id).map_err(|r| SyncError::Refused(r.to_string()))?);
    }

    let mut set = Vec::new();
    add_archive(
        console,
        layout::Archive::SaveData,
        ArchiveKind::SaveData { title_id },
        &mut set,
    )?;
    for &id in &extdata {
        add_archive(
            console,
            layout::Archive::ExtData(id),
            ArchiveKind::ExtData {
                extdata_id: u64::from(id.value()),
            },
            &mut set,
        )?;
    }

    if !set.is_empty()
        && !set
            .iter()
            .any(|file| file.path.starts_with(layout::SAVEDATA_PREFIX))
    {
        return Err(SyncError::Refused(
            "a 3DS save set with extdata has no savedata/ file".to_string(),
        ));
    }
    set.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(set)
}

/// Opens one of a title's archives and adds every file it lists to `set` under its save-set path.
fn add_archive(
    console: &dyn Console,
    archive: layout::Archive,
    kind: ArchiveKind,
    set: &mut Vec<SetFile>,
) -> Result<(), SyncError> {
    let open = console
        .open(kind)
        .map_err(|e| SyncError::Io(e.to_string()))?;
    for file in open
        .list_files()
        .map_err(|e| SyncError::Io(e.to_string()))?
    {
        let mapped = layout::ArchiveFile::new(archive, &file.path)
            .map_err(|r| SyncError::Refused(r.to_string()))?;
        let data = open
            .read_file(&file.path)
            .map_err(|e| SyncError::Io(e.to_string()))?;
        set.push(SetFile {
            path: mapped.set_path(),
            data,
        });
    }
    Ok(())
}

/// Pull one title before play. A skip-listed title is `Error::Usage(<its reason>)` before any
/// archive is read, any staging folder is created or any remote request is sent. Otherwise the
/// staging folder starts empty and `save_relay::sync::pull` runs; when the report's action is
/// `Pulled`, the staged files are written into `title`'s archives (adding or replacing each file,
/// deleting archive files absent from a pulled archive, leaving open extdata archives untouched
/// when the pulled set carries no files for them, and committing each modified archive once). Any
/// other action touches no archive. The staging folder is removed before returning.
pub fn pull_title(
    s: &Session,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    anyway: bool,
) -> save_relay::Result<SyncReport> {
    check_not_skipped(title.title)?;
    let _guard = fresh_staging(staging)?;
    let game = title_game(title, staging);
    let report = pull(s, &game, store, None, anyway)?;
    if report.sync.action == Action::Pulled {
        write_staged_to_archives(staging, title)?;
    }
    Ok(report)
}

/// Push one title. `saved_at` is when the player last played it on this console (seconds since the
/// Unix epoch); every staged file gets that modified time, so the engine's local side time is it.
/// A skip-listed title is `Error::Usage(<its reason>)` before any read or request. A conflict is
/// settled by `threeds::tie::resolve_conflict`; when the service's copy wins it is written back
/// into the archives (one `commit` per archive) and the report's action is `Pulled`, `backup` set.
pub fn push_title(
    s: &Session,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
) -> save_relay::Result<SyncReport> {
    check_not_skipped(title.title)?;
    let _guard = fresh_staging(staging)?;
    stage_archives(title, staging, saved_at)?;
    let game = title_game(title, staging);
    let mut report = push(s, &game, store, None)?;
    if report.sync.action == Action::Conflict {
        if let Some(resolve) = tie::resolve_conflict(&report.sync) {
            report = push(s, &game, store, Some(resolve))?;
        }
    }
    if report.sync.action == Action::Pulled {
        write_staged_to_archives(staging, title)?;
    }
    Ok(report)
}

fn check_not_skipped(title: layout::TitleId) -> save_relay::Result<()> {
    if let Some(skipped) = skip::skipped(title.value()) {
        return Err(Error::Usage(skipped.reason.to_string()));
    }
    Ok(())
}

struct StagingGuard<'a>(&'a Path);

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

fn fresh_staging(staging: &Path) -> save_relay::Result<StagingGuard<'_>> {
    if staging.exists() {
        fs::remove_dir_all(staging).map_err(|e| Error::Io(e.to_string()))?;
    }
    fs::create_dir_all(staging).map_err(|e| Error::Io(e.to_string()))?;
    Ok(StagingGuard(staging))
}

fn title_game(title: &TitleArchives, staging: &Path) -> Game {
    Game {
        manifest: layout::manifest(title.title, &title.name),
        saves_dir: staging.to_path_buf(),
    }
}

fn stage_archives(title: &TitleArchives, staging: &Path, saved_at: u64) -> save_relay::Result<()> {
    let modified = UNIX_EPOCH + Duration::from_secs(saved_at);
    stage_one_archive(title.save, layout::Archive::SaveData, staging, modified)?;
    for &(id, archive) in &title.extdata {
        stage_one_archive(archive, layout::Archive::ExtData(id), staging, modified)?;
    }
    Ok(())
}

fn stage_one_archive(
    archive: &dyn SaveArchive,
    kind: layout::Archive,
    staging: &Path,
    modified: std::time::SystemTime,
) -> save_relay::Result<()> {
    let files = archive.list_files().map_err(|e| Error::Io(e.to_string()))?;
    for info in files {
        let mapped = layout::ArchiveFile::new(kind, &info.path)
            .map_err(|r| Error::StateInvalid(r.to_string()))?;
        let data = archive
            .read_file(&info.path)
            .map_err(|e| Error::Io(e.to_string()))?;
        let mut dest = staging.to_path_buf();
        for segment in mapped.set_path().split('/') {
            dest.push(segment);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::Io(e.to_string()))?;
        }
        fs::write(&dest, &data).map_err(|e| Error::Io(e.to_string()))?;
        fs::File::options()
            .write(true)
            .open(&dest)
            .and_then(|file| file.set_modified(modified))
            .map_err(|e| Error::Io(e.to_string()))?;
    }
    Ok(())
}

fn write_staged_to_archives(staging: &Path, title: &TitleArchives) -> save_relay::Result<()> {
    let mut save_files: MemFiles = BTreeMap::new();
    let mut ext_files: BTreeMap<layout::ExtdataId, MemFiles> = BTreeMap::new();

    for (set_path, bytes) in read_staged_files(staging)? {
        let mapped =
            layout::from_set_path(&set_path).map_err(|r| Error::StateInvalid(r.to_string()))?;
        match mapped.archive {
            layout::Archive::SaveData => {
                save_files.insert(mapped.path, bytes);
            }
            layout::Archive::ExtData(id) => {
                if !title.extdata.iter().any(|&(open_id, _)| open_id == id) {
                    return Err(Error::StateInvalid(format!(
                        "the pulled save set carries extdata {id}, which {} did not open",
                        title.title
                    )));
                }
                ext_files.entry(id).or_default().insert(mapped.path, bytes);
            }
        }
    }

    apply_archive(title.save, &save_files)?;
    for &(id, archive) in &title.extdata {
        if let Some(wanted) = ext_files.get(&id) {
            apply_archive(archive, wanted)?;
        }
    }
    Ok(())
}

fn apply_archive(archive: &dyn SaveArchive, wanted: &MemFiles) -> save_relay::Result<()> {
    let existing = archive.list_files().map_err(|e| Error::Io(e.to_string()))?;
    let mut touched = false;
    for info in existing {
        if !wanted.contains_key(&info.path) {
            archive
                .delete_file(&info.path)
                .map_err(|e| Error::Io(e.to_string()))?;
            touched = true;
        }
    }
    for (rel, data) in wanted {
        archive
            .write_file(rel, data)
            .map_err(|e| Error::Io(e.to_string()))?;
        touched = true;
    }
    if touched {
        archive.commit().map_err(|e| Error::Io(e.to_string()))?;
    }
    Ok(())
}

fn read_staged_files(staging: &Path) -> save_relay::Result<Vec<(String, Vec<u8>)>> {
    fn walk_dir(
        root: &Path,
        dir: &Path,
        out: &mut Vec<(String, Vec<u8>)>,
    ) -> save_relay::Result<()> {
        for entry in fs::read_dir(dir).map_err(|e| Error::Io(e.to_string()))? {
            let entry = entry.map_err(|e| Error::Io(e.to_string()))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(|e| Error::Io(e.to_string()))?;
            if kind.is_dir() {
                walk_dir(root, &path, out)?;
            } else if kind.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| Error::Io(e.to_string()))?;
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                let rel_path = parts.join("/");
                if !card::is_reserved(&rel_path) {
                    let bytes = fs::read(&path).map_err(|e| Error::Io(e.to_string()))?;
                    out.push((rel_path, bytes));
                }
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    if staging.exists() {
        walk_dir(staging, staging, &mut files)?;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}
