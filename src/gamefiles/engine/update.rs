//! Updates over an earlier install (docs/assets.md "Updates over an earlier install", #353).
//!
//! The idea comes from ACNH-Universal's `bundle::install` and `recover_install` (MIT, same
//! owner): the player's data is in exactly one place at every moment, the state on disk tells
//! which step a kill interrupted, and the next call finishes or undoes it. The game folder here
//! is the caller's and also holds the player's own paths, so the swap is per file under a
//! durable journal instead of a rename of the whole folder.
//!
//! State folder names added by this module:
//!
//! ```text
//! installed.json   the ownership record: the manifest a complete run installed, every file's
//!                  path, size and SHA-256
//! placed.jsonl     the same for a first install that has not completed: one line for the game
//!                  and folder, then one per file, synced before that file moves into place
//! update.json      the journal of an update being committed (absent otherwise)
//! old/<id>         a replaced or retired file between its move out and the end of the commit
//! safety/<stamp>/  verified copies of the protected folders in the game folder, taken before a
//!                  commit (#496); the newest 10 are kept, and `cleanup` leaves them
//! update.aside.<n>.json, kept/<n>/
//!                  the journal and `old/` of an update whose game folder is gone, on their
//!                  way to `kept/<n>/` and there: never deleted by the library, and read as
//!                  proof of what the installer placed when that game folder comes back
//! ```

use super::*;

pub(super) const RECORD: &str = "installed.json";
pub(super) const JOURNAL: &str = "update.json";
pub(super) const OLD: &str = "old";
pub(super) const PLACED: &str = "placed.jsonl";
pub(super) const KEPT: &str = "kept";
pub(super) const SAFETY: &str = "safety";

/// The safety copy an update took before it moved anything (#496), kept in its journal.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Safety {
    /// The copy's folder under `state/safety/`.
    copy: String,
    /// Each copied folder and the regular files it held then.
    folders: Vec<Counted>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Counted {
    path: String,
    files: u64,
}

/// The regular files below `folder`; none when it is not a folder any more.
fn files_in(folder: &Path) -> Result<u64> {
    match std::fs::symlink_metadata(folder) {
        Ok(meta) if meta.is_dir() => crate::safety::count_files(folder),
        Ok(_) => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(io("cannot read", folder, e)),
    }
}

impl Safety {
    /// Copy the `protected` folders that lie inside `dest` (the only ones an update can reach;
    /// the list also holds other games' saves and this program's own folders) into
    /// `state/safety/`, then keep the newest copies. `None` when none of them holds a file.
    pub(super) fn take(state: &Path, dest: &Path, protected: &[PathBuf]) -> Result<Option<Safety>> {
        let dest = fsx::resolve_lenient(dest).map_err(|e| io("cannot resolve", dest, e))?;
        let depth = dest.components().count();
        let mut folders: Vec<PathBuf> = Vec::new();
        let mut counted = Vec::new();
        for saves in protected {
            let saves = fsx::resolve_lenient(saves).unwrap_or_else(|_| saves.clone());
            if !within(&saves, &dest)
                || saves.components().count() == depth
                || folders.contains(&saves)
            {
                continue;
            }
            let files = files_in(&saves)?;
            if files == 0 {
                continue;
            }
            // The journal holds text: a folder whose name is not is copied and not recounted,
            // since no path written there would find it again.
            if let Some(path) = saves.to_str() {
                counted.push(Counted {
                    path: path.to_string(),
                    files,
                });
            }
            folders.push(saves);
        }
        if folders.is_empty() {
            return Ok(None);
        }
        let root = state.join(SAFETY);
        let copy = crate::safety::copy_all_verified(&folders, &root, crate::stamp::now())?;
        fsx::sync_folder(state);
        // Best effort: a copy too many is no reason to stop the update.
        let _ =
            crate::safety::prune_keeping(&root, crate::safety::GAMEFILES_SAFETY_KEEP, Some(&copy));
        Ok(Some(Safety {
            copy: copy.to_string_lossy().into_owned(),
            folders: counted,
        }))
    }

    /// Refuse an outcome that left a folder with fewer files than before the commit.
    fn recount(&self) -> Result<()> {
        for folder in &self.folders {
            let now = files_in(Path::new(&folder.path))?;
            if now < folder.files {
                return Err(Error::Io(format!(
                    "{} has fewer files than before the update ({now}, was {})",
                    folder.path, folder.files
                )));
            }
        }
        Ok(())
    }

    /// Whether none of the counted folders is there at all, not even empty.
    fn all_missing(&self) -> bool {
        self.folders.iter().all(|folder| {
            std::fs::symlink_metadata(&folder.path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
    }
}

/// `error` with the safety copy to restore from named at its end; the variant stays.
pub(super) fn name_copy(safety: Option<&Safety>, error: Error) -> Error {
    let Some(safety) = safety else {
        return error;
    };
    let suffix = format!("; restore {}", safety.copy);
    // Once: a recovery passes its errors through here at two levels.
    let name = |text: String| {
        if text.ends_with(&suffix) {
            text
        } else {
            text + &suffix
        }
    };
    match error {
        Error::Io(text) => Error::Io(name(text)),
        Error::DestinationConflict(text) => Error::DestinationConflict(name(text)),
        Error::StorageFull(text) => Error::StorageFull(name(text)),
        other => other,
    }
}

/// The journal's name while it is on its way to `kept/<n>/`.
fn aside_name(n: u32) -> String {
    format!("update.aside.{n}.json")
}

/// The `n` in an `aside_name`.
pub(super) fn aside_number(name: &str) -> Option<u32> {
    let n = name
        .strip_prefix("update.aside.")?
        .strip_suffix(".json")?
        .parse()
        .ok()?;
    (aside_name(n) == name).then_some(n)
}

/// The record and the journal list every file of a manifest: bounded like one, with room for
/// the JSON around each path.
const LIST_MAX: usize = 4 * MANIFEST_MAX_BYTES;

/// A file's size and SHA-256.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Sig {
    pub size: u64,
    pub sha256: String,
}

impl Sig {
    pub(super) fn of(entry: &Entry) -> Sig {
        Sig {
            size: entry.size,
            sha256: entry.sha256.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Owned {
    pub path: String,
    #[serde(flatten)]
    pub sig: Sig,
}

/// `installed.json`: what a complete run put in the game folder.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Record {
    version: u32,
    app_id: String,
    /// The canonical game folder, as in `session.json`.
    dest: String,
    pub manifest_sha256: String,
    pub files: Vec<Owned>,
    /// Set when the install is kept read-only (#497): the protected folders inside the game
    /// folder, which stay writable. A recovery has no `Options`, so they are recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<Vec<String>>,
}

impl Record {
    pub(super) fn of(app_id: &str, dest: &str, manifest: &Manifest) -> Record {
        Record {
            version: 1,
            app_id: app_id.to_string(),
            dest: dest.to_string(),
            manifest_sha256: manifest.digest.clone(),
            files: manifest
                .files
                .iter()
                .map(|e| Owned {
                    path: e.path.clone(),
                    sig: Sig::of(e),
                })
                .collect(),
            read_only: None,
        }
    }

    pub(super) fn lookup(&self, case_insensitive: bool) -> OwnedLookup<'_> {
        OwnedLookup::new(self, case_insensitive)
    }
}

/// Ownership lookup against an earlier install's record: exact path first, and on a
/// case-insensitive volume an alternate spelling only when `same_entry` proves the volume treats
/// the two paths as the same filesystem entry.
pub(super) struct OwnedLookup<'a> {
    exact: HashMap<&'a str, &'a Owned>,
    folded: HashMap<String, Vec<&'a Owned>>,
}

impl<'a> OwnedLookup<'a> {
    fn new(record: &'a Record, case_insensitive: bool) -> Self {
        let exact = record.files.iter().map(|f| (f.path.as_str(), f)).collect();
        let mut folded: HashMap<String, Vec<&'a Owned>> = HashMap::new();
        if case_insensitive {
            for f in &record.files {
                folded
                    .entry(manifest::fold_path(&f.path))
                    .or_default()
                    .push(f);
            }
        }
        Self { exact, folded }
    }

    pub(super) fn get(&self, dest: Option<&Dir>, path: &str) -> Result<Option<&'a Owned>> {
        if let Some(&owned) = self.exact.get(path) {
            return Ok(Some(owned));
        }
        let Some(dest) = dest else {
            return Ok(None);
        };
        if let Some(candidates) = self.folded.get(&manifest::fold_path(path)) {
            for &candidate in candidates {
                if same_entry(dest, &candidate.path, path)? {
                    return Ok(Some(candidate));
                }
            }
        }
        Ok(None)
    }
}

/// Whether `a` and `b` refer to the exact same existing filesystem entry under `dest` (same path,
/// or component-by-component filesystem aliases such as case-only spellings on NTFS or
/// normalization aliases on APFS). Two distinct directory entries—even if they share
/// `manifest::fold_path` (like fullwidth `Ｆoo.bin` and ASCII `Foo.bin` on NTFS) or are hard
/// links to the same inode—return `false`.
pub(super) fn same_entry(dest: &Dir, a: &str, b: &str) -> Result<bool> {
    if a == b {
        return Ok(!matches!(probe(dest, a)?, Found::Missing));
    }
    let segs_a: Vec<&str> = a.split('/').collect();
    let segs_b: Vec<&str> = b.split('/').collect();
    if segs_a.len() != segs_b.len() {
        return Ok(false);
    }
    let mut current = dest
        .try_clone()
        .map_err(|e| Error::Io(format!("cannot open the game folder: {e}")))?;
    let last = segs_a.len() - 1;
    for (i, (&sa, &sb)) in segs_a.iter().zip(segs_b.iter()).enumerate() {
        if sa != sb {
            if manifest::fold_segment(sa) != manifest::fold_segment(sb) {
                return Ok(false);
            }
            let Some(id_a) = current
                .file_id(sa)
                .map_err(|e| io_in("cannot read", a, e))?
            else {
                return Ok(false);
            };
            let Some(id_b) = current
                .file_id(sb)
                .map_err(|e| io_in("cannot read", b, e))?
            else {
                return Ok(false);
            };
            if id_a != id_b {
                return Ok(false);
            }
            // Two separate directory entries in the same folder (e.g. a hard link between
            // distinct names) are not aliases of one directory entry.
            let names = current.names().map_err(|e| io_in("cannot list", a, e))?;
            if names.iter().any(|n| n == sa) && names.iter().any(|n| n == sb) {
                return Ok(false);
            }
        }
        if i < last {
            match current.sub(sa, false) {
                Ok(next) => current = next,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) if is_not_plain(&e) => return Ok(false),
                Err(e) => return Err(io_in("cannot read", a, e)),
            }
        } else if sa == sb
            && current
                .file_id(sa)
                .map_err(|e| io_in("cannot read", a, e))?
                .is_none()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `path` sits strictly beneath the folder `dir` on `dest` (exact prefix, or a real
/// filesystem alias of `dir` on a case-insensitive volume).
pub(super) fn path_under(
    dest: &Dir,
    path: &str,
    dir: &str,
    case_insensitive: bool,
) -> Result<bool> {
    if path
        .strip_prefix(dir)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        return Ok(true);
    }
    if !case_insensitive {
        return Ok(false);
    }
    let dir_depth = dir.split('/').count();
    let path_segs: Vec<&str> = path.split('/').collect();
    if path_segs.len() <= dir_depth {
        return Ok(false);
    }
    let prefix = path_segs[..dir_depth].join("/");
    same_entry(dest, dir, &prefix)
}

/// Detect at run time whether the volume holding `state` treats names that differ only in letter
/// case as the same file, by probing a lowercase file the engine keeps there under its uppercase
/// spelling.
pub(super) fn is_case_insensitive(state: &Dir) -> bool {
    for (lower, upper) in [
        (MARKER, ".SAVE-RELAY-STATE"),
        (RECORD, "INSTALLED.JSON"),
        (JOURNAL, "UPDATE.JSON"),
    ] {
        if state.stat(lower).ok().flatten().is_some() {
            if state.stat(upper).ok().flatten().is_none() {
                return false;
            }
            // On a case-sensitive volume both spellings could exist as separate entries;
            // `names()` reports the real on-disk directory entries.
            let names = state.names().unwrap_or_default();
            let both = names.iter().any(|n| n == lower) && names.iter().any(|n| n == upper);
            return !both;
        }
    }
    false
}

/// The leaf entry's real on-disk name inside `rel`'s parent folder, if `rel` itself exists. On a
/// case-insensitive volume, `rel = "foo.bin"` returns `Some("Foo.bin")` when `Foo.bin` is the
/// same filesystem entry (`file_id` matches); names that merely share the stricter manifest fold
/// (such as fullwidth `Ｆoo.bin` on NTFS) are distinct and never returned.
pub(super) fn actual_leaf(dest: &Dir, rel: &str) -> Result<Option<String>> {
    let Some((parent, leaf)) = existing_parent(dest, rel) else {
        return Ok(None);
    };
    let Some(target_id) = parent
        .file_id(leaf)
        .map_err(|e| io_in("cannot read", rel, e))?
    else {
        return Ok(None);
    };
    let names = parent.names().map_err(|e| io_in("cannot list", rel, e))?;
    if let Some(exact) = names.iter().find(|n| n.as_str() == leaf) {
        return Ok(Some(exact.clone()));
    }
    let target = manifest::fold_segment(leaf);
    for name in names {
        if manifest::fold_segment(&name) == target
            && parent
                .file_id(&name)
                .map_err(|e| io_in("cannot read", rel, e))?
                == Some(target_id)
        {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Whether `rel`'s parent folder holds an entry with `rel`'s exact leaf spelling.
fn exact_leaf_present(dest: &Dir, rel: &str) -> Result<bool> {
    Ok(actual_leaf(dest, rel)?.as_deref() == Some(segments(rel).1))
}

/// The record for this game and this game folder, if a complete run wrote one.
pub(super) fn read_record(state: &Dir, app_id: &str, dest: &str) -> Option<Record> {
    let bytes = state.read_small(RECORD, LIST_MAX).ok()??;
    serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|r| r.version == 1 && r.app_id == app_id && r.dest == dest)
}

/// The first line of `placed.jsonl`: whose files the lines after it name.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct PlacedFor {
    app_id: String,
    dest: String,
}

/// What an unfinished first install of this game placed in this folder, as a record with no
/// manifest digest. A line a kill tore is skipped: its file never moved.
fn read_placed(state: &Dir, app_id: &str, dest: &str) -> Result<Option<Record>> {
    let Some(bytes) = state
        .read_small(PLACED, LIST_MAX)
        .map_err(|e| io_in("cannot read", PLACED, e))?
    else {
        return Ok(None);
    };
    let mut lines = bytes.split(|b| *b == b'\n');
    let ours = lines
        .next()
        .and_then(|line| serde_json::from_slice::<PlacedFor>(line).ok())
        .is_some_and(|head| head.app_id == app_id && head.dest == dest);
    if !ours {
        return Ok(None);
    }
    let files: HashMap<String, Owned> = lines
        .filter_map(|line| serde_json::from_slice::<Owned>(line).ok())
        .map(|file| (file.path.clone(), file))
        .collect();
    Ok(Some(Record {
        version: 1,
        app_id: app_id.to_string(),
        dest: dest.to_string(),
        manifest_sha256: String::new(),
        files: files.into_values().collect(),
        read_only: None,
    }))
}

/// Open `placed.jsonl` to add to it, starting it over when it is another game's or folder's.
pub(super) fn open_placed(state: &Dir, app_id: &str, dest: &str) -> Result<File> {
    let write = |e| io_in("cannot write", PLACED, e);
    if read_placed(state, app_id, dest)?.is_none() {
        let head = PlacedFor {
            app_id: app_id.to_string(),
            dest: dest.to_string(),
        };
        write_json(state, PLACED, &head)?;
    }
    let mut file = state.open_rw(PLACED, false).map_err(write)?;
    file.seek(SeekFrom::End(0)).map_err(write)?;
    Ok(file)
}

/// Note, durably, that `entry` is about to be placed. Each line starts on its own, so one a
/// kill tore does not take the next with it.
pub(super) fn note_placed(mut log: &File, entry: &Entry) -> Result<()> {
    let line = serde_json::to_vec(&Owned {
        path: entry.path.clone(),
        sig: Sig::of(entry),
    })
    .map_err(|e| Error::Io(e.to_string()))?;
    log.write_all(&[b"\n", line.as_slice()].concat())
        .and_then(|_| log.sync_data())
        .map_err(|e| io_in("cannot write", PLACED, e))
}

/// The complete record has taken over.
pub(super) fn forget_placed(state: &Dir) -> Result<()> {
    state
        .remove(PLACED)
        .and_then(|_| state.sync())
        .map_err(|e| io_in("cannot remove", PLACED, e))
}

/// The earlier install a run of `manifest` updates over, if it is an update: the complete
/// record when it names another manifest; with none, what an unfinished first install placed,
/// when this manifest does not name every one of those files with the same bytes. Files that
/// came back with a game folder that was away (`returned`) count as recorded too, and make a
/// run an update even when the record names this very manifest.
///
/// `hash` is false for a plan, which judges files by size alone.
pub(super) fn earlier_install(
    state: &Dir,
    dest: Option<&Dir>,
    dest_id: &str,
    manifest: &Manifest,
    case_insensitive: bool,
    hash: bool,
) -> Result<Option<Record>> {
    let complete = read_record(state, &manifest.app_id, dest_id);
    let is_complete = complete.is_some();
    let mut base = match complete {
        Some(record) => Some(record),
        None => read_placed(state, &manifest.app_id, dest_id)?,
    };
    if let Some(dest) = dest {
        let proof = kept_files(state, &manifest.app_id, dest_id);
        if !proof.is_empty() {
            let mut record = base.clone().unwrap_or(Record {
                version: 1,
                app_id: manifest.app_id.clone(),
                dest: dest_id.to_string(),
                manifest_sha256: String::new(),
                files: Vec::new(),
                read_only: None,
            });
            if add_returned(
                &mut record,
                dest,
                &proof,
                manifest,
                case_insensitive,
                hash,
                is_complete,
            )? {
                if record.manifest_sha256 == manifest.digest {
                    // The folder does not hold this manifest, whatever the record says.
                    record.manifest_sha256.clear();
                }
                base = Some(record);
            }
        }
    }
    if is_complete {
        return Ok(base.filter(|r| r.manifest_sha256 != manifest.digest));
    }
    let wanted: HashMap<&str, Sig> = manifest
        .files
        .iter()
        .map(|e| (e.path.as_str(), Sig::of(e)))
        .collect();
    Ok(base.filter(|r| {
        r.files
            .iter()
            .any(|f| wanted.get(f.path.as_str()) != Some(&f.sig))
    }))
}

/// Every file the journals in `kept/` prove the installer placed in this game folder, before or
/// after the update each one describes. A person may change anything in `kept/`, so what cannot
/// be read there proves nothing and is no error.
fn kept_files(state: &Dir, app_id: &str, dest: &str) -> HashMap<String, Vec<Sig>> {
    let mut proof: HashMap<String, Vec<Sig>> = HashMap::new();
    let Ok(kept) = state.sub(KEPT, false) else {
        return proof;
    };
    for name in kept.names().unwrap_or_default() {
        if name.parse::<u32>().is_err() {
            continue;
        }
        let Some(journal) = kept
            .sub(&name, false)
            .and_then(|slot| slot.read_small(JOURNAL, LIST_MAX))
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Journal>(&bytes).ok())
            .filter(|j| j.version == 1 && j.app_id == app_id && j.to.dest == dest)
        else {
            continue;
        };
        let mut add = |path: &str, sig: &Sig| {
            let sigs = proof.entry(path.to_string()).or_default();
            if !sigs.contains(sig) {
                sigs.push(sig.clone());
            }
        };
        for step in &journal.steps {
            if let Some(old) = &step.old {
                add(step.old_path(), old);
            }
        }
        for file in &journal.to.files {
            add(&file.path, &file.sig);
        }
    }
    proof
}

/// Put into `record` the files in the game folder that differ from it and that `proof` shows
/// the installer placed; `false` when there are none, or when the folder is just what a
/// complete record says: then a file `proof` knows was put there by somebody since. It can also
/// be one an update that only drops files had still to retire; nothing on disk tells that from
/// a file a person moved back out of `kept/`, so it stays.
fn add_returned(
    record: &mut Record,
    dest: &Dir,
    proof: &HashMap<String, Vec<Sig>>,
    manifest: &Manifest,
    case_insensitive: bool,
    hash: bool,
    complete: bool,
) -> Result<bool> {
    let recorded: HashMap<&str, &Sig> = record
        .files
        .iter()
        .map(|f| (f.path.as_str(), &f.sig))
        .collect();
    let wanted: HashMap<&str, u64> = manifest
        .files
        .iter()
        .map(|e| (e.path.as_str(), e.size))
        .collect();
    let mut returned = Vec::new();
    for (path, sigs) in proof {
        let Found::Entry(meta) = probe(dest, path)? else {
            continue;
        };
        if meta.kind != Kind::File || !sigs.iter().any(|s| s.size == meta.len) {
            continue;
        }
        if case_insensitive && !exact_leaf_present(dest, path)? {
            continue;
        }
        let own = recorded.get(path.as_str());
        let sig = if hash {
            match look(dest, path)? {
                Look::File(here) if own != Some(&&here) => sigs.iter().find(|s| **s == here),
                _ => None,
            }
        } else if own.is_some_and(|s| s.size == meta.len)
            || wanted.get(path.as_str()) == Some(&meta.len)
        {
            // By size alone this is the recorded or the wanted file.
            None
        } else {
            sigs.iter().find(|s| s.size == meta.len)
        };
        if let Some(sig) = sig {
            returned.push(Owned {
                path: path.clone(),
                sig: sig.clone(),
            });
        }
    }
    if returned.is_empty() {
        return Ok(false);
    }
    // One entry on disk has one recorded file, also under another letter case.
    let paths: HashSet<&str> = returned.iter().map(|f| f.path.as_str()).collect();
    let folded: HashMap<String, &str> = if case_insensitive {
        paths.iter().map(|p| (manifest::fold_path(p), *p)).collect()
    } else {
        HashMap::new()
    };
    let mut files = Vec::new();
    let mut differs = !complete;
    for file in &record.files {
        let mut replaced = paths.contains(file.path.as_str());
        if !replaced && case_insensitive {
            if let Some(path) = folded.get(&manifest::fold_path(&file.path)) {
                replaced = same_entry(dest, path, &file.path)?;
            }
        }
        if replaced {
            differs = true;
            continue;
        }
        differs = differs
            || !matches!(
                probe(dest, &file.path)?,
                Found::Entry(meta) if meta.kind == Kind::File && meta.len == file.sig.size
            );
        files.push(file.clone());
    }
    if !differs {
        return Ok(false);
    }
    files.extend(returned);
    record.files = files;
    Ok(true)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action {
    Add,
    Replace,
    Retire,
    Rename,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Step {
    pub path: String,
    /// When the earlier install used another letter case on a case-insensitive volume
    /// (`Foo.bin` -> `foo.bin`), the old path moved out to `old/<id>`. `None` means `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub action: Action,
    /// The installed file a replace, retire or rename moves out.
    pub old: Option<Sig>,
    /// The staged file an add, replace or rename moves in.
    pub new: Option<Sig>,
}

impl Step {
    pub(super) fn old_path(&self) -> &str {
        self.old_path.as_deref().unwrap_or(&self.path)
    }

    pub(super) fn old_id(&self) -> String {
        part_id(self.old_path())
    }
}

/// `update.json`: written, synced, before the first file moves.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Journal {
    pub version: u32,
    pub app_id: String,
    /// The manifest digest of the install being replaced.
    pub from: String,
    /// The record once the commit is done.
    pub to: Record,
    pub steps: Vec<Step>,
    /// The safety copy taken before the commit, when there was anything to copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<Safety>,
}

/// What is at a name, read without following anything.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Look {
    Missing,
    File(Sig),
    /// A folder, a link or anything else that is not a plain file: not something an update moves.
    Other,
}

impl Look {
    fn is(&self, sig: &Sig) -> bool {
        matches!(self, Look::File(s) if s == sig)
    }
}

/// What the game folder holds at `rel`, hashed.
pub(super) fn look(dest: &Dir, rel: &str) -> Result<Look> {
    match probe(dest, rel)? {
        Found::Missing => Ok(Look::Missing),
        Found::Blocked => Ok(Look::Other),
        Found::Entry(meta) if meta.kind != Kind::File => Ok(Look::Other),
        Found::Entry(_) => match existing_parent(dest, rel) {
            Some((parent, leaf)) => look_in(&parent, leaf),
            None => Ok(Look::Other),
        },
    }
}

/// What a state folder holds at `name`, hashed. A second name on the inode (the hard-link
/// fallback of a no-replace move) still reads as the file: its bytes are what count here.
fn look_in(dir: &Dir, name: &str) -> Result<Look> {
    match dir.stat(name).map_err(|e| io_in("cannot read", name, e))? {
        None => Ok(Look::Missing),
        Some(meta) if meta.kind != Kind::File => Ok(Look::Other),
        Some(_) => {
            let (size, sha256) =
                sha256_named(dir, name).map_err(|e| io_in("cannot read", name, e))?;
            Ok(Look::File(Sig { size, sha256 }))
        }
    }
}

type Hook = Option<Arc<dyn Fn(Boundary) -> bool + Send + Sync>>;

/// The commit and its recovery, over one game folder and its state folder.
pub(super) struct Swap<'a> {
    pub dest: &'a Dir,
    pub state: &'a Dir,
    pub parts: &'a Dir,
    pub crash_at: &'a Hook,
    pub case_insensitive: bool,
}

impl Swap<'_> {
    fn boundary(&self, at: Boundary) -> Result<()> {
        match self.crash_at {
            Some(hook) if hook(at) => Err(Error::Io(format!("crash injected at {at:?}"))),
            _ => Ok(()),
        }
    }

    fn old(&self, create: bool) -> Result<Option<Dir>> {
        match self.state.sub(OLD, create) {
            Ok(dir) => {
                if create {
                    self.state
                        .sync()
                        .map_err(|e| io_in("cannot sync", "the state folder", e))?;
                }
                Ok(Some(dir))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_in("cannot open", OLD, e)),
        }
    }

    /// Whether `journal` has an `Add` step under `dir` (a retired file becoming a folder).
    fn has_child_add(&self, journal: &Journal, dir: &str) -> Result<bool> {
        for s in journal.steps.iter().filter(|s| s.action == Action::Add) {
            if path_under(self.dest, &s.path, dir, self.case_insensitive)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Write the journal, then commit it. Every error names the safety copy; `recount` is the
    /// caller's next step.
    pub(super) fn commit(&self, journal: &Journal) -> Result<()> {
        write_json(self.state, JOURNAL, journal)
            .and_then(|_| self.boundary(Boundary::JournalWritten))
            .and_then(|_| self.forward(journal))
            .map_err(|e| name_copy(journal.safety.as_ref(), e))
    }

    /// Whether every file the journal moves in is still at hand: in its part, in `old/<id>` (for
    /// a `rename`), or already at its path.
    fn can_finish(&self, journal: &Journal) -> Result<bool> {
        let old = self.old(false)?;
        for step in journal.steps.iter().filter(|s| s.action != Action::Retire) {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if step.action == Action::Rename {
                let in_dest = look(self.dest, &step.path)?.is(new);
                let in_old = match &old {
                    Some(old) => look_in(old, &step.old_id())?.is(new),
                    None => false,
                };
                if !in_dest && !in_old {
                    return Ok(false);
                }
            } else if !look(self.dest, &step.path)?.is(new)
                && !look_in(self.parts, &part_name(&step.path))?.is(new)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Steps 2 to 5 for whatever is not done yet. Each step reads what is on disk first, so
    /// this is also how a killed commit is finished.
    fn forward(&self, journal: &Journal) -> Result<()> {
        let old = self
            .old(true)?
            .ok_or_else(|| Error::Io("cannot create old".into()))?;
        for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
            self.move_out(journal, &old, step)?;
        }
        for step in journal.steps.iter().filter(|s| s.action != Action::Retire) {
            self.move_in(&old, step)?;
        }
        write_json(self.state, RECORD, &journal.to)?;
        if let Some(session) = read_session(self.state) {
            write_json(
                self.state,
                "session.json",
                &Session {
                    manifest_sha256: journal.to.manifest_sha256.clone(),
                    ready: true,
                    ..session
                },
            )?;
        }
        drop(old);
        self.boundary(Boundary::Recorded)?;
        self.finish_recorded(journal)
    }

    /// Step 5 (and the `ready` half of step 4 if a kill landed between writing `installed.json`
    /// and `session.json`): once `installed.json` records `journal.to`, recovery only deletes
    /// leftovers in `old/`, removes the journal and `old/`, and never rolls back.
    fn finish_recorded(&self, journal: &Journal) -> Result<()> {
        if let Some(session) = read_session(self.state) {
            if session.manifest_sha256 != journal.to.manifest_sha256 || !session.ready {
                write_json(
                    self.state,
                    "session.json",
                    &Session {
                        manifest_sha256: journal.to.manifest_sha256.clone(),
                        ready: true,
                        ..session
                    },
                )?;
            }
        }
        if let Some(old) = self.old(false)? {
            let mut to_remove = Vec::new();
            for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
                let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
                let id = step.old_id();
                match look_in(&old, &id)? {
                    Look::Missing => {}
                    kept if kept.is(want) => to_remove.push(id),
                    _ => {
                        return Err(conflict(
                            step.old_path(),
                            "the state folder holds an unexpected entry where the replaced file's backup belongs",
                        ))
                    }
                }
            }
            for id in &to_remove {
                // Windows deletes no read-only file.
                unlock_path(&old, id);
                old.remove(id).map_err(|e| io_in("cannot remove", id, e))?;
            }
            old.sync().map_err(|e| io_in("cannot sync", OLD, e))?;
            // Close the folder handle before `finish_journal` removes `old/`: Windows holds
            // folders open without `FILE_SHARE_DELETE`.
            drop(old);
        }
        forget_placed(self.state)?;
        self.boundary(Boundary::OldRemoved)?;
        self.finish_journal()
    }

    /// Move an installed file out to `old/<id>`.
    fn move_out(&self, journal: &Journal, old: &Dir, step: &Step) -> Result<()> {
        let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
        let old_path = step.old_path();
        let id = step.old_id();
        let kept = look_in(old, &id)?;
        if step.action == Action::Rename {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if exact_leaf_present(self.dest, &step.path)? && look(self.dest, &step.path)?.is(new) {
                if kept == Look::Missing || kept.is(want) {
                    return Ok(());
                }
                return Err(conflict(
                    old_path,
                    "the state folder holds an unexpected entry where the renamed file's backup belongs",
                ));
            }
            let here = look(self.dest, old_path)?;
            return match (&here, &kept) {
                (Look::File(_), Look::Missing) if here.is(want) => {
                    unlock_path(self.dest, old_path);
                    let (parent, leaf) = parent_of(self.dest, old_path)?;
                    parent
                        .publish(leaf, old, &id)
                        .map_err(|e| io_in("cannot move aside", old_path, e))?;
                    self.boundary(Boundary::MovedOut)
                }
                (Look::File(_), Look::File(_)) if here.is(want) && kept.is(want) => {
                    unlock_path(self.dest, old_path);
                    let (parent, leaf) = parent_of(self.dest, old_path)?;
                    parent
                        .remove(leaf)
                        .and_then(|_| parent.sync())
                        .map_err(|e| io_in("cannot remove", old_path, e))
                }
                (Look::Missing, Look::File(_)) if kept.is(want) => Ok(()),
                _ => Err(conflict(
                    old_path,
                    "the update found a different file there than the one it is renaming",
                )),
            };
        }
        let here = look(self.dest, old_path)?;
        let moved_in = step.new.as_ref().is_some_and(|new| here.is(new));
        match (&here, &kept) {
            (Look::File(_), Look::Missing) if here.is(want) => {
                unlock_path(self.dest, old_path);
                let (parent, leaf) = parent_of(self.dest, old_path)?;
                parent
                    .publish(leaf, old, &id)
                    .map_err(|e| io_in("cannot move aside", old_path, e))?;
                self.boundary(Boundary::MovedOut)
            }
            // The hard-link fallback was killed between link and unlink: drop the extra name.
            (Look::File(_), Look::File(_)) if here.is(want) && kept.is(want) => {
                unlock_path(self.dest, old_path);
                let (parent, leaf) = parent_of(self.dest, old_path)?;
                parent
                    .remove(leaf)
                    .and_then(|_| parent.sync())
                    .map_err(|e| io_in("cannot remove", old_path, e))
            }
            // Already out, already replaced, or gone on its own — only when `old/<id>` is empty
            // or holds the expected old bytes.
            (Look::Missing, _) if kept == Look::Missing || kept.is(want) => Ok(()),
            _ if moved_in && (kept == Look::Missing || kept.is(want)) => Ok(()),
            // A retired file that became a folder: already moved out to `old/<id>`, and a child
            // `Add` step has already created the plain folder at `old_path`.
            (Look::Other, Look::File(_))
                if step.action == Action::Retire
                    && kept.is(want)
                    && self.has_child_add(journal, old_path)?
                    && matches!(
                        probe(self.dest, old_path)?,
                        Found::Entry(Meta {
                            kind: Kind::Dir,
                            ..
                        })
                    ) =>
            {
                Ok(())
            }
            _ => Err(conflict(
                old_path,
                "the update found a different file there than the one it is replacing",
            )),
        }
    }

    /// Move a staged part (or a renamed file in `old/`) in to its path.
    fn move_in(&self, old: &Dir, step: &Step) -> Result<()> {
        let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
        if step.action == Action::Rename {
            let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            let id = step.old_id();
            let here = look(self.dest, &step.path)?;
            let kept = look_in(old, &id)?;
            if exact_leaf_present(self.dest, &step.path)? && here.is(new) {
                if kept == Look::Missing {
                    return Ok(());
                }
                if kept.is(want) {
                    old.remove(&id)
                        .and_then(|_| old.sync())
                        .map_err(|e| io_in("cannot remove", &id, e))?;
                    return Ok(());
                }
                return Err(conflict(
                    &step.path,
                    "the state folder holds an unexpected entry where the renamed file's backup belongs",
                ));
            }
            return match (&here, kept.is(new)) {
                (Look::Missing, true) => {
                    unlock_path(self.dest, &step.path);
                    let (parent, leaf) = parent_of(self.dest, &step.path)?;
                    match old.publish(&id, &parent, leaf) {
                        Ok(()) => self.boundary(Boundary::MovedIn),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            Err(conflict(&step.path, "a different file appeared meanwhile"))
                        }
                        Err(e) if fsx::is_full(&e) => Err(disk_full("cannot move", &step.path)),
                        Err(e) => Err(io_in("cannot move into place", &step.path, e)),
                    }
                }
                (Look::Missing, false) => Err(Error::Io(format!(
                    "{}: the renamed file is missing from the staging folder",
                    step.path
                ))),
                _ => Err(conflict(
                    &step.path,
                    "the update found something else where the renamed file goes",
                )),
            };
        }
        let part = part_name(&step.path);
        let here = look(self.dest, &step.path)?;
        let staged = look_in(self.parts, &part)?;
        let sync = |e| io_in("cannot sync", "the staging folder", e);
        if here.is(new) {
            // Done; a name left by the hard-link fallback goes.
            if staged.is(new) {
                self.parts.remove(&part).map_err(sync)?;
            }
            self.parts.remove(&json_name(&step.path)).map_err(sync)?;
            return self.parts.sync().map_err(sync);
        }
        match (&here, staged.is(new)) {
            (Look::Missing, true) => {
                // The checkpoint goes first, as in `publish`: a part never keeps one once it
                // shares an inode with the installed file.
                self.parts.remove(&json_name(&step.path)).map_err(sync)?;
                self.parts.sync().map_err(sync)?;
                unlock_path(self.dest, &step.path);
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                match self.parts.publish(&part, &parent, leaf) {
                    Ok(()) => self.boundary(Boundary::MovedIn),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        Err(conflict(&step.path, "a different file appeared meanwhile"))
                    }
                    Err(e) if fsx::is_full(&e) => Err(disk_full("cannot move", &step.path)),
                    Err(e) => Err(io_in("cannot move into place", &step.path, e)),
                }
            }
            (Look::Missing, false) => Err(Error::Io(format!(
                "{}: the staged file is gone; the next run undoes this update and starts it again",
                step.path
            ))),
            _ => Err(conflict(
                &step.path,
                "the update found something else where the new file goes",
            )),
        }
    }

    /// Remove empty plain folders created at or below a retired file's path during a
    /// file-to-folder update, deepest first, so `back()` can restore the retired file.
    /// Non-empty folders and links are left untouched; the restore step then reports a conflict.
    fn remove_empty_retired_dirs(&self, journal: &Journal) -> Result<()> {
        let mut dirs: HashSet<String> = HashSet::new();
        for retired in journal.steps.iter().filter(|s| s.action == Action::Retire) {
            let root = retired.old_path();
            let min_depth = root.split('/').count();
            for added in journal.steps.iter().filter(|s| s.action == Action::Add) {
                if !path_under(self.dest, &added.path, root, self.case_insensitive)? {
                    continue;
                }
                let parts: Vec<&str> = added.path.split('/').collect();
                for depth in min_depth..parts.len() {
                    dirs.insert(parts[..depth].join("/"));
                }
            }
        }
        let mut ordered: Vec<String> = dirs.into_iter().collect();
        ordered.sort_by(|a, b| {
            b.split('/')
                .count()
                .cmp(&a.split('/').count())
                .then_with(|| a.cmp(b))
        });
        for dir_rel in ordered {
            if let Some((parent, leaf)) = existing_parent(self.dest, &dir_rel) {
                if matches!(
                    parent
                        .stat(leaf)
                        .map_err(|e| io_in("cannot read", &dir_rel, e))?,
                    Some(Meta {
                        kind: Kind::Dir,
                        ..
                    })
                ) {
                    unlock_path(self.dest, &dir_rel);
                    match parent.remove_dir(leaf) {
                        Ok(()) => parent
                            .sync()
                            .map_err(|e| io_in("cannot sync", &dir_rel, e))?,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::DirectoryNotEmpty
                            ) => {}
                        Err(e) => return Err(io_in("cannot remove", &dir_rel, e)),
                    }
                }
            }
        }
        Ok(())
    }

    /// Undo a commit that cannot finish: new files out, old files back.
    fn back(&self, journal: &Journal) -> Result<()> {
        for step in journal
            .steps
            .iter()
            .filter(|s| matches!(s.action, Action::Add | Action::Replace))
        {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if look(self.dest, &step.path)?.is(new) {
                // The manifest's own bytes: the next run fetches them again.
                unlock_path(self.dest, &step.path);
                let (parent, leaf) = parent_of(self.dest, &step.path)?;
                parent
                    .remove(leaf)
                    .and_then(|_| parent.sync())
                    .map_err(|e| io_in("cannot remove", &step.path, e))?;
            }
        }
        self.remove_empty_retired_dirs(journal)?;
        let has_rename = journal.steps.iter().any(|s| s.action == Action::Rename);
        if let Some(old) = self.old(has_rename)? {
            for step in journal.steps.iter().filter(|s| s.action != Action::Add) {
                let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
                let old_path = step.old_path();
                let id = step.old_id();
                if step.action == Action::Rename {
                    let here_old = look(self.dest, old_path)?;
                    let kept = look_in(&old, &id)?;
                    if exact_leaf_present(self.dest, old_path)? && here_old.is(want) {
                        if kept == Look::Missing {
                            // Already back and clean.
                        } else if kept.is(want) {
                            old.remove(&id)
                                .and_then(|_| old.sync())
                                .map_err(|e| io_in("cannot remove", &id, e))?;
                        } else {
                            return Err(conflict(
                                old_path,
                                "undoing the update found an unexpected entry in the state folder's backup slot",
                            ));
                        }
                    } else if here_old == Look::Missing && kept.is(want) {
                        unlock_path(self.dest, old_path);
                        let (parent, leaf) = parent_of(self.dest, old_path)?;
                        old.publish(&id, &parent, leaf)
                            .map_err(|e| io_in("cannot move back", old_path, e))?;
                    } else if exact_leaf_present(self.dest, &step.path)?
                        && look(self.dest, &step.path)?.is(want)
                    {
                        unlock_path(self.dest, &step.path);
                        unlock_path(self.dest, old_path);
                        if kept == Look::Missing {
                            let (new_parent, new_leaf) = parent_of(self.dest, &step.path)?;
                            new_parent
                                .publish(new_leaf, &old, &id)
                                .map_err(|e| io_in("cannot move aside", &step.path, e))?;
                        } else if kept.is(want) {
                            let (new_parent, new_leaf) = parent_of(self.dest, &step.path)?;
                            new_parent
                                .remove(new_leaf)
                                .and_then(|_| new_parent.sync())
                                .map_err(|e| io_in("cannot remove", &step.path, e))?;
                        } else {
                            return Err(conflict(
                                old_path,
                                "undoing the update found something else there; the earlier file is kept in the state folder",
                            ));
                        }
                        let (old_parent, old_leaf) = parent_of(self.dest, old_path)?;
                        old.publish(&id, &old_parent, old_leaf)
                            .map_err(|e| io_in("cannot move back", old_path, e))?;
                    } else {
                        return Err(conflict(
                            old_path,
                            "undoing the update found something else there; the earlier file is kept in the state folder",
                        ));
                    }
                    continue;
                }
                let here = look(self.dest, old_path)?;
                let kept = look_in(&old, &id)?;
                match (&here, &kept) {
                    (Look::Missing, Look::File(_)) if kept.is(want) => {
                        unlock_path(self.dest, old_path);
                        let (parent, leaf) = parent_of(self.dest, old_path)?;
                        old.publish(&id, &parent, leaf)
                            .map_err(|e| io_in("cannot move back", old_path, e))?;
                    }
                    (Look::File(_), Look::File(_)) if here.is(want) && kept.is(want) => {
                        old.remove(&id)
                            .and_then(|_| old.sync())
                            .map_err(|e| io_in("cannot remove", &id, e))?;
                    }
                    (_, Look::Missing) => {}
                    _ => {
                        return Err(conflict(
                            old_path,
                            "undoing the update found something else there; the earlier file is kept in the state folder",
                        ))
                    }
                }
            }
        }
        self.finish_journal()
    }

    /// The empty `old/` folder goes first (so a transient removal error leaves the journal for
    /// retry), then the journal itself.
    fn finish_journal(&self) -> Result<()> {
        remove_empty_old(self.state)?;
        let sync = |e| io_in("cannot remove", JOURNAL, e);
        self.state.remove(JOURNAL).map_err(sync)?;
        self.state.sync().map_err(sync)
    }
}

/// Remove `state/old` if it is a plain empty directory. Missing, non-empty, or non-directory
/// entries are left untouched; any other OS error (such as a Windows sharing error) surfaces so
/// the next recovery retries.
fn remove_empty_old(state: &Dir) -> Result<()> {
    match state.stat(OLD).map_err(|e| io_in("cannot read", OLD, e))? {
        Some(Meta {
            kind: Kind::Dir, ..
        }) => match state.remove_dir(OLD) {
            Ok(()) => state.sync().map_err(|e| io_in("cannot sync", OLD, e)),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(io_in("cannot remove", OLD, e)),
        },
        _ => Ok(()),
    }
}

fn bad_journal(path: &str) -> Error {
    Error::DestinationConflict(format!(
        "the update journal has an unreadable step for {path}; nothing is touched"
    ))
}

/// What `recover` found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    /// No unfinished update is left.
    Done,
    /// There is one, and its game folder is not there (deleted, or on a drive that is away), or
    /// one made in its place is, or an earlier one that came back. Nothing was touched.
    DestMissing,
}

/// Move an unfinished update whose game folder is gone to `kept/<n>/`, so a download can
/// install again. Nothing is deleted. The journal is renamed first, in one step and to a name
/// that says which place is its own, so a kill from there on leaves `recover` to finish the
/// move and never to commit half of it. Runs before the game folder is made again.
pub(super) fn keep_aside(state: &Dir, crash_at: &Hook) -> Result<()> {
    let boundary = |at: Boundary| match crash_at {
        Some(hook) if hook(at) => Err(Error::Io(format!("crash injected at {at:?}"))),
        _ => Ok(()),
    };
    let fail = |e| io_in("cannot move aside", JOURNAL, e);
    let kept = state.sub(KEPT, true).map_err(fail)?;
    let taken = kept.names().map_err(fail)?;
    let mut n = 1u32;
    // Only a place that is new, or empty (a kill right here leaves one), is ever chosen.
    while taken.contains(&n.to_string())
        && !kept
            .sub(&n.to_string(), false)
            .and_then(|slot| slot.names())
            .is_ok_and(|names| names.is_empty())
    {
        n += 1;
    }
    kept.sub(&n.to_string(), true)
        .and_then(|_| kept.sync())
        .and_then(|_| state.publish(JOURNAL, state, &aside_name(n)))
        .and_then(|_| state.sync())
        .map_err(fail)?;
    boundary(Boundary::SettingAside)?;
    finish_keep_aside(state)?;
    boundary(Boundary::SetAside)
}

/// Finish what `keep_aside` began, if it began.
fn finish_keep_aside(state: &Dir) -> Result<()> {
    let names = state
        .names()
        .map_err(|e| io_in("cannot list", "the state folder", e))?;
    let Some(n) = names.iter().find_map(|name| aside_number(name)) else {
        return Ok(());
    };
    let aside = aside_name(n);
    let fail = |e| io_in("cannot keep", &aside, e);
    // The hard-link fallback of the rename was killed between link and unlink.
    if state.stat(JOURNAL).map_err(fail)?.is_some() {
        if look_in(state, JOURNAL)? != look_in(state, &aside)? {
            return Err(conflict(
                &aside,
                "the state folder holds two different update journals; nothing is touched",
            ));
        }
        state.remove(JOURNAL).map_err(fail)?;
    }
    let kept = state.sub(KEPT, true).map_err(fail)?;
    let slot = kept.sub(&n.to_string(), true).map_err(fail)?;
    match state.sub(OLD, false) {
        Ok(old) => {
            let to = slot.sub(OLD, true).map_err(fail)?;
            for name in old.names().map_err(fail)? {
                keep_file(&old, &name, &to, &name)?;
            }
            to.sync().map_err(fail)?;
            drop(old);
            remove_empty_old(state)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail(e)),
    }
    slot.sync().and_then(|_| kept.sync()).map_err(fail)?;
    keep_file(state, &aside, &slot, JOURNAL)?;
    slot.sync().and_then(|_| state.sync()).map_err(fail)
}

/// Move `from` to `to`, or beside it when other bytes have that name. Only when both names
/// hold the same bytes (the hard-link fallback killed between link and unlink) does the
/// source go.
fn keep_file(from_dir: &Dir, from: &str, to_dir: &Dir, to: &str) -> Result<()> {
    let mut name = to.to_string();
    for k in 2u32.. {
        match from_dir.publish(from, to_dir, &name) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let source = look_in(from_dir, from)?;
                if matches!(source, Look::File(_)) && source == look_in(to_dir, &name)? {
                    from_dir
                        .remove(from)
                        .map_err(|e| io_in("cannot remove", from, e))?;
                    break;
                }
                name = format!("{to}.{k}");
            }
            Err(e) => return Err(io_in("cannot keep", from, e)),
        }
    }
    Ok(())
}

/// Count the protected folders again after a finished commit or recovery of `journal` (#496):
/// fewer files than its safety copy counted is an error that names the copy. The journal is
/// gone by then, so a loss is reported once. A folder that stands in for the game folder (a
/// mount point whose drive is away, or one made again) is not the one the copy was taken from
/// and is not counted.
pub(super) fn recount(dest: &Dir, journal: &Journal) -> Result<()> {
    let Some(safety) = &journal.safety else {
        return Ok(());
    };
    holds_none(dest, journal)
        .and_then(|stand_in| if stand_in { Ok(()) } else { safety.recount() })
        .map_err(|e| name_copy(Some(safety), e))
}

/// Whether a recovery of `journal` is about to work in a folder that stands in for the game
/// folder. Asked before the recovery moves anything: it may install into that folder, which
/// then holds the journal's files like the real one. Before, the real one can hold nothing at
/// any path of the journal too (every file out in `old/`, none in yet), but its protected
/// folders are there; with none of them there, no save was lost in this folder.
fn stands_in(dest: &Dir, journal: &Journal) -> Result<bool> {
    let Some(safety) = &journal.safety else {
        return Ok(false);
    };
    Ok(safety.all_missing() && holds_none(dest, journal)?)
}

/// Whether `dest` has nothing at any path of `journal`: none of the files it installs, and
/// none of those it moves out.
fn holds_none(dest: &Dir, journal: &Journal) -> Result<bool> {
    let steps = journal.steps.iter().flat_map(|s| [s.old_path(), &s.path]);
    for path in journal
        .to
        .files
        .iter()
        .map(|f| f.path.as_str())
        .chain(steps)
    {
        if !matches!(probe(dest, path)?, Found::Missing) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `dest` is not the folder `journal` was committing into, but one in its place: a mount
/// point whose drive is away, or a folder made again after it was deleted, with or without files
/// of others in it. It has nothing at any path of the journal, and the journal's own folder is
/// like that only when every one of its files is out in `old/` or still staged.
fn made_again(state: &Dir, dest: &Dir, journal: &Journal) -> Result<bool> {
    if !holds_none(dest, journal)? {
        return Ok(false);
    }
    let moved: HashSet<&str> = journal
        .steps
        .iter()
        .filter(|s| s.action != Action::Retire)
        .map(|s| s.path.as_str())
        .collect();
    if journal
        .to
        .files
        .iter()
        .any(|f| !moved.contains(f.path.as_str()))
    {
        return Ok(true);
    }
    let holds = |folder: &str, name: &str, sig: &Sig| match state.sub(folder, false) {
        Ok(dir) => Ok(look_in(&dir, name)?.is(sig)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_in("cannot open", folder, e)),
    };
    for step in &journal.steps {
        if step.action != Action::Add {
            let want = step.old.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if !holds(OLD, &step.old_id(), want)? {
                return Ok(true);
            }
        }
        if matches!(step.action, Action::Add | Action::Replace) {
            let new = step.new.as_ref().ok_or_else(|| bad_journal(&step.path))?;
            if !holds("parts", &part_name(&step.path), new)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether `dest` holds, where `journal` has work to do, a file the installer placed that this
/// update knows nothing of: the update began while the game folder was away, in one made in its
/// place, and the first one came back since. Any other unexpected file is not proven to be the
/// installer's, and the commit refuses it as ever.
fn another_came_back(
    state: &Dir,
    dest: &Dir,
    journal: &Journal,
    case_insensitive: bool,
) -> Result<bool> {
    fn above(path: &str) -> impl Iterator<Item = &str> {
        path.match_indices('/').map(|(at, _)| &path[..at])
    }
    let key = |path: &str| {
        if case_insensitive {
            manifest::fold_path(path)
        } else {
            path.to_string()
        }
    };
    let mut proof = kept_files(state, &journal.app_id, &journal.to.dest);
    let recorded = match read_record(state, &journal.app_id, &journal.to.dest) {
        Some(record) => Some(record),
        None => read_placed(state, &journal.app_id, &journal.to.dest)?,
    };
    for file in recorded.into_iter().flat_map(|r| r.files) {
        proof.entry(file.path).or_default().push(file.sig);
    }
    let mut expected: HashMap<String, Vec<&Sig>> = HashMap::new();
    for step in &journal.steps {
        for (path, sig) in [(step.old_path(), &step.old), (&step.path, &step.new)] {
            expected.entry(key(path)).or_default().extend(sig);
        }
    }
    let folders: HashSet<&str> = expected.keys().flat_map(|path| above(path)).collect();
    for (path, sigs) in &proof {
        let at = key(path);
        let known = expected.get(&at);
        if known.is_none()
            && !folders.contains(at.as_str())
            && !above(&at).any(|folder| expected.contains_key(folder))
        {
            continue;
        }
        let unknown = |sig: &&Sig| !known.is_some_and(|known| known.contains(sig));
        let Found::Entry(meta) = probe(dest, path)? else {
            continue;
        };
        if meta.kind != Kind::File || !sigs.iter().filter(unknown).any(|s| s.size == meta.len) {
            continue;
        }
        let here = look(dest, path)?;
        if sigs.iter().filter(unknown).any(|sig| here.is(sig)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Finish or undo an update a kill interrupted. Runs before the manifest read and any download
/// in a run, and before staging removal in a cleanup; `app_id` is the run's (a cleanup has
/// none). Without a journal, removes any leftover empty owned `old/` folder (for example after
/// a kill between journal removal and `old/` removal).
pub(super) fn recover(state: &Dir, app_id: Option<&str>, crash_at: &Hook) -> Result<Recovery> {
    finish_keep_aside(state)?;
    let bytes = match state.read_small(JOURNAL, LIST_MAX) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return remove_empty_old(state).map(|_| Recovery::Done),
        Err(e) => return Err(io_in("cannot read", JOURNAL, e)),
    };
    let journal: Journal = serde_json::from_slice(&bytes)
        .ok()
        .filter(|j: &Journal| j.version == 1)
        .ok_or_else(|| {
            Error::DestinationConflict(
                "the state folder has an update journal this version cannot read; nothing is touched"
                    .into(),
            )
        })?;
    if app_id.is_some_and(|id| id != journal.app_id) {
        return Err(Error::DestinationConflict(format!(
            "this state folder holds an unfinished update of another game ({})",
            journal.app_id
        )));
    }
    let dest = match Dir::open(Path::new(&journal.to.dest)) {
        Ok(dest) => dest,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Recovery::DestMissing),
        Err(e) => return Err(io("cannot open", Path::new(&journal.to.dest), e)),
    };
    finish_or_undo(state, &dest, &journal, crash_at)
        .map_err(|e| name_copy(journal.safety.as_ref(), e))
}

/// `recover`, once the journal and its game folder are open.
fn finish_or_undo(state: &Dir, dest: &Dir, journal: &Journal, crash_at: &Hook) -> Result<Recovery> {
    // After step 4, `installed.json` already records `journal.to`: only finish step 5
    // (deleting leftovers in `old/`, `update.json` and `old/`), never roll back.
    let recorded = read_record(state, &journal.app_id, &journal.to.dest)
        .is_some_and(|r| r.manifest_sha256 == journal.to.manifest_sha256);
    let case_insensitive = is_case_insensitive(state);
    if !recorded
        && (made_again(state, dest, journal)?
            || another_came_back(state, dest, journal, case_insensitive)?)
    {
        return Ok(Recovery::DestMissing);
    }
    let parts = state
        .sub("parts", true)
        .map_err(|e| io_in("cannot open", "parts", e))?;
    let swap = Swap {
        dest,
        state,
        parts: &parts,
        crash_at,
        case_insensitive,
    };
    let stand_in = stands_in(dest, journal)?;
    let can_finish = !recorded && swap.can_finish(journal)?;
    if recorded {
        swap.finish_recorded(journal)
    } else if can_finish {
        swap.forward(journal)
    } else {
        swap.back(journal)
    }?;
    let counted = if stand_in {
        Ok(())
    } else {
        recount(dest, journal)
    };
    // Whichever set is there now is locked again if its record says so, whatever the count
    // says. Best effort: the next run locks what this could not.
    if let Some(record) = read_record(state, &journal.app_id, &journal.to.dest) {
        let _ = lock_install(dest, &record);
    }
    counted?;
    Ok(Recovery::Done)
}
