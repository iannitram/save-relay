//! The console app's sync core, first slice (#677, roadmap T12): the [`SaveArchive`] trait and
//! the [`Console`] that opens a title's archives, [`MemConsole`], an in-memory console for host
//! tests, and [`collect_title_set`], which turns one title's save data and extdata into the
//! shared 3DS save set [`threeds::layout`](save_relay::threeds::layout) defines. Nothing is
//! pushed, pulled, staged or written here; those are the later slices of #620.

use save_relay::threeds::layout;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::io;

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
