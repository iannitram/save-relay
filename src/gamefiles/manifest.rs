//! The game-files manifest, v1 (docs/assets.md "Manifest v1"): strict JSON, at most 4 MiB,
//! no duplicate keys, no unknown fields, and paths that are safe to create on every platform.

use crate::error::{Error, Result};
use caseless::Caseless;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

const MAX_FILES: usize = 100_000;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SEGMENT_BYTES: usize = 255;

/// One file of a game: where it goes, how long it is and its SHA-256 (64 lowercase hex).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    /// The file must be executable once installed (mode 0755 on Unix; ignored on Windows,
    /// which has no execute bit). Default false.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exec: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A validated manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub app_id: String,
    pub files: Vec<Entry>,
    /// Optional publisher build label (docs/assets.md "Manifest v1"); informational.
    pub build_id: Option<String>,
    /// Optional ABI label of the Switch-game runtime the files target; informational.
    pub nx_game_abi: Option<String>,
    pub total_bytes: u64,
    /// SHA-256 of the exact manifest bytes (hex): the session identity.
    pub digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nx_game_abi: Option<String>,
    files: Vec<Entry>,
}

/// How strictly a manifest binds to its app (docs/assets.md "Manifest v1" and "ACNH
/// compatibility"). The mode comes from the host's code, never from a remote document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode<'a> {
    /// `app_id` is required and equals the requested id.
    Standard,
    /// An explicitly configured legacy mapping (ACNH): the manifest may omit `app_id`, in
    /// which case the caller's id and fixed remote `root` are bound into the session
    /// identity. Paths naming the player's `user/`, `config.ini` or logs are refused, so
    /// that data is never touched.
    Legacy { root: &'a str },
}

/// Rejects a JSON document that repeats a key in any object (serde_json keeps the last one
/// silently, which would let two readers disagree about what the manifest says).
struct NoDuplicateKeys;

impl<'de> DeserializeSeed<'de> for NoDuplicateKeys {
    type Value = ();
    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NoDuplicateKeys {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element_seed(NoDuplicateKeys)?.is_some() {}
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate key \"{key}\"")));
            }
            map.next_value_seed(NoDuplicateKeys)?;
        }
        Ok(())
    }
}

/// A label field (`build_id`, `nx_game_abi`): 1 to 128 bytes of printable ASCII.
pub fn check_label(name: &str, value: &Option<String>) -> Result<()> {
    match value {
        Some(v)
            if v.is_empty() || v.len() > 128 || !v.bytes().all(|b| (0x20..0x7f).contains(&b)) =>
        {
            Err(invalid(format!(
                "{name} must be 1 to 128 printable ASCII characters"
            )))
        }
        _ => Ok(()),
    }
}

/// Whether a (folded) payload path is a place the device owns, in every layout: the player's
/// `user/` folder and `config.ini`, bare or one level down under `root/` (the layout of the
/// ported games). Compared on the folded key, so case and Unicode forms cannot dodge it.
fn device_owned(key: &str) -> bool {
    let mut parts = key.split('/');
    matches!(
        (parts.next(), parts.next()),
        (Some("user" | "config.ini"), _) | (Some("root"), Some("user" | "config.ini"))
    )
}

fn invalid(message: impl Into<String>) -> Error {
    Error::ManifestInvalid(message.into())
}

/// An app id: `[a-z0-9][a-z0-9._-]*`, at most 128 bytes.
pub fn check_app_id(app_id: &str) -> Result<()> {
    let mut chars = app_id.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'));
    if app_id.len() > 128 || !first_ok || !rest_ok {
        return Err(Error::Usage(
            "an app id is 1 to 128 characters of a-z, 0-9, '.', '_' and '-', starting with a letter or digit".into(),
        ));
    }
    Ok(())
}

/// A case- and Unicode-insensitive form of one path segment, so names that a case-insensitive
/// or normalizing file system would treat as one compare equal. It models NTFS (simple case
/// folding by an upcase table, no normalization), APFS and HFS+ (normalization-insensitive,
/// case-insensitive when so formatted) and exFAT (upcase table) by being stricter than each:
/// full Unicode default case folding (`ß` = `ss`, `ς` = `σ`, `ſ` = `s`, so `Straße` and
/// `STRASSE` collide) combined with canonical and compatibility decomposition (NFD, then NFKD
/// with the fold re-applied, as the Unicode FAQ prescribes for a stable key). A manifest that
/// passes cannot hold two names any of those systems would open as one file. It does not model
/// locale tailoring (Turkish dotless i) or 8.3 short names.
pub(crate) fn fold_segment(segment: &str) -> String {
    segment
        .chars()
        .nfd()
        .default_case_fold()
        .nfkd()
        .default_case_fold()
        .nfkd()
        .collect()
}

pub(crate) fn fold_path(path: &str) -> String {
    path.split('/')
        .map(fold_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn reserved_device_name(folded: &str) -> bool {
    let stem = folded
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.as_bytes()[3].is_ascii_digit())
}

/// Why `path` cannot be a payload path, or `None` when it is fine.
fn path_problem(path: &str) -> Option<&'static str> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Some("a path is empty or longer than 4096 bytes");
    }
    if path.contains('\\') {
        return Some("a path contains a backslash");
    }
    for segment in path.split('/') {
        if matches!(segment, "" | "." | "..") {
            return Some("a path is absolute or has an empty, '.' or '..' segment");
        }
        if segment.len() > MAX_SEGMENT_BYTES {
            return Some("a path segment is longer than 255 bytes");
        }
        if segment
            .chars()
            .any(|c| c.is_control() || "<>:\"|?*".contains(c))
        {
            return Some("a path has a control character or one of < > : \" | ? *");
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Some("a path segment ends with a dot or a space");
        }
        let folded = fold_segment(segment);
        if reserved_device_name(&folded) {
            return Some("a path segment is a reserved Windows device name");
        }
        if folded.starts_with(".save-relay") {
            return Some("a path segment uses a name reserved for installer metadata");
        }
    }
    None
}

/// Check a host-chosen relative remote folder (a legacy root, or a caller's `remote_root`):
/// the same rules as a payload path.
pub fn check_remote_root(root: &str) -> Result<()> {
    match path_problem(root) {
        None => Ok(()),
        Some(problem) => Err(Error::Usage(format!("invalid remote root: {problem}"))),
    }
}

/// Parse and validate `bytes` as the standard manifest of `app_id`.
pub fn parse(bytes: &[u8], app_id: &str) -> Result<Manifest> {
    parse_with(bytes, app_id, Mode::Standard)
}

/// Parse and validate `bytes` as the manifest of `app_id` in `mode`.
pub fn parse_with(bytes: &[u8], app_id: &str, mode: Mode<'_>) -> Result<Manifest> {
    check_app_id(app_id)?;
    if let Mode::Legacy { root } = mode {
        check_remote_root(root)?;
    }
    if bytes.len() > super::MANIFEST_MAX_BYTES {
        return Err(invalid("longer than 4 MiB"));
    }
    let mut checker = serde_json::Deserializer::from_slice(bytes);
    NoDuplicateKeys
        .deserialize(&mut checker)
        .and_then(|()| checker.end())
        .map_err(|e| invalid(e.to_string()))?;
    let raw: Raw = serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))?;
    if raw.version != 1 {
        return Err(invalid(format!("unsupported version {}", raw.version)));
    }
    match (&raw.app_id, mode) {
        (Some(id), _) if id != app_id => {
            return Err(invalid("app_id is not the app that was asked for"));
        }
        (None, Mode::Standard) => return Err(invalid("app_id is missing")),
        _ => {}
    }
    check_label("build_id", &raw.build_id)?;
    check_label("nx_game_abi", &raw.nx_game_abi)?;
    if raw.files.is_empty() || raw.files.len() > MAX_FILES {
        return Err(invalid("files must hold 1 to 100000 entries"));
    }
    let mut total: u64 = 0;
    let mut folded = HashSet::with_capacity(raw.files.len());
    for entry in &raw.files {
        if let Some(problem) = path_problem(&entry.path) {
            return Err(invalid(format!("{problem}: {}", shown(&entry.path))));
        }
        let digest_ok = entry.sha256.len() == 64
            && entry
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !digest_ok {
            return Err(invalid(format!(
                "sha256 must be 64 lowercase hex characters: {}",
                shown(&entry.path)
            )));
        }
        total = total
            .checked_add(entry.size)
            .ok_or_else(|| invalid("the total size overflows"))?;
        let key = fold_path(&entry.path);
        let first = key.split('/').next().unwrap_or("");
        let legacy_only =
            matches!(mode, Mode::Legacy { .. }) && (first == "logs" || key == "manifest.json");
        if device_owned(&key) || legacy_only {
            return Err(invalid(format!(
                "a path names device-owned data or the manifest itself: {}",
                shown(&entry.path)
            )));
        }
        if !folded.insert(key) {
            return Err(invalid(format!(
                "a path repeats, or differs only by letter case or Unicode form: {}",
                shown(&entry.path)
            )));
        }
    }
    // A file cannot also be a folder: no path may be a parent of another.
    for entry in &raw.files {
        let lower = fold_path(&entry.path);
        let mut end = 0;
        while let Some(slash) = lower[end..].find('/') {
            end += slash;
            if folded.contains(&lower[..end]) {
                return Err(invalid(format!(
                    "a file is also a folder: {}",
                    shown(&entry.path)
                )));
            }
            end += 1;
        }
    }
    // A legacy manifest carries no app id of its own, so the session identity binds the id and
    // the fixed remote root along with the exact bytes.
    let digest = manifest_digest(app_id, mode, bytes);
    Ok(Manifest {
        app_id: app_id.to_string(),
        files: raw.files,
        build_id: raw.build_id,
        nx_game_abi: raw.nx_game_abi,
        total_bytes: total,
        digest,
    })
}

fn manifest_digest(app_id: &str, mode: Mode<'_>, bytes: &[u8]) -> String {
    match mode {
        Mode::Standard => hex(&Sha256::digest(bytes)),
        Mode::Legacy { root } => {
            let mut hasher = Sha256::new();
            for part in ["save-relay-legacy-v1", app_id, root] {
                hasher.update(part.as_bytes());
                hasher.update([0u8]);
            }
            hasher.update(bytes);
            hex(&hasher.finalize())
        }
    }
}

// The manifest writer (`Manifest::new`, `scan`, `scan_with_digests`, `write_to`, `to_json`,
// `collect_files`, `sha256_file`, `is_executable_bytes`, clutter and read-only handling) is
// adapted from iannitram/ACNH-Universal (MIT) `crates/core/src/appgame.rs` (271-396, 854-895)
// and `crates/core/src/bundle.rs` (55-62, 374-393), commit
// d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e.

impl Manifest {
    /// Build and validate a manifest in [`Mode::Standard`]. Files are sorted by path; an empty
    /// list is refused.
    pub fn new(
        app_id: &str,
        build_id: Option<&str>,
        nx_game_abi: Option<&str>,
        files: Vec<Entry>,
    ) -> Result<Self> {
        Self::new_with(app_id, build_id, nx_game_abi, files, Mode::Standard)
    }

    /// Build and validate a manifest under `mode`. Files are sorted by path; an empty list is
    /// refused.
    pub fn new_with(
        app_id: &str,
        build_id: Option<&str>,
        nx_game_abi: Option<&str>,
        mut files: Vec<Entry>,
        mode: Mode<'_>,
    ) -> Result<Self> {
        check_app_id(app_id)?;
        if let Mode::Legacy { root } = mode {
            check_remote_root(root)?;
        }
        let build_id = build_id.map(str::to_string);
        let nx_game_abi = nx_game_abi.map(str::to_string);
        check_label("build_id", &build_id)?;
        check_label("nx_game_abi", &nx_game_abi)?;
        if files.is_empty() {
            return Err(invalid("a manifest needs at least one file"));
        }
        if files.len() > MAX_FILES {
            return Err(invalid("files must hold 1 to 100000 entries"));
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let json = serialize_raw(app_id, &build_id, &nx_game_abi, &files)?;
        parse_with(json.as_bytes(), app_id, mode)
    }

    /// Walk `root`, leave out OS clutter, old `manifest.json*` and top-level hub logs, hash each
    /// file with SHA-256, detect `exec` from leading bytes, and validate in [`Mode::Standard`].
    pub fn scan(
        root: &Path,
        app_id: &str,
        build_id: Option<&str>,
        nx_game_abi: Option<&str>,
    ) -> Result<Self> {
        Self::scan_with_digests(root, app_id, build_id, nx_game_abi, &HashMap::new())
    }

    /// [`Manifest::scan`], taking precomputed SHA-256 digests from `known` (keyed by relative
    /// `/`-separated path) so a host that hashed while copying does not read the file again.
    pub fn scan_with_digests(
        root: &Path,
        app_id: &str,
        build_id: Option<&str>,
        nx_game_abi: Option<&str>,
        known: &HashMap<String, String>,
    ) -> Result<Self> {
        Self::scan_with(root, app_id, build_id, nx_game_abi, Mode::Standard, known)
    }

    /// Walk `root` and build a manifest validated under `mode`. In [`Mode::Legacy`], top-level
    /// `logs/` is not skipped so the parser refuses it.
    pub fn scan_with(
        root: &Path,
        app_id: &str,
        build_id: Option<&str>,
        nx_game_abi: Option<&str>,
        mode: Mode<'_>,
        known: &HashMap<String, String>,
    ) -> Result<Self> {
        check_app_id(app_id)?;
        if let Mode::Legacy { root: remote_root } = mode {
            check_remote_root(remote_root)?;
        }
        let build_opt = build_id.map(str::to_string);
        let abi_opt = nx_game_abi.map(str::to_string);
        check_label("build_id", &build_opt)?;
        check_label("nx_game_abi", &abi_opt)?;
        let root_meta =
            fs::metadata(root).map_err(|e| Error::Io(format!("{}: {e}", root.display())))?;
        if !root_meta.is_dir() {
            return Err(Error::Io(format!("{}: not a folder", root.display())));
        }
        let mut files = Vec::new();
        collect_files(root, "", mode, known, &mut files)?;
        Self::new_with(app_id, build_id, nx_game_abi, files, mode)
    }

    /// Serialize this manifest as compact strict v1 JSON (`app_id` is always written).
    pub fn to_json(&self) -> Result<String> {
        serialize_raw(&self.app_id, &self.build_id, &self.nx_game_abi, &self.files)
    }

    /// Write `manifest.json` into `root` under [`Mode::Standard`].
    pub fn write_to(&self, root: &Path) -> Result<PathBuf> {
        self.write_to_with(root, Mode::Standard)
    }

    /// Write `manifest.json` into `root`: check that the serialized JSON parses back to this
    /// manifest under `mode`, that `root` holds no `.save-relay*` metadata, and that every
    /// listed file exists on disk at its listed size; only then write `manifest.json.tmp`,
    /// fsync it, clear read-only on an existing `manifest.json` if needed, and rename into place.
    pub fn write_to_with(&self, root: &Path, mode: Mode<'_>) -> Result<PathBuf> {
        self.write_over(root, root, mode)
    }

    /// `write_to_with`, for a layout that keeps the payload apart from the manifest (the
    /// standard `files/` folder): the listed files are checked under `payload`.
    pub(crate) fn write_over(
        &self,
        root: &Path,
        payload: &Path,
        mode: Mode<'_>,
    ) -> Result<PathBuf> {
        if self.files.is_empty() {
            return Err(invalid("a manifest needs at least one file"));
        }
        let json = self.to_json()?;
        let parsed = parse_with(json.as_bytes(), &self.app_id, mode)?;
        let standard_digest = manifest_digest(&self.app_id, Mode::Standard, json.as_bytes());
        let same_digest = parsed.digest == self.digest
            || (matches!(mode, Mode::Legacy { .. }) && self.digest == standard_digest);
        if parsed.app_id != self.app_id
            || parsed.build_id != self.build_id
            || parsed.nx_game_abi != self.nx_game_abi
            || parsed.total_bytes != self.total_bytes
            || parsed.files != self.files
            || !same_digest
        {
            return Err(invalid("the manifest does not parse back to itself"));
        }
        check_no_reserved_metadata(root)?;
        for file in &self.files {
            let path = payload.join(&file.path);
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| Error::Io(format!("{}: {e}", file.path)))?;
            if is_link(&meta) {
                return Err(invalid(format!("symlinks are not allowed: {}", file.path)));
            }
            if !meta.is_file() {
                return Err(Error::Io(format!("{}: not a regular file", file.path)));
            }
            if meta.len() != file.size {
                return Err(invalid(format!(
                    "{} is {} bytes, the manifest says {}",
                    file.path,
                    meta.len(),
                    file.size
                )));
            }
        }
        let tmp = root.join("manifest.json.tmp");
        if let Ok(meta) = fs::symlink_metadata(&tmp) {
            if is_link(&meta) || !meta.is_file() {
                return Err(invalid("manifest.json.tmp is not a regular file"));
            }
            set_writable(&tmp)?;
        }
        let dst = root.join("manifest.json");
        let write_result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            if let Ok(meta) = fs::symlink_metadata(&dst) {
                if is_link(&meta) || !meta.is_file() {
                    return Err(invalid("manifest.json is not a regular file"));
                }
                set_writable(&dst)?;
            }
            fs::rename(&tmp, &dst)?;
            #[cfg(unix)]
            if let Ok(dir) = File::open(root) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(dst)
    }
}

fn serialize_raw(
    app_id: &str,
    build_id: &Option<String>,
    nx_game_abi: &Option<String>,
    files: &[Entry],
) -> Result<String> {
    let raw = Raw {
        version: 1,
        app_id: Some(app_id.to_string()),
        build_id: build_id.clone(),
        nx_game_abi: nx_game_abi.clone(),
        files: files.to_vec(),
    };
    serde_json::to_string(&raw).map_err(|e| invalid(e.to_string()))
}

/// Refuse an install destination holding `.save-relay*` metadata via [`path_problem`].
fn check_no_reserved_metadata(root: &Path) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if fold_segment(name).starts_with(".save-relay") {
                if let Some(problem) = path_problem(name) {
                    return Err(invalid(format!("{problem}: {}", shown(name))));
                }
            }
        }
    }
    Ok(())
}

/// Whether a relative `/`-separated entry under a prepared folder is OS clutter, an old
/// `manifest.json*`, or a hub log skipped when building a manifest under `mode`.
pub fn is_skipped_entry(rel_path: &str, is_dir: bool, mode: Mode<'_>) -> bool {
    let is_top_level = !rel_path.contains('/');
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let lower = name.to_ascii_lowercase();
    if lower == ".ds_store" || lower == "desktop.ini" {
        return true;
    }
    if !is_top_level {
        return false;
    }
    if lower.starts_with("manifest.json") {
        return true;
    }
    if is_dir && lower == "logs" && !matches!(mode, Mode::Legacy { .. }) {
        return true;
    }
    !is_dir && (lower.ends_with(".log") || lower.ends_with(".log.prev"))
}

fn collect_files(
    dir: &Path,
    prefix: &str,
    mode: Mode<'_>,
    known: &HashMap<String, String>,
    out: &mut Vec<Entry>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name
            .to_str()
            .ok_or_else(|| invalid("a path is not valid UTF-8"))?;
        let rel_str = if prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{prefix}/{name_str}")
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if is_link(&meta) {
            return Err(invalid(format!(
                "symlinks are not allowed: {}",
                shown(&rel_str)
            )));
        }
        let is_dir = meta.is_dir();
        if is_skipped_entry(&rel_str, is_dir, mode) {
            continue;
        }
        if is_dir {
            if let Some(problem) = path_problem(&rel_str) {
                return Err(invalid(format!("{problem}: {}", shown(&rel_str))));
            }
            collect_files(&path, &rel_str, mode, known, out)?;
        } else if meta.is_file() {
            if let Some(problem) = path_problem(&rel_str) {
                return Err(invalid(format!("{problem}: {}", shown(&rel_str))));
            }
            let (sha256, exec) = match known.get(&rel_str) {
                Some(digest) => (digest.clone(), file_exec(&path)?),
                None => hash_and_exec(&path)?,
            };
            out.push(Entry {
                path: rel_str,
                size: meta.len(),
                sha256,
                exec,
            });
        } else {
            return Err(invalid(format!(
                "not a regular file or folder: {}",
                shown(&rel_str)
            )));
        }
    }
    Ok(())
}

/// Whether leading bytes of a file indicate an executable (ELF, thin/fat Mach-O, or `#!`).
pub(crate) fn is_executable_bytes(header: &[u8]) -> bool {
    const MAGICS: [[u8; 4]; 6] = [
        *b"\x7fELF",
        *b"\xfe\xed\xfa\xce",
        *b"\xfe\xed\xfa\xcf",
        *b"\xce\xfa\xed\xfe",
        *b"\xcf\xfa\xed\xfe",
        *b"\xca\xfe\xba\xbe",
    ];
    header.starts_with(b"#!")
        || (header.len() >= 4 && MAGICS.iter().any(|magic| header[..4] == *magic))
}

fn file_exec(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 4];
    let mut len = 0;
    while len < head.len() {
        let n = file.read(&mut head[len..])?;
        if n == 0 {
            break;
        }
        len += n;
    }
    Ok(is_executable_bytes(&head[..len]))
}

fn hash_and_exec(path: &Path) -> Result<(String, bool)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut head = [0u8; 4];
    let mut head_len = 0;
    loop {
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if head_len < head.len() {
            let take = (head.len() - head_len).min(n);
            head[head_len..head_len + take].copy_from_slice(&chunk[..take]);
            head_len += take;
        }
        hasher.update(&chunk[..n]);
    }
    Ok((
        hex(&hasher.finalize()),
        is_executable_bytes(&head[..head_len]),
    ))
}

/// Compute lowercase hex SHA-256 of a file.
pub fn sha256_file(path: &Path) -> Result<String> {
    Ok(hash_and_exec(path)?.0)
}

pub(crate) fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || is_reparse_point(meta)
}

#[cfg(windows)]
fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn set_writable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    let mode = perms.mode();
    if mode & 0o200 == 0 {
        perms.set_mode(mode | 0o200);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_writable(path: &Path) -> std::io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

/// Make a verified part executable before it is published (`Entry::exec`): mode 0755 on Unix,
/// nothing on Windows. The mode travels with the inode, so the published name has it from the
/// first moment.
pub(crate) fn make_executable(file: &std::fs::File) -> std::io::Result<()> {
    // fchmod on a handle the no-follow layer opened: never a path walk.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

/// A path for a message: short and without control characters.
fn shown(path: &str) -> String {
    path.chars().filter(|c| !c.is_control()).take(80).collect()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
