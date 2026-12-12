//! The synthetic 3DS fixture generator (#394; the plan: `docs/3ds-testing.md`). From a seed it
//! builds one invented title's save ([`TitleSave`]: archive files of random bytes) and writes or
//! reads it in each layout of `docs/3ds-layouts.md`:
//!
//! - a Checkpoint-style console backup: `saves/0x<unique> <name>/<backup>/` and
//!   `extdata/0x<unique> <name>/<backup>/`, one folder per archive, no metadata;
//! - an emulator's user folder (Azahar, Citra, Lime3DS, the libretro core's folder):
//!   `sdmc/.../title/00040000/<low>/data/00000001/` with a synthetic 16-byte
//!   `00000001.metadata`, and `sdmc/.../extdata/00000000/<ID>/user/` beside synthetic
//!   `metadata`, `icon` and `boss/`;
//! - the save set the engine stages: `savedata/` and `extdata/<id>/`.
//!
//! Every path comes from `threeds::layout` (`ArchiveFile::path`, `emulator_path`, `set_path`).
//! Title ids are invented: unique ids `0xE00000` to `0xEFFFFF`, a range no real title uses
//! (`scripts/no_game_data.rs`). Bytes are random and never start like a 3DS or Switch format.
//! Nothing here is, or is read from, game data.
//!
//! [`azahar_pull`] and [`azahar_retry_pending`] are a small reference model of the emulator
//! side's pull rules (`docs/3ds-layouts.md`, "Pull"), so the host tests can drive whole
//! console-to-emulator trips. The fork's own code and tests are the authority for Azahar.
#![allow(dead_code)]

use save_relay::threeds::layout::{
    self, from_emulator_path, from_set_path, Archive, ArchiveFile, ExtdataId, Refused, TitleId,
    EXTDATA_USER, SAVE_ARCHIVE, SAVE_METADATA,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The invented unique-id range (the same as `scripts/no_game_data.rs`).
pub const INVENTED_UNIQUE_FIRST: u32 = 0x00E0_0000;
pub const INVENTED_UNIQUE_LAST: u32 = 0x00EF_FFFF;

/// Where a pull that found no extdata folder keeps the extdata until the game makes one
/// (Azahar-Universal #23), inside the title's `data/` folder.
pub const PENDING_EXTDATA: &str = "00000001.save-relay-extdata-pending";

/// Magic bytes the generator never starts a file with (at 0, 0x10 or 0x100).
const MAGICS: [&[u8; 4]; 11] = [
    b"SMDH", b"3DSX", b"FIRM", b"PFS0", b"NSO0", b"NRO0", b"NCSD", b"NCCH", b"DISA", b"DIFF",
    b"HEAD",
];

/// A small deterministic generator (SplitMix64): the same seed gives the same fixtures on every
/// machine, with no dependency.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x3d5_0000_5eed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number in `0..n` (`n` > 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    /// `len` random bytes that never start like a known game format.
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out: Vec<u8> = (0..len).map(|_| self.next_u64() as u8).collect();
        for offset in [0usize, 0x10, 0x100] {
            if let Some(window) = out.get_mut(offset..offset + 4) {
                if MAGICS.iter().any(|m| window == &m[..]) {
                    window[0] ^= 0x80;
                }
            }
        }
        out
    }
}

/// An invented application title id: high `00040000`, a unique id in the invented range,
/// variation `00`.
pub fn invented_title(rng: &mut Rng) -> TitleId {
    let span = u64::from(INVENTED_UNIQUE_LAST - INVENTED_UNIQUE_FIRST + 1);
    let unique = INVENTED_UNIQUE_FIRST + rng.below(span) as u32;
    TitleId::new((u64::from(layout::APPLICATION_HIGH) << 32) | u64::from(unique << 8))
        .expect("an application title id")
}

/// Which extdata a generated title has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extdata {
    None,
    /// The title's default id (`low >> 8`), as most titles and Checkpoint use.
    Default,
    /// Ids an exheader would list (Azahar-Universal #4); each gets its own folder.
    Ids(Vec<u32>),
}

/// One title's save, by archive file: what every layout holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleSave {
    pub title: TitleId,
    /// A made-up display name, used in Checkpoint folder names.
    pub name: String,
    pub files: BTreeMap<ArchiveFile, Vec<u8>>,
}

/// Printable ASCII names, spaces and punctuation included, as the contract allows.
const NAMES: [&str; 8] = [
    "main",
    "slot 1.bin",
    "profile.dat",
    "sys/options",
    "folder/sub/deep.bin",
    "My Save (2) [b].sav",
    "data_00",
    "x",
];

impl TitleSave {
    /// A title with the default extdata half the time.
    pub fn generate(seed: u64) -> TitleSave {
        let extdata = if seed.is_multiple_of(2) {
            Extdata::Default
        } else {
            Extdata::None
        };
        TitleSave::generate_with(seed, extdata)
    }

    /// An invented title from `seed`: `main` and up to three more save files (0 to 4 KiB of
    /// random bytes, some in folders), and one to three files in each extdata archive.
    pub fn generate_with(seed: u64, extdata: Extdata) -> TitleSave {
        let mut rng = Rng::new(seed);
        let title = invented_title(&mut rng);
        let mut save = TitleSave {
            title,
            name: format!("Invented {seed}"),
            files: BTreeMap::new(),
        };
        let mut add = |rng: &mut Rng, archive: Archive, path: &str| {
            let len = rng.below(4097) as usize;
            let file = ArchiveFile::new(archive, path).expect("generated paths are valid");
            save.files.insert(file, rng.bytes(len));
        };
        add(&mut rng, Archive::SaveData, "main");
        for _ in 0..rng.below(4) {
            let name = NAMES[1 + rng.below(NAMES.len() as u64 - 1) as usize];
            add(&mut rng, Archive::SaveData, name);
        }
        let ids: Vec<ExtdataId> = match extdata {
            Extdata::None => Vec::new(),
            Extdata::Default => vec![title.default_extdata().expect("invented ids have one")],
            Extdata::Ids(ids) => ids
                .into_iter()
                .map(|id| ExtdataId::new(u64::from(id)).expect("an own extdata id"))
                .collect(),
        };
        for id in ids {
            for _ in 0..1 + rng.below(3) {
                let name = NAMES[rng.below(NAMES.len() as u64) as usize];
                add(&mut rng, Archive::ExtData(id), name);
            }
        }
        save
    }

    /// A copy changed as a later play would change it: `main` rewritten, sometimes a file added.
    pub fn played(&self, seed: u64) -> TitleSave {
        let mut rng = Rng::new(seed);
        let mut next = self.clone();
        let main = ArchiveFile::new(Archive::SaveData, "main").unwrap();
        let len = 1 + rng.below(4096) as usize;
        next.files.insert(main, rng.bytes(len));
        if rng.below(2) == 0 {
            let file = ArchiveFile::new(Archive::SaveData, &format!("added {seed}.bin")).unwrap();
            next.files.insert(file, rng.bytes(64));
        }
        next
    }

    /// The extdata ids this save carries, sorted.
    pub fn extdata_ids(&self) -> Vec<ExtdataId> {
        let mut ids: Vec<ExtdataId> = self
            .files
            .keys()
            .filter_map(|f| match f.archive {
                Archive::ExtData(id) => Some(id),
                Archive::SaveData => None,
            })
            .collect();
        ids.dedup();
        ids
    }

    /// The save-set paths, sorted as `scan` sorts them.
    pub fn set_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self.files.keys().map(ArchiveFile::set_path).collect();
        paths.sort();
        paths
    }

    /// Only the files of `archive`.
    pub fn archive(&self, archive: Archive) -> BTreeMap<String, Vec<u8>> {
        self.files
            .iter()
            .filter(|(f, _)| f.archive == archive)
            .map(|(f, b)| (f.path.clone(), b.clone()))
            .collect()
    }

    // ---- the save set (the folder the engine is handed as the saves folder) ----

    pub fn write_set(&self, staging: &Path) {
        for (file, bytes) in &self.files {
            write(&staging.join(file.set_path()), bytes);
        }
    }

    /// Reads a staged save set; refuses any path outside the contract.
    pub fn read_set(staging: &Path, title: TitleId, name: &str) -> Result<TitleSave, Refused> {
        let mut files = BTreeMap::new();
        for rel in walk(staging) {
            files.insert(from_set_path(&rel)?, fs::read(staging.join(&rel)).unwrap());
        }
        Ok(TitleSave {
            title,
            name: name.to_string(),
            files,
        })
    }

    // ---- a Checkpoint-style console backup ----

    /// `saves/0x<unique, 5+ hex> <name>/<backup>/<path>` for the save archive and
    /// `extdata/0x<unique> <name>/<backup>/<path>` for the default extdata. Checkpoint keeps one
    /// extdata archive per title, so a save with any other extdata id is refused.
    pub fn write_checkpoint(&self, root: &Path, backup: &str) -> Result<(), Refused> {
        let default = self.title.default_extdata();
        if let Some(other) = self
            .extdata_ids()
            .into_iter()
            .find(|id| Some(*id) != default)
        {
            return Err(Refused(format!(
                "a Checkpoint-style backup holds only the default extdata, not {other}"
            )));
        }
        let folder = checkpoint_folder(self.title, &self.name);
        for (file, bytes) in &self.files {
            let kind = match file.archive {
                Archive::SaveData => "saves",
                Archive::ExtData(_) => "extdata",
            };
            write(
                &root.join(kind).join(&folder).join(backup).join(&file.path),
                bytes,
            );
        }
        Ok(())
    }

    /// Reads one backup of `title` back into archive files.
    pub fn read_checkpoint(
        root: &Path,
        title: TitleId,
        name: &str,
        backup: &str,
    ) -> Result<TitleSave, Refused> {
        let folder = checkpoint_folder(title, name);
        let mut files = BTreeMap::new();
        for (kind, archive) in [
            ("saves", Some(Archive::SaveData)),
            ("extdata", title.default_extdata().map(Archive::ExtData)),
        ] {
            let dir = root.join(kind).join(&folder).join(backup);
            let found = walk(&dir);
            let Some(archive) = archive else {
                if found.is_empty() {
                    continue;
                }
                return Err(Refused(format!("{title} has extdata but no extdata id")));
            };
            for rel in found {
                files.insert(
                    ArchiveFile::new(archive, &rel)?,
                    fs::read(dir.join(&rel)).unwrap(),
                );
            }
        }
        Ok(TitleSave {
            title,
            name: name.to_string(),
            files,
        })
    }

    // ---- an emulator's user folder ----

    /// Writes the files where Azahar keeps them, with the device's own archive metadata
    /// beside them: a synthetic 16-byte `00000001.metadata`, and each extdata folder's
    /// `metadata`, `icon` and `boss/` (random bytes). Existing metadata is left as it is.
    pub fn write_emulator(&self, user: &Path) {
        for (file, bytes) in &self.files {
            write(&user.join(file.emulator_path(self.title)), bytes);
        }
        let mut rng = Rng::new(self.title.value());
        let data = title_data_dir(user, self.title);
        let meta = data.join(SAVE_METADATA);
        if !meta.exists() {
            write(
                &meta,
                &synthetic_format_info(&self.archive(Archive::SaveData)),
            );
        }
        for id in self.extdata_ids() {
            let folder = extdata_dir(user, id);
            for (name, len) in [("metadata", 16), ("icon", 256), ("boss/feed 0", 48)] {
                let path = folder.join(name);
                if !path.exists() {
                    write(&path, &rng.bytes(len));
                }
            }
        }
    }

    /// Reads `title`'s save from an emulator's user folder, with the extdata ids this device
    /// expects for it (`extdata`). Every file under the SD card that is not part of the save
    /// (another title's save or extdata, this title's archive metadata, a pending copy) is
    /// returned in the second list, relative to `user`, with why. An extdata folder names no
    /// title, so `from_emulator_path` maps any own extdata id: the expected ids decide.
    pub fn read_emulator(
        user: &Path,
        title: TitleId,
        name: &str,
        extdata: &[ExtdataId],
    ) -> (TitleSave, Vec<(String, String)>) {
        let mut files = BTreeMap::new();
        let mut left_out = Vec::new();
        for rel in walk(user) {
            match from_emulator_path(title, &rel) {
                Ok(ArchiveFile {
                    archive: Archive::ExtData(id),
                    ..
                }) if !extdata.contains(&id) => {
                    left_out.push((rel, format!("extdata {id} is not {title}'s here")));
                }
                Ok(file) => {
                    files.insert(file, fs::read(user.join(&rel)).unwrap());
                }
                Err(why) => left_out.push((rel, why.0)),
            }
        }
        let save = TitleSave {
            title,
            name: name.to_string(),
            files,
        };
        (save, left_out)
    }
}

/// Checkpoint's title folder: `0x<unique id, at least 5 upper-case hex> <name>`.
pub fn checkpoint_folder(title: TitleId, name: &str) -> String {
    format!("0x{:05X} {name}", title.low() >> 8)
}

/// `<user>/sdmc/.../title/00040000/<low>/data`.
pub fn title_data_dir(user: &Path, title: TitleId) -> PathBuf {
    user.join(layout::emulator_title_data_dir(title))
}

/// `<user>/sdmc/.../extdata/00000000/<ID, upper case>`, as Azahar's extdata archive names it.
pub fn extdata_dir(user: &Path, id: ExtdataId) -> PathBuf {
    user.join(layout::emulator_extdata_dir(id))
}

/// A synthetic archive format info (16 bytes, little endian): total size, folder count, file
/// count, a duplicate-data flag and padding. The shape of Azahar's `ArchiveFormatInfo`; the
/// values describe the synthetic files, nothing else.
pub fn synthetic_format_info(files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let total: usize = files.values().map(Vec::len).sum();
    let folders = files.keys().filter(|p| p.contains('/')).count();
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(folders as u32).to_le_bytes());
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out
}

/// The reference model of an emulator-side pull (`docs/3ds-layouts.md`, "Pull", Azahar):
/// everything is checked before a byte is written. Refused: a path outside the contract,
/// extdata without a save, an extdata id this device does not expect (naming both), no
/// `00000001.metadata` ("start the game once"), an extdata folder without its `metadata`.
/// Then `data/00000001/` and each present extdata folder's `user/` are replaced whole, the
/// metadata is kept, and extdata with no folder waits in [`PENDING_EXTDATA`]. Returns the ids
/// left waiting. A waiting copy for an id whose folder now exists is deleted, not kept.
pub fn azahar_pull(
    staging: &Path,
    user: &Path,
    title: TitleId,
    expected: &[ExtdataId],
) -> Result<Vec<ExtdataId>, Refused> {
    let set = TitleSave::read_set(staging, title, "")?;
    let ids = set.extdata_ids();
    if !set.files.is_empty() && set.archive(Archive::SaveData).is_empty() {
        return Err(Refused(
            "a 3DS save set with extdata has no savedata/ file".into(),
        ));
    }
    for id in &ids {
        if !expected.contains(id) {
            let wanted: Vec<String> = expected.iter().map(ToString::to_string).collect();
            return Err(Refused(format!(
                "the save set's extdata {id} is not this device's ({})",
                wanted.join(", ")
            )));
        }
    }
    let data = title_data_dir(user, title);
    if !data.join(SAVE_METADATA).is_file() {
        return Err(Refused(format!(
            "{title} has no {SAVE_METADATA} here: start the game once"
        )));
    }
    for id in &ids {
        let folder = extdata_dir(user, *id);
        if folder.exists() && !folder.join("metadata").is_file() {
            return Err(Refused(format!(
                "extdata {id} has a folder without its metadata: start the game once"
            )));
        }
    }
    replace_dir(&data.join(SAVE_ARCHIVE), &set.archive(Archive::SaveData));
    let mut pending = Vec::new();
    for id in ids {
        let files = set.archive(Archive::ExtData(id));
        let folder = extdata_dir(user, id);
        if folder.exists() {
            replace_dir(&folder.join(EXTDATA_USER), &files);
            // The folder is there now: an older waiting copy is stale and must not land later.
            let _ = fs::remove_dir_all(data.join(PENDING_EXTDATA).join(id.to_string()));
        } else {
            replace_dir(&data.join(PENDING_EXTDATA).join(id.to_string()), &files);
            pending.push(id);
        }
    }
    // Nothing waits any more: drop the empty folder (fails harmlessly when something still does).
    let _ = fs::remove_dir(data.join(PENDING_EXTDATA));
    Ok(pending)
}

/// Moves each waiting extdata copy into its folder once the game has made the folder with its
/// `metadata`. Returns the ids still waiting.
pub fn azahar_retry_pending(user: &Path, title: TitleId) -> Vec<ExtdataId> {
    let root = title_data_dir(user, title).join(PENDING_EXTDATA);
    let mut waiting = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return waiting;
    };
    let mut keys: Vec<String> = entries
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    keys.sort();
    for key in keys {
        let id = ExtdataId::parse_key(&key).expect("pending folders are written by azahar_pull");
        let folder = extdata_dir(user, id);
        if folder.join("metadata").is_file() {
            let files: BTreeMap<String, Vec<u8>> = walk(&root.join(&key))
                .into_iter()
                .map(|rel| {
                    let bytes = fs::read(root.join(&key).join(&rel)).unwrap();
                    (rel, bytes)
                })
                .collect();
            replace_dir(&folder.join(EXTDATA_USER), &files);
            fs::remove_dir_all(root.join(&key)).unwrap();
        } else {
            waiting.push(id);
        }
    }
    if waiting.is_empty() {
        let _ = fs::remove_dir(&root);
    }
    waiting
}

/// Replaces `dir`'s contents with `files`.
fn replace_dir(dir: &Path, files: &BTreeMap<String, Vec<u8>>) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    for (rel, bytes) in files {
        write(&dir.join(rel), bytes);
    }
}

pub fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

/// Every file under `dir`, relative and `/`-separated, sorted; empty when `dir` is missing.
pub fn walk(dir: &Path) -> Vec<String> {
    fn go(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                go(base, &path, out);
            } else {
                let rel: Vec<String> = path
                    .strip_prefix(base)
                    .unwrap()
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                out.push(rel.join("/"));
            }
        }
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out);
    out.sort();
    out
}

struct ThreadScratch(std::cell::RefCell<Vec<PathBuf>>);

impl Drop for ThreadScratch {
    fn drop(&mut self) {
        for dir in self.0.borrow_mut().drain(..) {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

thread_local! {
    static THREAD_SCRATCH: ThreadScratch =
        const { ThreadScratch(std::cell::RefCell::new(Vec::new())) };
}

static NEXT_SCRATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A fresh, empty scratch folder for one test, removed when the test thread exits.
pub fn scratch(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "save-relay-3ds-{test}-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    THREAD_SCRATCH.with(|s| s.0.borrow_mut().push(dir.clone()));
    dir
}
