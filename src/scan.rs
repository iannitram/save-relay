//! The local save set: every file under a game's saves folder that its manifest selects, with
//! size, modification time and SHA-256.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// One save file. `path` is relative to the saves folder, with `/` between segments on every OS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    /// Modification time, seconds since the Unix epoch.
    pub mtime: u64,
    /// Lowercase hex, 64 characters.
    pub sha256: String,
}

/// All of one game's save files on one machine, sorted by `path`, paths unique.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveSet {
    pub files: Vec<FileEntry>,
}

impl SaveSet {
    /// Same paths with the same hashes; `mtime` is ignored.
    pub fn same_content(&self, other: &SaveSet) -> bool {
        self.files.len() == other.files.len()
            && self
                .files
                .iter()
                .zip(&other.files)
                .all(|(a, b)| a.path == b.path && a.sha256 == b.sha256)
    }

    /// The newest `mtime`, or `None` for an empty set.
    pub fn newest_mtime(&self) -> Option<u64> {
        self.files.iter().map(|f| f.mtime).max()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The entries of `self` whose path does not appear in `previous`, or whose `sha256` differs
    /// from the `previous` entry with the same path. In `self.files` order. Paths that only
    /// exist in `previous` (deleted) are not returned; `mtime` and `size` are ignored.
    pub fn changed_since(&self, previous: &SaveSet) -> Vec<FileEntry> {
        // Lookup by path: a repeated path in `previous` keeps the last occurrence.
        let previous_hashes: std::collections::HashMap<String, String> = previous
            .files
            .iter()
            .map(|file| (file.path.clone(), file.sha256.clone()))
            .collect();
        self.files
            .iter()
            .filter(|file| match previous_hashes.get(file.path.as_str()) {
                None => true,
                Some(previous_hash) => previous_hash != &file.sha256,
            })
            .cloned()
            .collect()
    }
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn hash_bytes(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes))
}

/// A writer that hashes (SHA-256) every byte on its way to `inner`: a download is checked as
/// it streams to its part file, never held whole (K5).
pub(crate) struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    pub(crate) fn new(inner: W) -> HashingWriter<W> {
        HashingWriter {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// `inner` back, and the hash of everything written, lowercase hex.
    pub(crate) fn finish(self) -> (W, String) {
        (self.inner, hex(self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A reader over a save file that hashes (SHA-256) its bytes in file order as they are read, so
/// an upload can check that what it sent is the file that was scanned without reading it twice
/// or holding it (K5). A seek to the start begins a new pass and a new hash; any non-sequential
/// read (skipping bytes or re-reading an earlier non-zero offset whose bytes on disk could have
/// changed) leaves the hash incomplete.
pub(crate) struct HashingReader<R: Read + Seek> {
    inner: R,
    hasher: Sha256,
    /// Where the next read starts.
    pos: u64,
    /// Bytes `0..hashed` are in `hasher`.
    hashed: u64,
    /// A read began away from `hashed`: some bytes were skipped or re-read without re-hashing.
    gap: bool,
}

impl<R: Read + Seek> HashingReader<R> {
    pub(crate) fn new(inner: R) -> HashingReader<R> {
        HashingReader {
            inner,
            hasher: Sha256::new(),
            pos: 0,
            hashed: 0,
            gap: false,
        }
    }

    /// The hash of bytes `0..len`, lowercase hex, when exactly those were read in order with no
    /// gap or mid-file rewind.
    pub(crate) fn finish(self, len: u64) -> Option<String> {
        (!self.gap && self.hashed == len).then(|| hex(self.hasher.finalize()))
    }
}

impl<R: Read + Seek> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let end = self.pos + n as u64;
        if n > 0 {
            if self.pos != self.hashed {
                self.gap = true;
            } else {
                self.hasher.update(&buf[..n]);
                self.hashed = end;
            }
        }
        self.pos = end;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for HashingReader<R> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.inner.seek(to)?;
        if self.pos == 0 {
            self.hasher = Sha256::new();
            self.hashed = 0;
            self.gap = false;
        }
        Ok(self.pos)
    }
}

/// SHA-256 of the file at `path`, lowercase hex, read in fixed-size chunks so a large save is
/// never held in memory whole.
fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex(hasher.finalize()))
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Walk `dir` and return the files `glob::selected(include, exclude, path)` keeps, sorted by
/// path. A file with a reserved name (`card::is_reserved`: the sidecar, a part file) is never
/// kept, before the include and exclude patterns are tried. A missing `dir` is an empty set, not an error. Symbolic links are skipped, never
/// followed. Folders are not entries. A modification time before 1970 is listed as 0. Read errors are `Error::Io` naming the file; a `dir` that
/// is a file is `Error::Io("<dir>: not a folder")`. A pattern with a `..` segment is
/// `Error::ManifestInvalid`, and no file is read.
pub fn scan(dir: &Path, include: &[String], exclude: &[String]) -> Result<SaveSet> {
    scan_with_skipped_links(dir, include, exclude).map(|(set, _)| set)
}

/// Scan saves and report links encountered beneath the saves folder. The root may itself be a
/// symlink; links below it are not followed.
pub fn scan_with_skipped_links(
    dir: &Path,
    include: &[String],
    exclude: &[String],
) -> Result<(SaveSet, Vec<String>)> {
    // A pattern never names a path outside the saves folder: `..` is refused, as the manifest
    // refuses it, so nothing selected can lead out of `dir`.
    for pattern in include.iter().chain(exclude) {
        if pattern.split(['/', '\\']).any(|segment| segment == "..") {
            return Err(Error::ManifestInvalid(format!(
                "pattern `{pattern}` has `..`, which may not leave the saves folder"
            )));
        }
    }
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((SaveSet::default(), Vec::new()));
        }
        Err(error) => return Err(Error::Io(format!("{}: {error}", dir.display()))),
    };
    if metadata.file_type().is_symlink() {
        if !fs::metadata(dir)
            .map(|target| target.is_dir())
            .unwrap_or(false)
        {
            return Err(Error::Io(format!("{}: not a folder", dir.display())));
        }
    } else if !metadata.is_dir() {
        return Err(Error::Io(format!("{}: not a folder", dir.display())));
    }

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    scan_directory(dir, dir, include, exclude, &mut files, &mut skipped)?;
    files.sort_by(|a: &FileEntry, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    refuse_case_twins(&files)?;
    skipped.sort();
    Ok((SaveSet { files }, skipped))
}

/// Refuse a local set that holds two paths equal after case folding. Dropbox treats its paths as
/// case-insensitive, and Windows and macOS fold case too, so a push of such a set would upload
/// one remote path twice: one file could be lost. Named before anything is uploaded, so the
/// server and `state.json` stay as they were.
pub(crate) fn refuse_case_twins(files: &[FileEntry]) -> Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for file in files {
        let folded = file.path.to_lowercase();
        if let Some(first) = seen.get(&folded) {
            return Err(Error::Io(format!(
                "`{first}` and `{}` differ only in case: Dropbox, Windows and macOS would collide them into one file; rename or remove one, then push again",
                file.path
            )));
        }
        seen.insert(folded, &file.path);
    }
    Ok(())
}

fn scan_directory(
    root: &Path,
    dir: &Path,
    include: &[String],
    exclude: &[String],
    files: &mut Vec<FileEntry>,
    skipped: &mut Vec<String>,
) -> Result<()> {
    let entries =
        fs::read_dir(dir).map_err(|error| Error::Io(format!("{}: {error}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::Io(format!("{}: {error}", dir.display())))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
        if metadata.file_type().is_symlink() {
            skipped.push(path_string(path.strip_prefix(root).unwrap_or(&path)));
            continue;
        }
        if metadata.is_dir() {
            scan_directory(root, &path, include, exclude, files, skipped)?;
        } else if metadata.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            let relative = path_string(relative);
            if crate::card::is_reserved(&relative)
                || !crate::glob::selected(include, exclude, &relative)
            {
                continue;
            }
            files.push(entry_of(&path, relative, &metadata)?);
        }
    }
    Ok(())
}

/// The entry for the save file at `path`, listed as `relative`; `metadata` is its own.
pub(crate) fn entry_of(
    path: &Path,
    relative: String,
    metadata: &fs::Metadata,
) -> Result<FileEntry> {
    let io = |error: std::io::Error| Error::Io(format!("{}: {error}", path.display()));
    Ok(FileEntry {
        path: relative,
        size: metadata.len(),
        mtime: epoch_seconds(metadata.modified().map_err(io)?),
        sha256: hash_file(path).map_err(io)?,
    })
}

/// A file's modification time as `FileEntry::mtime`: a time before 1970 counts as 0.
pub(crate) fn epoch_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn path_string(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn hashing_reader_accepts_sequential_and_restart_and_refuses_mid_file_rewind() {
        let data = b"abcdefghij";
        let mut reader = HashingReader::new(Cursor::new(data.to_vec()));
        let mut buf = [0u8; 4];
        reader.read_exact(&mut buf).unwrap();
        // Restarting from 0 begins a fresh pass.
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(reader.finish(data.len() as u64), Some(hash_bytes(data)));

        // Seeking backward to a non-zero offset and re-reading invalidates the hash.
        let mut reader = HashingReader::new(Cursor::new(data.to_vec()));
        let mut buf = [0u8; 6];
        reader.read_exact(&mut buf).unwrap();
        reader.seek(SeekFrom::Start(3)).unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(reader.finish(data.len() as u64), None);

        // Skipping forward past hashed bytes invalidates the hash.
        let mut reader = HashingReader::new(Cursor::new(data.to_vec()));
        reader.seek(SeekFrom::Start(4)).unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(reader.finish(data.len() as u64), None);
    }
}
