//! The 3DS save-set contract in code (#393; in words: `docs/3ds-layouts.md`). Pure: strings
//! and numbers in, strings out, no file access, so the console app (#341), the Azahar-Universal
//! fork and the synthetic fixture generator (#394) all map paths the same way.
//!
//! One relay game per 3DS application title, `3ds-<title id, 16 lowercase hex>`. Its save set
//! holds two kinds of file:
//!
//! - `savedata/<path>`: the files of the title's save data archive;
//! - `extdata/<extdata id, 8 lowercase hex>/<path>`: the files of its extdata archive.
//!
//! `<path>` is the file's path inside its archive (`a/b.bin`). Three layouts carry the same
//! files:
//!
//! - the **save set** (`savedata/a/b.bin`), on the service;
//! - an **archive** ([`ArchiveFile`]): what the console reads and writes through FS, and what a
//!   Checkpoint-style backup folder (one folder per archive per backup) holds;
//! - an **emulator's user folder** (Azahar, and the Citra family it comes from):
//!   `sdmc/Nintendo 3DS/<32 zeros>/<32 zeros>/title/00040000/<low>/data/00000001/a/b.bin` and
//!   `.../extdata/00000000/<ID>/user/a/b.bin`.
//!
//! Every layout maps to an [`ArchiveFile`] and back, so a file maps between any two of them.
//! Archive metadata (Azahar's `00000001.metadata`, the extdata folder's `metadata`, `icon` and
//! `boss/`) is never in the set: each device keeps its own.

use crate::card;
use crate::manifest::{Manifest, SAVES_FROM_LAUNCHER};
use crate::scan::SaveSet;
use std::collections::BTreeMap;
use std::fmt;

/// Every 3DS relay game id starts with this, followed by the title id.
pub const GAME_PREFIX: &str = "3ds-";
/// High half of an application title id: the only titles with a save.
pub const APPLICATION_HIGH: u32 = 0x0004_0000;
/// High half of an update title: no save of its own, refused.
pub const UPDATE_HIGH: u32 = 0x0004_000e;
/// High half of a DLC title: no save of its own, refused.
pub const DLC_HIGH: u32 = 0x0004_008c;

/// Save-set prefix of the save data archive's files.
pub const SAVEDATA_PREFIX: &str = "savedata/";
/// Save-set prefix of extdata archives' files, followed by the id and `/`.
pub const EXTDATA_PREFIX: &str = "extdata/";
/// A 3DS game's manifest `include`, exactly; its `exclude` is empty.
pub const INCLUDE: [&str; 2] = ["savedata/**", "extdata/**"];

/// Extdata ids from here up are shared or system extdata (`0xF000000B` and the like): never
/// synced.
pub const SHARED_EXTDATA_FIRST: u64 = 0xF000_0000;

/// An emulator's SD card inside its user folder. Emulators use 32 zeros for both the
/// `<id0>/<id1>` folders a console names from `movable.sed`; titles are matched by title id,
/// never by those folder names.
pub const EMULATOR_SDMC: &str =
    "sdmc/Nintendo 3DS/00000000000000000000000000000000/00000000000000000000000000000000";
/// The save data archive's folder inside a title's `data/` folder on an emulator.
pub const SAVE_ARCHIVE: &str = "00000001";
/// Azahar's archive format info beside [`SAVE_ARCHIVE`]: local only, never in the set.
pub const SAVE_METADATA: &str = "00000001.metadata";
/// The folder of an emulator's extdata folder that the game's extdata archive opens.
pub const EXTDATA_USER: &str = "user";
/// The rest of an emulator's extdata folder: local only, never in the set.
pub const EXTDATA_LOCAL: [&str; 3] = ["metadata", "icon", "boss"];

/// Why a title id, extdata id, path or manifest is not part of the 3DS contract. The engine turns
/// it into `Error::ManifestInvalid` or `Error::StateInvalid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub type Result<T> = std::result::Result<T, Refused>;

fn refused<T>(message: impl Into<String>) -> Result<T> {
    Err(Refused(message.into()))
}

/// A 3DS application's title id. Only application titles (high half `00040000`) have a save;
/// updates, DLC and anything else are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TitleId(u64);

impl TitleId {
    pub fn new(id: u64) -> Result<TitleId> {
        match (id >> 32) as u32 {
            APPLICATION_HIGH => Ok(TitleId(id)),
            UPDATE_HIGH => refused(format!(
                "{id:016x} is an update title, which has no save; use its application's id"
            )),
            DLC_HIGH => refused(format!(
                "{id:016x} is a DLC title, which has no save; use its application's id"
            )),
            _ => refused(format!("{id:016x} is not a 3DS application title id")),
        }
    }

    /// 16 hex digits, either case (a console or emulator may print upper case).
    pub fn parse(text: &str) -> Result<TitleId> {
        if text.len() != 16 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return refused(format!("not a 3DS title id (16 hex digits): {text:?}"));
        }
        let id = u64::from_str_radix(text, 16).map_err(|_| Refused(format!("{text:?}")))?;
        TitleId::new(id)
    }

    /// The title of a relay game id: exactly `3ds-` and 16 lowercase hex digits.
    pub fn from_game_id(game: &str) -> Result<TitleId> {
        let Some(hex) = game.strip_prefix(GAME_PREFIX) else {
            return refused(format!("{game:?} is not a 3DS game id (3ds-<title id>)"));
        };
        let title = TitleId::parse(hex)?;
        if title.to_string() != hex {
            return refused(format!(
                "{game:?}: a 3DS game id writes its title id in lower case"
            ));
        }
        Ok(title)
    }

    pub fn value(self) -> u64 {
        self.0
    }

    pub fn high(self) -> u32 {
        (self.0 >> 32) as u32
    }

    pub fn low(self) -> u32 {
        self.0 as u32
    }

    /// The relay game id: `3ds-<title id>`.
    pub fn game_id(self) -> String {
        format!("{GAME_PREFIX}{self}")
    }

    /// The extdata id the title id gives: the low half without its variation byte
    /// (`low >> 8`), as Azahar's "Open extra data" and console save managers use. `None` when
    /// that is not a title's own id. A client that reads the exheader passes its ids instead.
    pub fn default_extdata(self) -> Option<ExtdataId> {
        ExtdataId::new(u64::from(self.low() >> 8)).ok()
    }
}

impl fmt::Display for TitleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// A title's own SD extdata id: not 0, at most 32 bits, below [`SHARED_EXTDATA_FIRST`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExtdataId(u32);

impl ExtdataId {
    pub fn new(id: u64) -> Result<ExtdataId> {
        if id == 0 {
            return refused("extdata id 0 is no title's extdata");
        }
        if id > u64::from(u32::MAX) {
            return refused(format!("extdata id {id:x} is over 32 bits"));
        }
        if id >= SHARED_EXTDATA_FIRST {
            return refused(format!(
                "extdata id {id:08x} is shared or system extdata, which is never synced"
            ));
        }
        Ok(ExtdataId(id as u32))
    }

    /// The id as a save-set path writes it: exactly 8 lowercase hex digits.
    pub fn parse_key(key: &str) -> Result<ExtdataId> {
        let ok = key.len() == 8
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !ok {
            return refused(format!("extdata id {key:?} is not 8 lowercase hex digits"));
        }
        ExtdataId::new(u64::from_str_radix(key, 16).map_err(|_| Refused(key.into()))?)
    }

    pub fn value(self) -> u32 {
        self.0
    }
}

impl fmt::Display for ExtdataId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}", self.0)
    }
}

/// Which of a title's archives a file is in. The console opens each through FS; a Checkpoint-
/// style backup holds one folder per archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Archive {
    SaveData,
    ExtData(ExtdataId),
}

/// One file of a title's save, by archive: `path` is relative to the archive's root (`a/b.bin`),
/// as the console's FS listing and a Checkpoint-style backup folder give it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArchiveFile {
    pub archive: Archive,
    pub path: String,
}

impl ArchiveFile {
    /// Checks `path` ([`check_archive_path`]).
    pub fn new(archive: Archive, path: &str) -> Result<ArchiveFile> {
        check_archive_path(path)?;
        Ok(ArchiveFile {
            archive,
            path: path.to_string(),
        })
    }

    /// The save-set path: `savedata/<path>` or `extdata/<id>/<path>`.
    pub fn set_path(&self) -> String {
        match self.archive {
            Archive::SaveData => format!("{SAVEDATA_PREFIX}{}", self.path),
            Archive::ExtData(id) => format!("{EXTDATA_PREFIX}{id}/{}", self.path),
        }
    }

    /// The path relative to an emulator's user folder (Azahar; the Citra family). Azahar names
    /// the extdata folder in upper case (`GetExtSaveDataPath`'s `{:08X}`).
    pub fn emulator_path(&self, title: TitleId) -> String {
        match self.archive {
            Archive::SaveData => format!(
                "{}/{SAVE_ARCHIVE}/{}",
                emulator_title_data_dir(title),
                self.path
            ),
            Archive::ExtData(id) => {
                format!("{}/{EXTDATA_USER}/{}", emulator_extdata_dir(id), self.path)
            }
        }
    }
}

/// A title's `data/` folder inside an emulator's user folder (no trailing slash): the save
/// archive is `<this>/00000001`, its metadata `<this>/00000001.metadata`.
pub fn emulator_title_data_dir(title: TitleId) -> String {
    format!(
        "{EMULATOR_SDMC}/title/{:08x}/{:08x}/data",
        title.high(),
        title.low()
    )
}

/// An extdata folder inside an emulator's user folder, named in upper case as Azahar names it
/// (no trailing slash): the game's archive is `<this>/user`.
pub fn emulator_extdata_dir(id: ExtdataId) -> String {
    format!("{EMULATOR_SDMC}/extdata/00000000/{:08X}", id.value())
}

/// A path inside an archive: relative, `/`-separated, printable ASCII only (spaces and
/// punctuation allowed, no control characters), no empty, `.` or `..` segment, no `\`, and no
/// save-relay reserved name (`card::is_reserved`).
pub fn check_archive_path(path: &str) -> Result<()> {
    if path.is_empty() {
        return refused("an empty path is no file");
    }
    if path.starts_with('/') {
        return refused(format!("{path:?} is absolute"));
    }
    if path.contains('\\') || path.contains('\0') {
        return refused(format!(
            "{:?} has a backslash or NUL",
            path.replace('\0', "?")
        ));
    }
    // The console's FS takes ASCII names (`3ds/src/ctr_fs/path.rs`); the contract keeps to
    // printable ASCII, spaces and punctuation included, so no side ever pushes a set the console
    // cannot write.
    if !path.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return refused(format!(
            "{path:?} has a name outside printable ASCII, which the console cannot write"
        ));
    }
    if path
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return refused(format!("{path:?} has an empty, . or .. segment"));
    }
    if card::is_reserved(path) {
        return refused(format!("{path:?} has a save-relay reserved name"));
    }
    Ok(())
}

/// A save-set path back to its archive file. Refuses anything outside `savedata/` and
/// `extdata/<own id>/`, an unsafe path, and a shared or malformed extdata id.
pub fn from_set_path(path: &str) -> Result<ArchiveFile> {
    if let Some(rest) = path.strip_prefix(SAVEDATA_PREFIX) {
        return ArchiveFile::new(Archive::SaveData, rest);
    }
    if let Some(rest) = path.strip_prefix(EXTDATA_PREFIX) {
        let Some((key, inner)) = rest.split_once('/') else {
            return refused(format!("{path:?} is not extdata/<id>/<file>"));
        };
        return ArchiveFile::new(Archive::ExtData(ExtdataId::parse_key(key)?), inner);
    }
    refused(format!(
        "{path:?} is not part of a 3DS save set (savedata/ or extdata/<id>/)"
    ))
}

/// A path relative to an emulator's user folder back to its archive file, for `title`.
/// Refuses another title's save, shared or malformed extdata, and the local-only archive
/// metadata (`00000001.metadata`; the extdata folder's `metadata`, `icon`, `boss/`).
pub fn from_emulator_path(title: TitleId, path: &str) -> Result<ArchiveFile> {
    let Some(rest) = path
        .strip_prefix(EMULATOR_SDMC)
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return refused(format!("{path:?} is not under the emulator's SD card"));
    };
    let title_data = format!("title/{:08x}/{:08x}/data/", title.high(), title.low());
    if let Some(data) = rest.strip_prefix(&title_data) {
        if data == SAVE_METADATA {
            return refused(format!(
                "{SAVE_METADATA} is this device's archive metadata, never in the save set"
            ));
        }
        return match data
            .strip_prefix(SAVE_ARCHIVE)
            .and_then(|r| r.strip_prefix('/'))
        {
            Some(inner) => ArchiveFile::new(Archive::SaveData, inner),
            None => refused(format!("{path:?} is not in {title}'s save archive")),
        };
    }
    if let Some(ext) = rest.strip_prefix("extdata/00000000/") {
        let Some((folder, inner)) = ext.split_once('/') else {
            return refused(format!("{path:?} is not a file in an extdata folder"));
        };
        // Azahar writes the folder in upper case and reads it in lower case elsewhere: match
        // without regard to case.
        let id = ExtdataId::parse_key(&folder.to_ascii_lowercase())?;
        let local = inner.split('/').next().unwrap_or("");
        if EXTDATA_LOCAL.contains(&local) {
            return refused(format!(
                "{local} is this device's extdata bookkeeping, never in the save set"
            ));
        }
        return match inner
            .strip_prefix(EXTDATA_USER)
            .and_then(|r| r.strip_prefix('/'))
        {
            Some(file) => ArchiveFile::new(Archive::ExtData(id), file),
            None => refused(format!("{path:?} is not in the extdata's user/ folder")),
        };
    }
    refused(format!("{path:?} is not {title}'s save data or extdata"))
}

/// Maps a save-set path to the emulator's path for `title`.
pub fn set_to_emulator(title: TitleId, set_path: &str) -> Result<String> {
    Ok(from_set_path(set_path)?.emulator_path(title))
}

/// Maps an emulator path for `title` to its save-set path.
pub fn emulator_to_set(title: TitleId, path: &str) -> Result<String> {
    Ok(from_emulator_path(title, path)?.set_path())
}

/// True for a game id in the 3DS namespace (`3ds-` and 16 hex digits), which must then pass
/// [`check_manifest`]. Other ids that start `3ds-` are ordinary games.
pub fn is_title_game(id: &str) -> bool {
    id.strip_prefix(GAME_PREFIX)
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The one manifest of a 3DS title: format 2 with `strict_scope`, `saves_from: "launcher"` (the
/// client stages the set in a folder it passes as `--saves-dir`), [`INCLUDE`], no `exclude`.
/// A blank `name` becomes the title id.
pub fn manifest(title: TitleId, name: &str) -> Manifest {
    Manifest {
        format: 2,
        id: title.game_id(),
        name: if name.trim().is_empty() {
            title.to_string()
        } else {
            name.to_string()
        },
        saves: BTreeMap::new(),
        saves_from: Some(SAVES_FROM_LAUNCHER.to_string()),
        include: INCLUDE.iter().map(|p| p.to_string()).collect(),
        exclude: Vec::new(),
        strict_scope: true,
    }
}

/// Checks a 3DS game's manifest against the contract: its id names an application title, it is
/// format 2 with `strict_scope`, `include` is [`INCLUDE`] (in any order), `exclude` is empty,
/// and it is `saves_from: "launcher"` with empty `saves`.
/// Each message starts with the field, as `Manifest::validate`'s do.
pub fn check_manifest(manifest: &Manifest) -> Result<TitleId> {
    let title = TitleId::from_game_id(&manifest.id).map_err(|r| Refused(format!("id: {r}")))?;
    if manifest.format != 2 || !manifest.strict_scope {
        return refused("format: a 3DS game is format 2 with strict_scope");
    }
    let mut include: Vec<&str> = manifest.include.iter().map(String::as_str).collect();
    include.sort_unstable();
    let mut wanted = INCLUDE;
    wanted.sort_unstable();
    if include != wanted {
        return refused("include: a 3DS game includes exactly savedata/** and extdata/**");
    }
    if !manifest.exclude.is_empty() {
        return refused("exclude: a 3DS game excludes nothing");
    }
    if manifest.saves_from.as_deref() != Some(SAVES_FROM_LAUNCHER) || !manifest.saves.is_empty() {
        return refused(
            "saves_from: a 3DS game's client stages the set and passes it (\"launcher\", saves {})",
        );
    }
    Ok(title)
}

/// Checks a 3DS save set: every path (reserved names aside, which no sync writes) maps to an
/// archive file, and a set with files has at least one `savedata/` file. Extdata ids are not
/// compared with this device's: the client does that, naming both ids.
pub fn check_set(set: &SaveSet) -> Result<()> {
    let (mut files, mut has_save) = (0, false);
    for file in set.files.iter().filter(|f| !card::is_reserved(&f.path)) {
        files += 1;
        if from_set_path(&file.path)?.archive == Archive::SaveData {
            has_save = true;
        }
    }
    if files > 0 && !has_save {
        return refused("a 3DS save set with extdata has no savedata/ file");
    }
    Ok(())
}
