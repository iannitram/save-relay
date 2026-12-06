//! A title's save data or extdata archive on the console, through the FS service. Console only.
//!
//! Adapted from dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_app/src/ctr_fs.rs`, `ctr_fs/fs_user.rs` and `ctr_fs/fs_user/driver.rs` at
//! commit 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full licence text is in `NOTICE`.
//!
//! Changed from Cloudpoint: its private `chunktree` dependency (the `Leaf`/`Tree` traits) is
//! gone; the archive gives a plain save-set API instead: [`SaveArchive::list_files`],
//! [`SaveArchive::read_file`], [`SaveArchive::write_file`], [`SaveArchive::delete_file`] and
//! [`SaveArchive::commit`]. Paths are save-relay's `/`-separated relative paths, checked before
//! use. The GBA (FS_PXI) archive, the title icon readers and the logging of every call are left
//! out. Extdata keeps Cloudpoint's rule: it cannot be resized in place, so a file whose size
//! changes is deleted and created again at the new size.

mod ffi;

use crate::ctr_path::{
    extdata_low_id, join_dir_entry, parent_dirs, relative_to_inner, validate_inner,
};
use ctru_sys::{
    fsMakePath, FS_Archive, FS_Path, Handle, ARCHIVE_EXTDATA, ARCHIVE_USER_SAVEDATA,
    FS_ATTRIBUTE_DIRECTORY, FS_OPEN_READ, FS_OPEN_WRITE, FS_WRITE_FLUSH, MEDIATYPE_SD, PATH_ASCII,
    PATH_BINARY,
};
use std::ffi::{c_void, CString};
use std::io::{Error, ErrorKind, Result};

/// Which archive to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    /// An SD-installed title's save data.
    SaveData { title_id: u64 },
    /// An extdata archive on the SD card (never shared extdata).
    ExtData { extdata_id: u64 },
}

/// One file in an archive: its relative path (`a/b.bin`) and size in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveFile {
    pub path: String,
    pub size: u64,
}

/// An open archive. Writes reach the card only after [`SaveArchive::commit`].
#[derive(Debug)]
pub struct SaveArchive {
    kind: ArchiveKind,
    handle: FS_Archive,
}

impl SaveArchive {
    pub fn open(kind: ArchiveKind) -> Result<SaveArchive> {
        let (words, archive_id) = match kind {
            ArchiveKind::SaveData { title_id } => (
                [
                    MEDIATYPE_SD as u32,
                    title_id as u32,
                    (title_id >> 32) as u32,
                ],
                ARCHIVE_USER_SAVEDATA as u32,
            ),
            ArchiveKind::ExtData { extdata_id } => (
                [MEDIATYPE_SD as u32, extdata_low_id(extdata_id)?, 0],
                ARCHIVE_EXTDATA as u32,
            ),
        };
        let path = FS_Path {
            type_: PATH_BINARY,
            size: 12,
            data: words.as_ptr() as *const c_void,
        };
        let handle = ffi::open_archive(archive_id, path)?;
        Ok(SaveArchive { kind, handle })
    }

    pub fn kind(&self) -> ArchiveKind {
        self.kind
    }

    /// Every file in the archive, sorted by path.
    pub fn list_files(&self) -> Result<Vec<ArchiveFile>> {
        let mut out = Vec::new();
        self.walk("/", &mut out)?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    fn walk(&self, dir: &str, out: &mut Vec<ArchiveFile>) -> Result<()> {
        let path = InnerPath::new(dir)?;
        let entries = {
            let handle = Dir::open(self.handle, &path)?;
            ffi::read_directory(handle.0)?
        };
        for entry in entries {
            let len = entry
                .name
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.name.len());
            let name = String::from_utf16(&entry.name[..len])
                .map_err(|_| Error::new(ErrorKind::InvalidData, "a file name is not UTF-16"))?;
            let full = join_dir_entry(dir, &name)?;
            if entry.attributes & FS_ATTRIBUTE_DIRECTORY != 0 {
                self.walk(&full, out)?;
            } else {
                out.push(ArchiveFile {
                    path: full[1..].to_string(),
                    size: entry.fileSize,
                });
            }
        }
        Ok(())
    }

    /// The whole file at `rel`.
    pub fn read_file(&self, rel: &str) -> Result<Vec<u8>> {
        let path = InnerPath::relative(rel)?;
        let file = File::open(self.handle, &path, FS_OPEN_READ as u32)?;
        let size = ffi::file_size(file.0)?;
        let size = usize::try_from(size)
            .map_err(|_| Error::new(ErrorKind::InvalidData, "a save file is too large"))?;
        let mut buf = vec![0u8; size];
        // 256 KiB steps, as Cloudpoint's reader: the console's heap is small.
        const STEP: usize = 256 * 1024;
        let mut offset = 0;
        while offset < size {
            let n = STEP.min(size - offset);
            ffi::read_file(file.0, offset as u64, &mut buf[offset..offset + n])?;
            offset += n;
        }
        Ok(buf)
    }

    /// Writes `data` as the whole file at `rel`, creating it and its folders when missing.
    ///
    /// Note: for [`ArchiveKind::ExtData`], files cannot be resized in place and extdata has no
    /// transactional commit, so changing a file's size deletes and recreates it. Callers should
    /// back up important extdata before overwriting.
    pub fn write_file(&self, rel: &str, data: &[u8]) -> Result<()> {
        let path = InnerPath::relative(rel)?;
        let len = data.len() as u64;
        match File::open(self.handle, &path, FS_OPEN_READ as u32) {
            Ok(file) => {
                let current = ffi::file_size(file.0)?;
                drop(file);
                if current != len {
                    match self.kind {
                        // Save data resizes in place.
                        ArchiveKind::SaveData { .. } => {
                            let file = File::open(self.handle, &path, FS_OPEN_WRITE as u32)?;
                            ffi::set_file_size(file.0, len)?;
                        }
                        // Extdata cannot be resized: delete and create at the new size.
                        ArchiveKind::ExtData { .. } => {
                            ffi::delete_file(self.handle, path.fs_path())?;
                            ffi::create_file(self.handle, path.fs_path(), len)?;
                        }
                    }
                }
            }
            Err(_) => {
                // Missing: create each parent folder, then the file at its size.
                for parent in parent_dirs(path.as_str()) {
                    let dir = InnerPath::new(parent)?;
                    if Dir::open(self.handle, &dir).is_err() {
                        ffi::create_directory(self.handle, dir.fs_path())?;
                    }
                }
                ffi::create_file(self.handle, path.fs_path(), len)?;
            }
        }
        if data.is_empty() {
            return Ok(());
        }
        let file = File::open(self.handle, &path, FS_OPEN_WRITE as u32)?;
        const STEP: usize = 256 * 1024;
        let mut offset = 0;
        while offset < data.len() {
            let n = STEP.min(data.len() - offset);
            ffi::write_file(
                file.0,
                offset as u64,
                &data[offset..offset + n],
                FS_WRITE_FLUSH as u32,
            )?;
            offset += n;
        }
        Ok(())
    }

    pub fn delete_file(&self, rel: &str) -> Result<()> {
        let path = InnerPath::relative(rel)?;
        ffi::delete_file(self.handle, path.fs_path())
    }

    /// Commits a save data archive and clears the title's secure value so the game accepts the
    /// new save. Extdata needs no commit.
    pub fn commit(&self) -> Result<()> {
        if let ArchiveKind::SaveData { title_id } = self.kind {
            ffi::commit_archive(self.handle)?;
            ffi::reset_secure_value(title_id)?;
        }
        Ok(())
    }
}

impl Drop for SaveArchive {
    fn drop(&mut self) {
        if let Err(e) = ffi::close_archive(self.handle) {
            log::warn!("closing a save archive: {e}");
        }
    }
}

/// An open directory handle, closed on drop.
struct Dir(Handle);

impl Dir {
    fn open(archive: FS_Archive, path: &InnerPath) -> Result<Dir> {
        Ok(Dir(ffi::open_directory(archive, path.fs_path())?))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if let Err(e) = ffi::close_directory(self.0) {
            log::warn!("closing a save directory: {e}");
        }
    }
}

/// An open file handle, closed on drop.
struct File(Handle);

impl File {
    fn open(archive: FS_Archive, path: &InnerPath, flags: u32) -> Result<File> {
        Ok(File(ffi::open_file(archive, path.fs_path(), flags)?))
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if let Err(e) = ffi::close_file(self.0) {
            log::warn!("closing a save file: {e}");
        }
    }
}

/// A path inside an archive, as the FS service wants it: ASCII, starting with `/`.
struct InnerPath(CString);

impl InnerPath {
    fn new(inner: &str) -> Result<InnerPath> {
        validate_inner(inner)?;
        CString::new(inner)
            .map(InnerPath)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "a NUL in a save path"))
    }

    /// A save-relay relative path (`a/b.bin`), checked: no empty, `.` or `..` part.
    fn relative(rel: &str) -> Result<InnerPath> {
        InnerPath::new(&relative_to_inner(rel)?)
    }

    fn as_str(&self) -> &str {
        self.0.to_str().unwrap_or("")
    }

    fn fs_path(&self) -> FS_Path {
        unsafe { fsMakePath(PATH_ASCII, self.0.as_ptr() as *const _) }
    }
}
