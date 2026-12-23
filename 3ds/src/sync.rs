//! The console app's sync core (#677, #671, #666, #620, #730, roadmap T12 & X22): the
//! [`SaveArchive`] trait and the [`Console`] that opens a title's archives, [`MemConsole`], an
//! in-memory console for host tests, [`collect_title_set`], which turns one title's save data and
//! extdata into the shared 3DS save set [`threeds::layout`](save_relay::threeds::layout) defines,
//! [`TitleArchives`], [`pull_title`] and [`push_title`], which drive one title through
//! [`save_relay::sync`] with the newest-wins conflict rule
//! ([`save_relay::threeds::tie::resolve_conflict`]) and write a pulled set back into the open
//! archives through staging with full rollback on failure, [`pull_title_mirrored`],
//! [`push_title_mirrored`] and [`retry_title_pending`], which mirror saves across Dropbox and
//! Google Drive ([`save_relay::mirror::run`]), and [`CloudsSettings`] (`sdmc:/3ds/save-relay/clouds.json`),
//! which records which clouds are enabled (Nextcloud only alone) and which is primary without
//! ever holding a token or password.

use save_relay::api::{Action, SyncReport};
use save_relay::card;
use save_relay::error::Error;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::mirror::copy::copy_entry;
use save_relay::mirror::run::{
    pull_mirrored, push_mirrored, retry_each_pending, Ctx, Mirrored, Pair, Retried,
};
use save_relay::mirror::Which;
use save_relay::presence::{self, Hold, Mark};
use save_relay::remote::{Precondition, Remote};
use save_relay::scan::{scan, SaveSet};
use save_relay::service::Service;
use save_relay::stamp;
use save_relay::sync::{pull, push, Game, Resolve, Session, SAFETY_KEEP};
use save_relay::threeds::{layout, tie};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use crate::skip;

/// Suggested SD-card path for the console's two-cloud preference file (never holds tokens;
/// tokens live alone in [`crate::signin::DEFAULT_TOKEN_PATH`] and
/// [`crate::drive_signin::DRIVE_TOKEN_PATH`]).
pub const SDMC_CLOUDS_PATH: &str = "sdmc:/3ds/save-relay/clouds.json";

/// Schema format version for `clouds.json`.
pub const CLOUDS_FORMAT: u32 = 1;

/// Upper bound on a `clouds.json` file read from the SD card.
const MAX_CLOUDS_FILE_BYTES: u64 = 16 * 1024;

/// Conflict-loser marker file written inside `history/<entry>/` by the sync engine.
const CONFLICT_LOSER_MARKER: &str = ".save-relay-conflict-loser";

static CLOUDS_TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// One of the console's clouds. Dropbox and Google Drive can be mirrored; Nextcloud (#398)
/// syncs alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleCloud {
    /// Dropbox App folder ([`crate::signin`]).
    Dropbox,
    /// Google Drive `drive.file` ([`crate::drive_signin`]).
    GoogleDrive,
    /// Nextcloud over WebDAV ([`crate::nextcloud_signin`]).
    Nextcloud,
}

impl ConsoleCloud {
    /// The canonical JSON and CLI key: `"dropbox"`, `"gdrive"` or `"nextcloud"`.
    pub fn key(self) -> &'static str {
        match self {
            ConsoleCloud::Dropbox => "dropbox",
            ConsoleCloud::GoogleDrive => "gdrive",
            ConsoleCloud::Nextcloud => "nextcloud",
        }
    }

    /// Display label shown to a person: `"Dropbox"`, `"Google Drive"` or `"Nextcloud"`.
    pub fn label(self) -> &'static str {
        match self {
            ConsoleCloud::Dropbox => "Dropbox",
            ConsoleCloud::GoogleDrive => "Google Drive",
            ConsoleCloud::Nextcloud => "Nextcloud",
        }
    }

    /// The corresponding [`save_relay::service::Service`].
    pub fn service(self) -> Service {
        match self {
            ConsoleCloud::Dropbox => Service::Dropbox,
            ConsoleCloud::GoogleDrive => Service::Gdrive,
            ConsoleCloud::Nextcloud => Service::Nextcloud,
        }
    }

    /// Convert a [`Service`] into a [`ConsoleCloud`].
    pub fn from_service(service: Service) -> save_relay::Result<Self> {
        match service {
            Service::Dropbox => Ok(ConsoleCloud::Dropbox),
            Service::Gdrive => Ok(ConsoleCloud::GoogleDrive),
            Service::Nextcloud => Ok(ConsoleCloud::Nextcloud),
        }
    }

    /// Parse `"dropbox"`, `"gdrive"` (also accepting `"google-drive"`) or `"nextcloud"`.
    pub fn parse(text: &str) -> save_relay::Result<Self> {
        match text {
            "dropbox" => Ok(ConsoleCloud::Dropbox),
            "gdrive" | "google-drive" => Ok(ConsoleCloud::GoogleDrive),
            "nextcloud" => Ok(ConsoleCloud::Nextcloud),
            other => Err(Error::StateInvalid(format!(
                "clouds.json: unknown console cloud '{other}' (expected 'dropbox', 'gdrive' or \
                 'nextcloud')"
            ))),
        }
    }

    /// The cloud this one is mirrored with: Dropbox and Google Drive pair with each other,
    /// Nextcloud with none.
    pub fn other(self) -> Option<Self> {
        match self {
            ConsoleCloud::Dropbox => Some(ConsoleCloud::GoogleDrive),
            ConsoleCloud::GoogleDrive => Some(ConsoleCloud::Dropbox),
            ConsoleCloud::Nextcloud => None,
        }
    }

    /// Default SD-card refresh-token path for this cloud.
    pub fn default_token_path(self) -> &'static str {
        match self {
            ConsoleCloud::Dropbox => crate::signin::DEFAULT_TOKEN_PATH,
            ConsoleCloud::GoogleDrive => crate::drive_signin::DRIVE_TOKEN_PATH,
            ConsoleCloud::Nextcloud => crate::nextcloud_signin::NEXTCLOUD_TOKEN_PATH,
        }
    }

    /// Arrange `dropbox` and `gdrive` into a [`Pair`] with `self` as `primary`; `None` for
    /// Nextcloud, which is never mirrored.
    pub fn pair<'a>(self, dropbox: &'a dyn Remote, gdrive: &'a dyn Remote) -> Option<Pair<'a>> {
        match self {
            ConsoleCloud::Dropbox => Some(Pair {
                primary: dropbox,
                secondary: gdrive,
            }),
            ConsoleCloud::GoogleDrive => Some(Pair {
                primary: gdrive,
                secondary: dropbox,
            }),
            ConsoleCloud::Nextcloud => None,
        }
    }
}

impl Serialize for ConsoleCloud {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.key())
    }
}

impl<'de> Deserialize<'de> for ConsoleCloud {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        ConsoleCloud::parse(&text).map_err(serde::de::Error::custom)
    }
}

fn default_clouds_format() -> u32 {
    CLOUDS_FORMAT
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Non-secret cloud settings stored at [`SDMC_CLOUDS_PATH`] (`sdmc:/3ds/save-relay/clouds.json`).
///
/// Records which clouds are enabled on the console and which is primary. Nextcloud is never
/// enabled with another cloud. Refresh tokens and passwords never live in this file; any JSON carrying token or secret keys (or any unknown
/// key) is refused with [`Error::StateInvalid`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudsSettings {
    #[serde(default = "default_clouds_format")]
    pub format: u32,
    pub primary: ConsoleCloud,
    pub dropbox: bool,
    pub gdrive: bool,
    /// Left out of the file while off, so a build without Nextcloud still reads it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub nextcloud: bool,
}

impl Default for CloudsSettings {
    fn default() -> Self {
        Self {
            format: CLOUDS_FORMAT,
            primary: ConsoleCloud::Dropbox,
            dropbox: true,
            gdrive: false,
            nextcloud: false,
        }
    }
}

impl CloudsSettings {
    /// Enable only `primary`.
    pub fn single(primary: ConsoleCloud) -> Self {
        Self {
            format: CLOUDS_FORMAT,
            primary,
            dropbox: primary == ConsoleCloud::Dropbox,
            gdrive: primary == ConsoleCloud::GoogleDrive,
            nextcloud: primary == ConsoleCloud::Nextcloud,
        }
    }

    /// Enable both Dropbox and Google Drive with `primary` first.
    pub fn both(primary: ConsoleCloud) -> Self {
        Self {
            format: CLOUDS_FORMAT,
            primary,
            dropbox: true,
            gdrive: true,
            nextcloud: false,
        }
    }

    /// Whether `cloud` is enabled in these settings.
    pub fn is_enabled(&self, cloud: ConsoleCloud) -> bool {
        match cloud {
            ConsoleCloud::Dropbox => self.dropbox,
            ConsoleCloud::GoogleDrive => self.gdrive,
            ConsoleCloud::Nextcloud => self.nextcloud,
        }
    }

    /// The secondary cloud when both Dropbox and Google Drive are enabled, else `None`.
    pub fn secondary(&self) -> Option<ConsoleCloud> {
        (self.dropbox && self.gdrive)
            .then(|| self.primary.other())
            .flatten()
    }

    /// Validate format and primary/enabled consistency.
    pub fn validate(&self) -> save_relay::Result<()> {
        if self.format != CLOUDS_FORMAT {
            return Err(Error::StateInvalid(format!(
                "clouds.json format {} is not {CLOUDS_FORMAT}",
                self.format
            )));
        }
        if self.nextcloud && (self.dropbox || self.gdrive) {
            return Err(Error::StateInvalid(
                "clouds.json: Nextcloud cannot be enabled with another cloud".into(),
            ));
        }
        if (self.dropbox || self.gdrive || self.nextcloud) && !self.is_enabled(self.primary) {
            return Err(Error::StateInvalid(format!(
                "clouds.json: primary cloud '{}' is not enabled",
                self.primary.key()
            )));
        }
        Ok(())
    }

    /// Serialize validated settings to pretty JSON with a trailing newline.
    pub fn to_json(&self) -> save_relay::Result<String> {
        self.validate()?;
        let mut text =
            serde_json::to_string_pretty(self).map_err(|e| Error::StateInvalid(e.to_string()))?;
        text.push('\n');
        Ok(text)
    }

    /// Parse and validate `clouds.json` text, refusing any secret/token fields or unknown keys.
    pub fn from_json(text: &str) -> save_relay::Result<Self> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| Error::StateInvalid(e.to_string()))?;
        reject_tokens_and_unknown_keys(&value)?;
        let settings: CloudsSettings =
            serde_json::from_value(value).map_err(|e| Error::StateInvalid(e.to_string()))?;
        settings.validate()?;
        Ok(settings)
    }

    /// Read `clouds.json` from `path`, returning `Ok(None)` when the file does not exist.
    pub fn load_optional(path: &Path) -> save_relay::Result<Option<Self>> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(Error::Io(err.to_string())),
        };
        let len = file.metadata().map_err(|e| Error::Io(e.to_string()))?.len();
        if len > MAX_CLOUDS_FILE_BYTES {
            return Err(Error::StateInvalid("clouds.json is too large".into()));
        }
        let mut text = String::with_capacity(len as usize);
        file.read_to_string(&mut text)
            .map_err(|e| Error::StateInvalid(e.to_string()))?;
        Self::from_json(&text).map(Some)
    }

    /// Read `clouds.json` from `path`, returning [`CloudsSettings::default`] when absent.
    pub fn load(path: &Path) -> save_relay::Result<Self> {
        Ok(Self::load_optional(path)?.unwrap_or_default())
    }

    /// Atomically write validated settings to `path` via a sibling temporary file, sync and rename.
    pub fn save(&self, path: &Path) -> save_relay::Result<()> {
        let json = self.to_json()?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let name = path
            .file_name()
            .ok_or_else(|| Error::Usage("clouds.json path has no file name".into()))?;
        fs::create_dir_all(parent).map_err(|e| Error::Io(e.to_string()))?;

        let mut tmp_name = OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            CLOUDS_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = parent.join(tmp_name);

        let write_res = (|| -> io::Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.flush()?;
            match file.sync_all() {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::Unsupported => {}
                Err(err) => return Err(err),
            }
            drop(file);
            rename_atomic(&tmp, path)
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(Error::Io(err.to_string()));
        }
        Ok(())
    }
}

fn reject_tokens_and_unknown_keys(value: &serde_json::Value) -> save_relay::Result<()> {
    fn contains_secret_word(key: &str) -> bool {
        let lower = key.to_ascii_lowercase();
        [
            "token", "secret", "password", "refresh", "access", "code", "verifier",
        ]
        .iter()
        .any(|word| lower.contains(word))
    }

    fn scan_nested_keys(v: &serde_json::Value) -> save_relay::Result<()> {
        match v {
            serde_json::Value::Object(map) => {
                for (k, child) in map {
                    if contains_secret_word(k) {
                        return Err(Error::StateInvalid(
                            "clouds.json must never hold tokens or secrets".into(),
                        ));
                    }
                    scan_nested_keys(child)?;
                }
                Ok(())
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    scan_nested_keys(item)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    scan_nested_keys(value)?;
    let Some(map) = value.as_object() else {
        return Err(Error::StateInvalid(
            "clouds.json must be a JSON object".into(),
        ));
    };
    for key in map.keys() {
        if !matches!(
            key.as_str(),
            "format" | "primary" | "dropbox" | "gdrive" | "nextcloud"
        ) {
            return Err(Error::StateInvalid(format!(
                "clouds.json: unexpected field '{key}'"
            )));
        }
    }
    Ok(())
}

/// For host tests: make this thread meet the rules of the console's card, in this crate and in
/// the core (`save_relay::local::card_rules_apply`). The answer is the earlier setting.
#[cfg(not(target_os = "horizon"))]
#[doc(hidden)]
pub fn simulate_card_rules(on: bool) -> bool {
    save_relay::local::simulate_card_rules(on)
}

/// Move a finished temporary file onto `target`. Every state file this crate replaces goes
/// through here, so the console's card gets the same answer as the core's local records:
/// `save_relay::local::rename_replacing`.
pub(crate) fn rename_atomic(tmp: &Path, target: &Path) -> io::Result<()> {
    save_relay::local::rename_replacing(tmp, target)
}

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

/// One title's open archives for [`pull_title`], [`push_title`], [`pull_title_mirrored`] and
/// [`push_title_mirrored`].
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

/// Pull one title before play. `saved_at` is as for [`push_title`]. A skip-listed title (or any
/// id outside the 3DS contract) is `Error::Usage` before any archive is read, any staging folder
/// is created or any remote request is sent. Otherwise the console's own files are staged, so
/// `save_relay::sync::pull` decides with them in view: progress not yet synced is uploaded, not
/// replaced, and a change on both sides is settled by `threeds::tie::resolve_conflict` with the
/// losing copy kept in history. An archive that cannot be read is an error. When the report's
/// action is `Pulled`, every archive that will change is snapshotted in memory before the first
/// write, the staged files are written into `title`'s archives (adding or replacing each file,
/// deleting archive files absent from a pulled archive, leaving open extdata archives untouched
/// when the pulled set carries no files for them, and committing each modified archive once). On
/// any write, delete or commit error every archive is restored to its pre-pull snapshot with no
/// further commit, the local sync records and newly written mark are rolled back, and the error is
/// returned. Any other action touches no archive. The staging folder is removed before returning.
/// Extdata on a console with no save data file is not a set the engine takes, so it is not staged:
/// the files of it the pull replaces are first kept in a safety copy (`safety_copy` in the report).
/// A sync of this title cut short by a power loss is settled first ([`finish_interrupted_syncs`]).
pub fn pull_title(
    s: &Session,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
    anyway: bool,
) -> save_relay::Result<SyncReport> {
    check_title_allowed(title)?;
    let _guard = fresh_staging(staging)?;
    let Staged {
        game,
        console,
        unstaged,
        saved_at,
    } = stage_title(store, title, staging, saved_at, true)?;
    let local_snap = LocalSyncSnapshot::capture(store, &game, console, true, false)?;
    let result = (|| {
        let mut report = pull(s, &game, store, None, anyway)?;
        if report.sync.action == Action::Conflict {
            if let Some(resolve) = settle(&report, saved_at) {
                report = pull(s, &game, store, Some(resolve), anyway)?;
            }
        }
        if report.sync.action == Action::Pulled {
            let written =
                keep_unstaged_extdata(store, s.now, staging, title, &unstaged).and_then(|kept| {
                    write_staged_to_archives(staging, title, &|| local_snap.extdata_writing())?;
                    Ok(kept)
                });
            match written {
                Ok(kept) => note_safety_copy(&mut report, kept),
                Err(err) => {
                    local_snap.restore();
                    if !local_snap.had_session && !anyway {
                        clear_own_mark_best_effort(
                            s.remote,
                            &s.layout,
                            &s.device,
                            &game.manifest.id,
                        );
                    }
                    return Err(err);
                }
            }
        }
        Ok(report)
    })();
    local_snap.done();
    if let Ok(report) = &result {
        save_time_known_again(store, &game, report);
    }
    result
}

/// Push one title. `saved_at` is a time the console's save is known to have changed at or after
/// (seconds since the Unix epoch, `0` when unknown; [`crate::seen`]): every staged file gets that
/// modified time where the system can set one, and the conflict rule is handed it directly to
/// compare with the service's.
/// A skip-listed title is `Error::Usage(<its reason>)` before any read or request. A conflict is
/// settled by `threeds::tie::resolve_conflict`; when the service's copy wins it is written back
/// into the archives (one `commit` per archive, restored on failure) and the report's action is
/// `Pulled`, `backup` set. When that write fails, the local sync records are rolled back too, so
/// the next sync meets the same conflict instead of publishing the losing copy.
pub fn push_title(
    s: &Session,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
) -> save_relay::Result<SyncReport> {
    check_title_allowed(title)?;
    let _guard = fresh_staging(staging)?;
    let Staged {
        game,
        console,
        saved_at,
        ..
    } = stage_title(store, title, staging, saved_at, false)?;
    let local_snap = LocalSyncSnapshot::capture(store, &game, console, false, false)?;
    let result = (|| {
        let mut report = push(s, &game, store, None)?;
        if report.sync.action == Action::Conflict {
            if let Some(resolve) = settle(&report, saved_at) {
                report = push(s, &game, store, Some(resolve))?;
            }
        }
        if report.sync.action == Action::Pulled {
            let written =
                write_staged_to_archives(staging, title, &|| local_snap.extdata_writing());
            if let Err(err) = written {
                local_snap.restore();
                return Err(err);
            }
        }
        Ok(report)
    })();
    local_snap.done();
    if let Ok(report) = &result {
        save_time_known_again(store, &game, report);
    }
    result
}

/// Pull one title across both clouds (X22, #730): reconciles the two clouds best-effort, pulls
/// from `p.primary` or falls back to `p.secondary` when the primary is unreachable
/// (`Mirrored::served_by`). As [`pull_title`], it stages the console's files first and settles a
/// conflict, commits each modified archive once, and restores every archive, local sync record and
/// newly placed mark on any write, delete or commit failure.
#[allow(clippy::too_many_arguments)]
pub fn pull_title_mirrored(
    p: &Pair,
    layout: &Layout,
    device: &str,
    now: u64,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
    anyway: bool,
) -> save_relay::Result<Mirrored> {
    check_title_allowed(title)?;
    let _staging_guard = fresh_staging(staging)?;
    let mirror_scratch = store.dirs().data.join("mirror-scratch");
    let _scratch_guard = fresh_staging(&mirror_scratch)?;
    let Staged {
        game,
        console,
        unstaged,
        saved_at,
    } = stage_title(store, title, staging, saved_at, true)?;
    let local_snap = LocalSyncSnapshot::capture(store, &game, console, true, true)?;
    let ctx = Ctx {
        layout,
        device,
        now,
        game: &game,
        store,
        scratch: &mirror_scratch,
    };
    let result = (|| {
        let mut out = pull_mirrored(p, &ctx, None, anyway)?;
        if out.report.sync.action == Action::Conflict {
            if let Some(resolve) = settle(&out.report, saved_at) {
                out = pull_mirrored(p, &ctx, Some(resolve), anyway)?;
            }
        }
        if let Some(backup) = out.report.sync.backup.as_deref() {
            replicate_backup_entry(p, &ctx, out.served_by, backup, &mut out.pending);
        }
        if out.report.sync.action == Action::Pulled {
            let written =
                keep_unstaged_extdata(store, now, staging, title, &unstaged).and_then(|kept| {
                    write_staged_to_archives(staging, title, &|| local_snap.extdata_writing())?;
                    Ok(kept)
                });
            match written {
                Ok(kept) => note_safety_copy(&mut out.report, kept),
                Err(err) => {
                    local_snap.restore();
                    if !local_snap.had_session && !anyway {
                        clear_own_mark_best_effort(p.primary, layout, device, &game.manifest.id);
                        clear_own_mark_best_effort(p.secondary, layout, device, &game.manifest.id);
                    }
                    return Err(err);
                }
            }
        }
        Ok(out)
    })();
    local_snap.done();
    if let Ok(out) = &result {
        save_time_known_again(store, &game, &out.report);
    }
    result
}

/// Push one title across both clouds (X22, #730): stages the title's archives dated `saved_at`,
/// runs [`push_mirrored`], settles any both-changed conflict through
/// [`threeds::tie::resolve_conflict`], replicates both the winning state and any conflict-loser
/// backup entry across both clouds (marking `store.mirror_pending()` if the other cloud cannot be
/// reached), and writes the winning copy back into the console's archives when the service wins.
/// When that write fails, the local sync records are rolled back, as in [`push_title`].
#[allow(clippy::too_many_arguments)]
pub fn push_title_mirrored(
    p: &Pair,
    layout: &Layout,
    device: &str,
    now: u64,
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
) -> save_relay::Result<Mirrored> {
    check_title_allowed(title)?;
    let _staging_guard = fresh_staging(staging)?;
    let mirror_scratch = store.dirs().data.join("mirror-scratch");
    let _scratch_guard = fresh_staging(&mirror_scratch)?;
    let Staged {
        game,
        console,
        saved_at,
        ..
    } = stage_title(store, title, staging, saved_at, false)?;
    let ctx = Ctx {
        layout,
        device,
        now,
        game: &game,
        store,
        scratch: &mirror_scratch,
    };
    let local_snap = LocalSyncSnapshot::capture(store, &game, console, false, true)?;
    let result = (|| {
        let mut out = push_mirrored(p, &ctx, None)?;
        if out.report.sync.action == Action::Conflict {
            if let Some(resolve) = settle(&out.report, saved_at) {
                out = push_mirrored(p, &ctx, Some(resolve))?;
            }
        }
        if let Some(backup) = out.report.sync.backup.as_deref() {
            replicate_backup_entry(p, &ctx, out.served_by, backup, &mut out.pending);
        }
        if out.report.sync.action == Action::Pulled {
            let written =
                write_staged_to_archives(staging, title, &|| local_snap.extdata_writing());
            if let Err(err) = written {
                local_snap.restore();
                return Err(err);
            }
        }
        Ok(out)
    })();
    local_snap.done();
    if let Ok(out) = &result {
        save_time_known_again(store, &game, &out.report);
    }
    result
}

/// Catch up every 3DS title recorded in `store.mirror_pending()` once both clouds are reachable
/// again (X22, #730), reconciling `state.json`, current entries, marks and any non-current history
/// backup entries across `p.primary` and `p.secondary`. A title that fails does not stop the
/// others: every title that was caught up gets its history step, and the failed ones come back in
/// `Retried::failed`, still pending (#861).
pub fn retry_title_pending(
    p: &Pair,
    layout: &Layout,
    device: &str,
    now: u64,
    store: &LocalStore,
    scratch: &Path,
) -> save_relay::Result<Retried> {
    if store.mirror_pending()?.is_empty() {
        return Ok(Retried {
            done: Vec::new(),
            failed: Vec::new(),
        });
    }
    let _guard = fresh_staging(scratch)?;
    let placeholder =
        layout::TitleId::new((u64::from(layout::APPLICATION_HIGH) << 32) | (0x00E0_0000 << 8))
            .map_err(|r| Error::StateInvalid(r.to_string()))?;
    let game = Game {
        manifest: layout::manifest(placeholder, "pending"),
        saves_dir: scratch.to_path_buf(),
    };
    let ctx = Ctx {
        layout,
        device,
        now,
        game: &game,
        store,
        scratch,
    };
    let retried = retry_each_pending(p, &ctx)?;
    for report in &retried.done {
        if sync_history_entries_both_ways(p.primary, p.secondary, layout, &report.game, scratch)
            .is_err()
        {
            let _ = store.mark_mirror_pending(&report.game);
        }
    }
    Ok(retried)
}

fn replicate_backup_entry(
    p: &Pair,
    ctx: &Ctx,
    served_by: Which,
    backup: &str,
    pending: &mut Vec<Which>,
) {
    let (from_remote, to_remote, other) = match served_by {
        Which::Primary => (p.primary, p.secondary, Which::Secondary),
        Which::Secondary => (p.secondary, p.primary, Which::Primary),
    };
    let id = &ctx.game.manifest.id;
    let res = copy_entry(from_remote, to_remote, ctx.layout, id, backup, ctx.scratch).and_then(
        |copied| {
            if copied.skipped {
                copy_conflict_loser_marker(from_remote, to_remote, ctx.layout, id, backup)?;
            }
            Ok(())
        },
    );
    if res.is_err() {
        let _ = ctx.store.mark_mirror_pending(id);
        if !pending.contains(&other) {
            pending.push(other);
        }
    }
}

fn copy_conflict_loser_marker(
    from_remote: &dyn Remote,
    to_remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    entry: &str,
) -> save_relay::Result<()> {
    let marker = format!("{}/{CONFLICT_LOSER_MARKER}", layout.entry_dir(game, entry));
    match from_remote.get(&marker) {
        Ok((bytes, _)) => {
            if matches!(to_remote.get(&marker), Err(Error::NotFound(_))) {
                to_remote.put(&marker, &bytes, &Precondition::Any)?;
            }
            Ok(())
        }
        Err(Error::NotFound(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

fn sync_history_entries_both_ways(
    primary: &dyn Remote,
    secondary: &dyn Remote,
    layout: &Layout,
    game: &str,
    scratch: &Path,
) -> save_relay::Result<()> {
    sync_history_one_way(primary, secondary, layout, game, scratch)?;
    sync_history_one_way(secondary, primary, layout, game, scratch)?;
    Ok(())
}

fn sync_history_one_way(
    from_remote: &dyn Remote,
    to_remote: &dyn Remote,
    layout: &Layout,
    game: &str,
    scratch: &Path,
) -> save_relay::Result<()> {
    let history_dir = layout.history_dir(game);
    let entries = match from_remote.list(&history_dir) {
        Ok(entries) => entries,
        Err(Error::NotFound(_)) => return Ok(()),
        Err(err) => return Err(err),
    };
    for item in entries {
        if !item.is_dir {
            continue;
        }
        let copied = copy_entry(from_remote, to_remote, layout, game, &item.name, scratch)?;
        if copied.skipped {
            copy_conflict_loser_marker(from_remote, to_remote, layout, game, &item.name)?;
        }
    }
    Ok(())
}

fn check_title_allowed(title: &TitleArchives) -> save_relay::Result<()> {
    if let Some(skipped) = skip::skipped(title.title.value()) {
        return Err(Error::Usage(skipped.reason.to_string()));
    }
    layout::TitleId::new(title.title.value()).map_err(|r| Error::Usage(r.to_string()))?;
    for &(id, _) in &title.extdata {
        layout::ExtdataId::new(u64::from(id.value())).map_err(|r| Error::Usage(r.to_string()))?;
    }
    Ok(())
}

/// Folder under the store's data folder with one file per title whose sync has not finished.
const UNFINISHED_DIR: &str = "3ds-sync-unfinished";

/// Schema format version of a file in [`UNFINISHED_DIR`].
const UNFINISHED_FORMAT: u32 = 1;

/// Folder under the store's data folder with one empty file, named by game id, per title whose
/// save was left part written by a sync cut short: no time is known for such a save.
const TIME_UNKNOWN_DIR: &str = "3ds-save-time-unknown";

/// The local sync records of one title as they were before a sync began, and the save the console
/// held then, kept on the card until that sync is done.
#[derive(Serialize, Deserialize)]
struct Unfinished {
    format: u32,
    last: Option<Vec<u8>>,
    session: Option<Vec<u8>>,
    push_waiting: Option<Vec<u8>>,
    /// The console's save as it was staged for the engine. Empty when nothing was staged, and in
    /// a file that does not carry it.
    #[serde(default)]
    console: SaveSet,
    /// The sync ran on two clouds, so one of them may hold less than the other.
    #[serde(default)]
    two_clouds: bool,
}

/// The hash of each file whose set path starts with `prefix`, by path.
fn hashes<'a>(set: &'a SaveSet, prefix: &str) -> BTreeMap<&'a str, &'a str> {
    set.files
        .iter()
        .filter(|file| file.path.starts_with(prefix))
        .map(|file| (file.path.as_str(), file.sha256.as_str()))
        .collect()
}

/// Same paths with the same hashes, in any order.
fn same_files(a: &SaveSet, b: &SaveSet) -> bool {
    a.files.len() == b.files.len() && hashes(a, "") == hashes(b, "")
}

/// [`same_files`] for the extdata files alone.
fn same_extdata(a: &SaveSet, b: &SaveSet) -> bool {
    hashes(a, "extdata/") == hashes(b, "extdata/")
}

/// The three per-title record files an [`Unfinished`] holds, in its field order.
fn title_record_paths(store: &LocalStore, game_id: &str) -> [PathBuf; 3] {
    let data = &store.dirs().data;
    ["last", "session", "push-waiting"].map(|dir| data.join(dir).join(format!("{game_id}.json")))
}

fn unfinished_path(store: &LocalStore, game_id: &str) -> PathBuf {
    store
        .dirs()
        .data
        .join(UNFINISHED_DIR)
        .join(format!("{game_id}.json"))
}

/// The empty file beside the [`Unfinished`] record at `record` that says the sync had begun to
/// write the service's copy into an extdata archive. Save data is lost until its commit, but an
/// extdata write takes effect at once, so from then on the console may hold a mix of its old
/// save and the service's. It is a file of its own because the record must never be replaced: a
/// rename over an existing file is a delete and a rename on the console, and a power loss
/// between the two would lose the record.
fn extdata_writing_path(record: &Path) -> PathBuf {
    record.with_extension("writing")
}

fn time_unknown_path(store: &LocalStore, game_id: &str) -> PathBuf {
    store.dirs().data.join(TIME_UNKNOWN_DIR).join(game_id)
}

/// True while the title's save may be a mix left by a write-back cut short. No time is known
/// for such a save, so a sync hands the conflict rule `0` and the service's copy wins.
fn save_time_unknown(store: &LocalStore, game_id: &str) -> bool {
    time_unknown_path(store, game_id).exists()
}

/// Ends [`save_time_unknown`] once a sync of the title has left the console and the service in
/// step. A sync that changed nothing (a conflict left open, a cloud out of reach, a title open
/// elsewhere) keeps it.
fn save_time_known_again(store: &LocalStore, game: &Game, report: &SyncReport) {
    if matches!(
        report.sync.action,
        Action::Noop | Action::Adopted | Action::Pulled | Action::Pushed
    ) {
        let _ = remove_if_there(&time_unknown_path(store, &game.manifest.id));
    }
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Settles every title whose pull or push began and never finished (the console lost power, or
/// the app was closed, part way). `console_save` reads what a title's archives hold now, by game
/// id (`None` when they cannot be read). Three cases are told apart by the last-synced record the
/// sync left:
///
/// - It describes the save the console held when the sync began (the engine recorded an upload
///   of the console's own save, and the app stopped during a later request or while the second
///   cloud was brought level). The record is right, so the records stay as they are; play since
///   then is a plain push. After a sync on two clouds the title is also recorded as pending,
///   because the upload may have reached one cloud only.
/// - It describes the save the console holds now (the service's copy was written into the
///   archives and committed, and the app stopped before it removed the file). The record is
///   right again and stays, as above.
/// - Anything else (the service's copy was recorded and never reached the archives, or reached
///   them in part). The records from before that sync are put back, so the next sync compares
///   the console's save with them and meets the same conflict again, instead of taking a save
///   that was never written back for a synced one. When the write-back had reached an extdata
///   archive and the console's extdata is not what it was before (an extdata write takes effect
///   at once, save data only at its commit), the save may be a mix nobody played: until a sync
///   of the title ends in step its time counts as unknown, so the service's copy wins the
///   conflict and the mix goes to history. In every other case no mix can exist, and the save
///   keeps its time.
///
/// Returns the game ids whose records were put back. The app calls it before it compares titles;
/// [`pull_title`], [`push_title`] and their mirrored forms settle their own title the same way.
pub fn finish_interrupted_syncs(
    store: &LocalStore,
    console_save: &dyn Fn(&str) -> Option<SaveSet>,
) -> save_relay::Result<Vec<String>> {
    let dir = store.dirs().data.join(UNFINISHED_DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(Error::Io(err.to_string())),
    };
    let mut restored = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| Error::Io(e.to_string()))?.path();
        // A mark is settled with its record, and only a mark left without one goes here.
        if path.extension().is_some_and(|ext| ext == "writing")
            && path.with_extension("json").exists()
        {
            continue;
        }
        restored.extend(finish_interrupted_sync(store, &path, console_save)?);
    }
    restored.sort();
    Ok(restored)
}

/// [`finish_interrupted_syncs`] for the one file at `path`, which need not exist. Returns the
/// game id when its records were put back.
fn finish_interrupted_sync(
    store: &LocalStore,
    path: &Path,
    console_save: &dyn Fn(&str) -> Option<SaveSet>,
) -> save_relay::Result<Option<String>> {
    let io = |e: io::Error| Error::Io(e.to_string());
    let writing = extdata_writing_path(path);
    // The mark goes first: a mark that outlived its record would speak for a later sync.
    let settled = || {
        remove_if_there(&writing)
            .and_then(|()| remove_if_there(path))
            .map_err(io)
    };
    let game_id = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".json"))
        .filter(|id| layout::TitleId::from_game_id(id).is_ok());
    let unfinished = game_id.and_then(|_| {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str::<Unfinished>(&text)
            .ok()
            .filter(|u| u.format == UNFINISHED_FORMAT)
    });
    // A file that is not a whole record (a leftover temporary file, a file emptied because it
    // could not be removed) restores nothing.
    let (Some(game_id), Some(unfinished)) = (game_id, unfinished) else {
        settled()?;
        return Ok(None);
    };

    let now = console_save(game_id);
    let recorded = store
        .load_last(game_id)
        .ok()
        .flatten()
        .map(|last| last.save_set());
    let is_recorded =
        |set: &SaveSet| !set.is_empty() && recorded.as_ref().is_some_and(|r| same_files(r, set));
    if is_recorded(&unfinished.console) || now.as_ref().is_some_and(is_recorded) {
        // The record is right. A cloud may hold less than the other: have it caught up.
        if unfinished.two_clouds {
            store.mark_mirror_pending(game_id)?;
        }
        settled()?;
        return Ok(None);
    }

    // Each step can be repeated, and the record goes last, so a power loss here is settled again.
    let extdata_untouched = now
        .as_ref()
        .is_some_and(|now| same_extdata(now, &unfinished.console));
    if writing.exists() && !extdata_untouched {
        let mark = time_unknown_path(store, game_id);
        mark.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&mark, b""))
            .map_err(io)?;
    }
    let contents = [unfinished.last, unfinished.session, unfinished.push_waiting];
    for (record, content) in title_record_paths(store, game_id).iter().zip(&contents) {
        put_back(record, content.as_deref())?;
    }
    settled()?;
    Ok(Some(game_id.to_string()))
}

/// Makes `path` hold `content` again, or not exist when it did not.
fn put_back(path: &Path, content: Option<&[u8]>) -> save_relay::Result<()> {
    let done = match content {
        Some(bytes) => path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(path, bytes)),
        None => remove_if_there(path),
    };
    done.map_err(|e| Error::Io(e.to_string()))
}

/// One title staged for the engine by [`stage_title`].
struct Staged {
    game: Game,
    /// The console's save as staged: its files' paths and hashes.
    console: SaveSet,
    /// From [`stage_for_pull`]; empty for a push.
    unstaged: Vec<String>,
    /// The save time to hand the conflict rule: the caller's, or `0` while
    /// [`save_time_unknown`].
    saved_at: u64,
}

/// Stages the title's archives in the fresh folder `staging`, then settles a sync of this title
/// that was cut short ([`finish_interrupted_syncs`]), with the staged files as what the console
/// holds now.
fn stage_title(
    store: &LocalStore,
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
    for_pull: bool,
) -> save_relay::Result<Staged> {
    let game = title_game(title, staging);
    let game_id = game.manifest.id.as_str();
    let mut saved_at = if save_time_unknown(store, game_id) {
        0
    } else {
        saved_at
    };
    loop {
        let unstaged = if for_pull {
            stage_for_pull(title, staging, saved_at)?
        } else {
            stage_archives(title, staging, saved_at)?;
            Vec::new()
        };
        let console = scan(
            &game.saves_dir,
            &game.manifest.include,
            &game.manifest.exclude,
        )?;
        finish_interrupted_sync(store, &unfinished_path(store, game_id), &|_| {
            Some(console.clone())
        })?;
        if saved_at != 0 && save_time_unknown(store, game_id) {
            // Found out only now: stage again, so the staged files carry no time either.
            saved_at = 0;
            fs::remove_dir_all(staging)
                .and_then(|()| fs::create_dir_all(staging))
                .map_err(|e| Error::Io(e.to_string()))?;
            continue;
        }
        return Ok(Staged {
            game,
            console,
            unstaged,
            saved_at,
        });
    }
}

/// Snapshot of the local sync records `pull` and `push` update, so an archive failure after the
/// engine staged its download leaves them unchanged for the next attempt. The per-title records
/// are also kept on the card ([`UNFINISHED_DIR`]), with the staged console save's file hashes,
/// until [`LocalSyncSnapshot::done`], so a sync cut short by a power loss is settled by
/// [`finish_interrupted_syncs`].
struct LocalSyncSnapshot {
    record: Unfinished,
    record_paths: [PathBuf; 3],
    mirror_pending: Option<(PathBuf, Option<Vec<u8>>)>,
    had_session: bool,
    unfinished: PathBuf,
}

impl LocalSyncSnapshot {
    /// Call it with the console's save as staged (`console`) before the engine runs, which may
    /// replace the staged files with a download.
    /// A push passes `with_mirror_pending: false`: what it sent before the write-back failed
    /// stays on the clouds, so a second cloud recorded as behind still is.
    fn capture(
        store: &LocalStore,
        game: &Game,
        console: SaveSet,
        with_mirror_pending: bool,
        two_clouds: bool,
    ) -> save_relay::Result<Self> {
        let game_id = game.manifest.id.as_str();
        let record_paths = title_record_paths(store, game_id);
        let record = Unfinished {
            format: UNFINISHED_FORMAT,
            last: read_optional_bytes(&record_paths[0])?,
            session: read_optional_bytes(&record_paths[1])?,
            push_waiting: read_optional_bytes(&record_paths[2])?,
            console,
            two_clouds,
        };
        let unfinished = unfinished_path(store, game_id);
        write_unfinished(&unfinished, &record)?;

        let mirror_pending = if with_mirror_pending {
            let path = store.dirs().data.join("mirror-pending.json");
            let bytes = read_optional_bytes(&path)?;
            Some((path, bytes))
        } else {
            None
        };
        Ok(Self {
            had_session: record.session.is_some(),
            record,
            record_paths,
            mirror_pending,
            unfinished,
        })
    }

    /// Call it before the first write into an extdata archive ([`extdata_writing_path`]). An
    /// error means the card does not know that write began, so it may not.
    fn extdata_writing(&self) -> save_relay::Result<()> {
        File::create(extdata_writing_path(&self.unfinished))
            .and_then(|mark| sync_file(&mark))
            .map_err(|e| Error::Io(e.to_string()))
    }

    fn restore(&self) {
        let record = &self.record;
        let contents = [&record.last, &record.session, &record.push_waiting];
        for (path, content) in self.record_paths.iter().zip(contents) {
            let _ = put_back(path, content.as_deref());
        }
        if let Some((path, content)) = &self.mirror_pending {
            let _ = put_back(path, content.as_deref());
        }
    }

    /// The sync ended, with a result or an error: nothing is left to undo after a power loss.
    /// A file that will not go is emptied instead, so it cannot undo this finished sync later.
    /// A mark that will not go is tried again before the title's next sync.
    fn done(self) {
        let _ = remove_if_there(&extdata_writing_path(&self.unfinished));
        if remove_if_there(&self.unfinished).is_err() && remove_if_there(&self.unfinished).is_err()
        {
            let _ = fs::write(&self.unfinished, b"");
        }
    }
}

/// `sync_all`, where the system has it.
fn sync_file(file: &File) -> io::Result<()> {
    match file.sync_all() {
        Err(err) if err.kind() != ErrorKind::Unsupported => Err(err),
        _ => Ok(()),
    }
}

/// Writes `record` at `path` through a sibling temporary file, so a power loss never leaves half
/// a record under the real name.
fn write_unfinished(path: &Path, record: &Unfinished) -> save_relay::Result<()> {
    let json = serde_json::to_vec(record).map_err(|e| Error::StateInvalid(e.to_string()))?;
    replace_flushed(path, &json).map_err(|e| Error::Io(e.to_string()))
}

/// Puts `bytes` at `path` through a sibling temporary file (`.json.tmp`), flushed to the card
/// before the rename. A failure leaves the old file and no temporary one.
pub(crate) fn replace_flushed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let written = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        sync_file(&file)?;
        drop(file);
        rename_atomic(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

fn read_optional_bytes(path: &Path) -> save_relay::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::Io(err.to_string())),
    }
}

fn clear_own_mark_best_effort(remote: &dyn Remote, layout: &Layout, device: &str, game_id: &str) {
    let path = layout.playing_path(game_id);
    let Ok((bytes, _)) = remote.get(&path) else {
        return;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };
    let Ok(mark) = Mark::from_json(text) else {
        return;
    };
    if presence::check(Some(&mark), device) == Hold::Mine {
        let _ = remote.delete(&path);
    }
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

/// `threeds::tie` on `report`, with `saved_at` as the console's time whatever the SD card kept as
/// the staged files' modified time.
fn settle(report: &SyncReport, saved_at: u64) -> Option<Resolve> {
    let mut data = report.sync.clone();
    if let Some(local) = data.local.as_mut() {
        local.time = stamp::rfc3339(saved_at);
    }
    tie::resolve_conflict(&data)
}

/// [`stage_archives`] for a pull. A console with no save data file holds no save the engine
/// accepts (extdata alone is not a set), so nothing of it is staged; the set paths of the extdata
/// files left out are returned, for [`keep_unstaged_extdata`].
fn stage_for_pull(
    title: &TitleArchives,
    staging: &Path,
    saved_at: u64,
) -> save_relay::Result<Vec<String>> {
    stage_archives(title, staging, saved_at)?;
    let extdata = staging.join("extdata");
    if staging.join("savedata").exists() || !extdata.exists() {
        return Ok(Vec::new());
    }
    let unstaged = read_staged_files(staging)?
        .into_iter()
        .map(|(set_path, _)| set_path)
        .collect();
    fs::remove_dir_all(&extdata).map_err(|e| Error::Io(e.to_string()))?;
    Ok(unstaged)
}

/// Before a pull is written into the archives: the console's extdata files the engine never saw
/// (`unstaged`, from [`stage_for_pull`]) and the pulled set is about to replace or delete are
/// copied into a new safety copy folder of the title, as the engine does for the files it
/// replaces (`<store data>/safety/<game id>/<UTC time>/extdata/<id>/<path>`). Returns that
/// folder, `None` when nothing will be replaced. An error means nothing was replaced.
fn keep_unstaged_extdata(
    store: &LocalStore,
    now: u64,
    staging: &Path,
    title: &TitleArchives,
    unstaged: &[String],
) -> save_relay::Result<Option<PathBuf>> {
    if unstaged.is_empty() {
        return Ok(None);
    }
    let io = |e: io::Error| Error::Io(format!("could not keep a safety copy: {e}"));
    let pulled: BTreeMap<String, Vec<u8>> = read_staged_files(staging)?.into_iter().collect();
    let mut replaced: Vec<(&str, Vec<u8>)> = Vec::new();
    for set_path in unstaged {
        let mapped =
            layout::from_set_path(set_path).map_err(|r| Error::StateInvalid(r.to_string()))?;
        let layout::Archive::ExtData(id) = mapped.archive else {
            continue;
        };
        // An extdata archive the pulled set carries no file for is left as it is.
        let prefix = format!("extdata/{id}/");
        if !pulled.keys().any(|path| path.starts_with(&prefix)) {
            continue;
        }
        let Some(&(_, archive)) = title.extdata.iter().find(|&&(open, _)| open == id) else {
            continue;
        };
        let bytes = archive.read_file(&mapped.path).map_err(io)?;
        if pulled.get(set_path) != Some(&bytes) {
            replaced.push((set_path, bytes));
        }
    }
    if replaced.is_empty() {
        return Ok(None);
    }

    let game_id = title.title.game_id();
    let root = store.safety_root(&game_id);
    fs::create_dir_all(&root).map_err(io)?;
    let stamp = stamp::entry_stamp(now);
    let mut dir = root.join(&stamp);
    let mut n = 1;
    loop {
        match fs::create_dir(&dir) {
            Ok(()) => break,
            Err(err) if err.kind() == ErrorKind::AlreadyExists && n < 100 => {
                n += 1;
                dir = root.join(format!("{stamp}-{n}"));
            }
            Err(err) => return Err(io(err)),
        }
    }
    let copied = replaced.iter().try_for_each(|(set_path, bytes)| {
        let mut dest = dir.clone();
        dest.extend(set_path.split('/'));
        dest.parent().map_or(Ok(()), fs::create_dir_all)?;
        fs::write(&dest, bytes)
    });
    if let Err(err) = copied {
        let _ = fs::remove_dir_all(&dir);
        return Err(io(err));
    }
    store.prune_safety(&game_id, SAFETY_KEEP);
    Ok(Some(dir))
}

/// Names the safety copy [`keep_unstaged_extdata`] made in `report`, when the engine made none.
fn note_safety_copy(report: &mut SyncReport, kept: Option<PathBuf>) {
    if report.safety_copy.is_none() {
        report.safety_copy = kept.map(|dir| dir.display().to_string());
    }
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
        // Best effort: a file time cannot be set everywhere (the console's standard library may
        // refuse), and the conflict rule is handed `saved_at` directly ([`settle`]).
        let _ = fs::File::options()
            .write(true)
            .open(&dest)
            .and_then(|file| file.set_modified(modified));
    }
    Ok(())
}

/// `before_extdata` runs once, right before the first write or delete in an extdata archive, and
/// not at all when the staged set has no extdata; its error stops the write-back.
fn write_staged_to_archives(
    staging: &Path,
    title: &TitleArchives,
    before_extdata: &dyn Fn() -> save_relay::Result<()>,
) -> save_relay::Result<()> {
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

    let mut targets: Vec<(&dyn SaveArchive, &MemFiles)> = Vec::with_capacity(1 + ext_files.len());
    targets.push((title.save, &save_files));
    for &(id, archive) in &title.extdata {
        if let Some(wanted) = ext_files.get(&id) {
            targets.push((archive, wanted));
        }
    }

    let mut snapshots: Vec<MemFiles> = Vec::with_capacity(targets.len());
    for &(archive, _) in &targets {
        snapshots.push(snapshot_archive(archive)?);
    }

    let apply_result = (|| -> save_relay::Result<()> {
        let mut modified: Vec<&dyn SaveArchive> = Vec::with_capacity(targets.len());
        for (index, (&(archive, wanted), existing)) in
            targets.iter().zip(snapshots.iter()).enumerate()
        {
            // The save data is the first target, and extdata is one only with files to write.
            if index == 1 {
                before_extdata()?;
            }
            let mut touched = false;
            for path in existing.keys() {
                if !wanted.contains_key(path) {
                    archive
                        .delete_file(path)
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
                modified.push(archive);
            }
        }
        for archive in modified {
            archive.commit().map_err(|e| Error::Io(e.to_string()))?;
        }
        Ok(())
    })();

    if let Err(err) = apply_result {
        for (&(archive, _), snap) in targets.iter().zip(snapshots.iter()) {
            restore_archive(archive, snap);
        }
        return Err(err);
    }

    Ok(())
}

fn snapshot_archive(archive: &dyn SaveArchive) -> save_relay::Result<MemFiles> {
    let mut snap = MemFiles::new();
    for info in archive.list_files().map_err(|e| Error::Io(e.to_string()))? {
        let bytes = archive
            .read_file(&info.path)
            .map_err(|e| Error::Io(e.to_string()))?;
        snap.insert(info.path, bytes);
    }
    Ok(snap)
}

fn restore_archive(archive: &dyn SaveArchive, snapshot: &MemFiles) {
    let mut present = BTreeSet::new();
    if let Ok(current) = archive.list_files() {
        for info in current {
            if snapshot.contains_key(&info.path) {
                present.insert(info.path);
            } else {
                let _ = archive.delete_file(&info.path);
            }
        }
    }
    for (rel, orig_bytes) in snapshot {
        let unchanged = present.contains(rel)
            && archive
                .read_file(rel)
                .is_ok_and(|cur| cur.as_slice() == orig_bytes.as_slice());
        if !unchanged {
            let _ = archive.write_file(rel, orig_bytes);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "save-relay-3ds-clouds-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// An archive that takes every write and delete.
    #[derive(Default)]
    struct Writable(RefCell<MemFiles>);

    impl SaveArchive for Writable {
        fn list_files(&self) -> io::Result<Vec<FileInfo>> {
            let files = self.0.borrow().clone();
            MemArchive { files }.list_files()
        }
        fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
            let files = self.0.borrow().clone();
            MemArchive { files }.read_file(rel)
        }
        fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
            self.0.borrow_mut().insert(rel.into(), data.to_vec());
            Ok(())
        }
        fn delete_file(&self, rel: &str) -> io::Result<()> {
            self.0.borrow_mut().remove(rel);
            Ok(())
        }
        fn commit(&self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_extdata_mark_comes_once_right_before_the_first_extdata_write_or_not_at_all() {
        let dir = Scratch::new("extdata-mark");
        let title_id = layout::TitleId::new(0x0004_0000_e001_2300).unwrap();
        let (one, two) = (
            layout::ExtdataId::new(0x0e01).unwrap(),
            layout::ExtdataId::new(0x0e02).unwrap(),
        );
        let (save, ext_one, ext_two) = (
            Writable::default(),
            Writable::default(),
            Writable::default(),
        );
        ext_one.write_file("old", b"old").unwrap();
        let title = TitleArchives {
            title: title_id,
            name: "a title".into(),
            save: &save,
            extdata: vec![(one, &ext_one), (two, &ext_two)],
        };
        let stage = |set_path: &str| {
            let path = dir.0.join(set_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"new").unwrap();
        };

        // The console has extdata open, but the pulled set carries none.
        stage("savedata/main");
        write_staged_to_archives(&dir.0, &title, &|| {
            panic!("no extdata is written, so no mix is possible")
        })
        .unwrap();
        assert_eq!(ext_one.read_file("old").unwrap(), b"old");

        stage(&format!("extdata/{one}/new"));
        stage(&format!("extdata/{two}/new"));
        let marks = std::cell::Cell::new(0);
        write_staged_to_archives(&dir.0, &title, &|| {
            marks.set(marks.get() + 1);
            assert_eq!(ext_one.0.borrow().len(), 1, "nothing written or deleted");
            assert!(ext_two.0.borrow().is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(marks.get(), 1);
        assert_eq!(ext_two.read_file("new").unwrap(), b"new");

        // A mark that cannot be written stops the write-back and leaves the archives as they were.
        ext_one.write_file("new", b"newer").unwrap();
        let failed = write_staged_to_archives(&dir.0, &title, &|| Err(Error::Io("full".into())));
        assert!(failed.is_err());
        assert_eq!(ext_one.read_file("new").unwrap(), b"newer");
    }

    #[test]
    fn the_unfinished_record_is_written_once_and_the_mark_goes_beside_it() {
        let dir = Scratch::new("unfinished-once");
        let store = LocalStore::new(save_relay::platform::AppDirs {
            config: dir.0.join("config"),
            data: dir.0.join("data"),
        });
        let title = layout::TitleId::new(0x0004_0000_e001_2300).unwrap();
        let game = Game {
            manifest: layout::manifest(title, "a title"),
            saves_dir: dir.0.join("staging"),
        };
        let snap =
            LocalSyncSnapshot::capture(&store, &game, SaveSet::default(), false, false).unwrap();
        let record = unfinished_path(&store, &title.game_id());
        let written = fs::read(&record).unwrap();
        // A rename over the record would need this name: nothing may be written there.
        fs::create_dir(record.with_extension("json.tmp")).unwrap();

        snap.extdata_writing().unwrap();

        assert!(extdata_writing_path(&record).exists());
        assert_eq!(fs::read(&record).unwrap(), written);
        snap.done();
        assert!(!record.exists() && !extdata_writing_path(&record).exists());
    }

    #[test]
    fn clouds_settings_default_and_round_trip_without_tokens() {
        assert_eq!(SDMC_CLOUDS_PATH, "sdmc:/3ds/save-relay/clouds.json");
        let dir = Scratch::new("roundtrip");
        let path = dir.0.join("clouds.json");

        assert_eq!(CloudsSettings::load_optional(&path).unwrap(), None);
        assert_eq!(
            CloudsSettings::load(&path).unwrap(),
            CloudsSettings::default()
        );
        assert_eq!(CloudsSettings::default().secondary(), None);

        let both = CloudsSettings::both(ConsoleCloud::GoogleDrive);
        assert_eq!(both.secondary(), Some(ConsoleCloud::Dropbox));
        assert_eq!(both.primary.service(), Service::Gdrive);
        both.save(&path).unwrap();

        let loaded = CloudsSettings::load(&path).unwrap();
        assert_eq!(loaded, both);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("token"), "{raw}");
        assert!(!raw.contains("secret"), "{raw}");
        assert!(!raw.contains("refresh"), "{raw}");

        // Accepts the "google-drive" spelling on read and canonicalizes to "gdrive" on write.
        let alias = CloudsSettings::from_json(
            r#"{"format":1,"primary":"google-drive","dropbox":true,"gdrive":true}"#,
        )
        .unwrap();
        assert_eq!(alias, both);
    }

    #[test]
    fn clouds_settings_refuses_tokens_unknown_fields_unknown_services_and_disabled_primary() {
        for forbidden in [
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"token":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"refresh_token":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"access_token":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"client_secret":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"password":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"device_code":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"code_verifier":"abc"}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"extra":1}"#,
            r#"{"format":1,"primary":"nextcloud","dropbox":true,"gdrive":true}"#,
            r#"{"format":2,"primary":"dropbox","dropbox":true,"gdrive":true}"#,
            r#"{"format":1,"primary":"gdrive","dropbox":true,"gdrive":false}"#,
        ] {
            assert!(
                matches!(
                    CloudsSettings::from_json(forbidden),
                    Err(Error::StateInvalid(_))
                ),
                "expected StateInvalid for {forbidden}"
            );
        }
        assert_eq!(
            ConsoleCloud::from_service(Service::Nextcloud).unwrap(),
            ConsoleCloud::Nextcloud
        );
    }

    #[test]
    fn clouds_settings_take_nextcloud_alone_and_read_a_file_from_before_it() {
        let old = CloudsSettings::from_json(
            r#"{"format":1,"primary":"gdrive","dropbox":true,"gdrive":true}"#,
        )
        .unwrap();
        assert!(!old.nextcloud);
        assert!(!old.to_json().unwrap().contains("nextcloud"));

        let alone = CloudsSettings::single(ConsoleCloud::Nextcloud);
        assert_eq!(alone.secondary(), None);
        assert_eq!(ConsoleCloud::Nextcloud.other(), None);
        let text = alone.to_json().unwrap();
        assert!(!text.contains("password"), "{text}");
        assert_eq!(CloudsSettings::from_json(&text).unwrap(), alone);

        for refused in [
            r#"{"format":1,"primary":"dropbox","dropbox":true,"gdrive":false,"nextcloud":true}"#,
            r#"{"format":1,"primary":"nextcloud","dropbox":false,"gdrive":true,"nextcloud":true}"#,
            r#"{"format":1,"primary":"nextcloud","dropbox":false,"gdrive":false,"nextcloud":false,"x":1}"#,
            r#"{"format":1,"primary":"dropbox","dropbox":false,"gdrive":false,"nextcloud":true}"#,
        ] {
            assert!(
                matches!(
                    CloudsSettings::from_json(refused),
                    Err(Error::StateInvalid(_))
                ),
                "expected StateInvalid for {refused}"
            );
        }
    }
}
