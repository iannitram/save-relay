//! Thin, checked wrappers over libctru's FS calls. Console only.
//!
//! Adapted from dwalker109/cloudpoint (MIT licence, Copyright (c) 2026 dwalker109),
//! `cloudpoint_app/src/ctr_fs/fs_user/driver/ffi.rs` at commit
//! 51a71d61b107fa92ed014f0b05f8a7c006f7f851; the full licence text is in `NOTICE`.
//!
//! Changed from Cloudpoint: errors are plain `io::Error` (no anyhow); the archive id is a
//! ctru-sys constant (no ctru-rs); `read_directory` reads until the directory is exhausted
//! (Cloudpoint read one batch of 32, so a bigger folder lost entries); a short read is an
//! error and the caller never sees zero-filled bytes as data; the title icon readers are
//! left out.

use ctru_sys::{
    FSDIR_Close, FSDIR_Read, FSFILE_Close, FSFILE_GetSize, FSFILE_Read, FSFILE_SetSize,
    FSFILE_Write, FSUSER_CloseArchive, FSUSER_ControlArchive, FSUSER_ControlSecureSave,
    FSUSER_CreateDirectory, FSUSER_CreateFile, FSUSER_DeleteFile, FSUSER_OpenArchive,
    FSUSER_OpenDirectory, FSUSER_OpenFile, FS_Archive, FS_DirectoryEntry, FS_Path, Handle,
    ARCHIVE_ACTION_COMMIT_SAVE_DATA, R_FAILED, SECURESAVE_ACTION_DELETE, SECUREVALUE_SLOT_SD,
};
use std::io::{Error, ErrorKind, Result};

fn failed(what: String, res: i32) -> Error {
    Error::other(format!("{what} [{res:#010X}]"))
}

pub(super) fn open_archive(archive_id: u32, path: FS_Path) -> Result<FS_Archive> {
    let mut handle: FS_Archive = 0;
    let res = unsafe { FSUSER_OpenArchive(&mut handle, archive_id as _, path) };
    if R_FAILED(res) {
        return Err(failed(
            format!("could not open archive {archive_id:#x}"),
            res,
        ));
    }
    Ok(handle)
}

pub(super) fn close_archive(handle: FS_Archive) -> Result<()> {
    let res = unsafe { FSUSER_CloseArchive(handle) };
    if R_FAILED(res) {
        return Err(failed("could not close the archive".to_string(), res));
    }
    Ok(())
}

pub(super) fn open_directory(archive: FS_Archive, path: FS_Path) -> Result<Handle> {
    let mut handle: Handle = 0;
    let res = unsafe { FSUSER_OpenDirectory(&mut handle, archive, path) };
    if R_FAILED(res) {
        return Err(failed("could not open a directory".to_string(), res));
    }
    Ok(handle)
}

/// Every entry of an open directory, read in batches until none are left.
pub(super) fn read_directory(handle: Handle) -> Result<Vec<FS_DirectoryEntry>> {
    const BATCH: usize = 32;
    let mut all = Vec::new();
    loop {
        let mut batch: Vec<FS_DirectoryEntry> = vec![unsafe { std::mem::zeroed() }; BATCH];
        let mut read: u32 = 0;
        let res = unsafe { FSDIR_Read(handle, &mut read, BATCH as u32, batch.as_mut_ptr()) };
        if R_FAILED(res) {
            return Err(failed("could not read a directory".to_string(), res));
        }
        if read == 0 {
            return Ok(all);
        }
        batch.truncate(read as usize);
        all.append(&mut batch);
    }
}

pub(super) fn close_directory(handle: Handle) -> Result<()> {
    let res = unsafe { FSDIR_Close(handle) };
    if R_FAILED(res) {
        return Err(failed("could not close a directory".to_string(), res));
    }
    Ok(())
}

pub(super) fn create_directory(archive: FS_Archive, path: FS_Path) -> Result<()> {
    let res = unsafe { FSUSER_CreateDirectory(archive, path, 0) };
    if R_FAILED(res) {
        return Err(failed("could not create a directory".to_string(), res));
    }
    Ok(())
}

pub(super) fn open_file(archive: FS_Archive, path: FS_Path, flags: u32) -> Result<Handle> {
    let mut handle: Handle = 0;
    let res = unsafe { FSUSER_OpenFile(&mut handle, archive, path, flags, 0) };
    if R_FAILED(res) {
        return Err(failed("could not open a file".to_string(), res));
    }
    Ok(handle)
}

pub(super) fn create_file(archive: FS_Archive, path: FS_Path, size: u64) -> Result<()> {
    let res = unsafe { FSUSER_CreateFile(archive, path, 0, size) };
    if R_FAILED(res) {
        return Err(failed("could not create a file".to_string(), res));
    }
    Ok(())
}

pub(super) fn delete_file(archive: FS_Archive, path: FS_Path) -> Result<()> {
    let res = unsafe { FSUSER_DeleteFile(archive, path) };
    if R_FAILED(res) {
        return Err(failed("could not delete a file".to_string(), res));
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes at `offset`. A failed or short read is always an error.
pub(super) fn read_file(handle: Handle, offset: u64, buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let want = u32::try_from(buf.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "read chunk exceeds u32::MAX"))?;
    let mut got: u32 = 0;
    let res = unsafe { FSFILE_Read(handle, &mut got, offset, buf.as_mut_ptr() as *mut _, want) };
    if R_FAILED(res) {
        return Err(failed(
            format!("could not read a file at offset {offset} ({got} of {want} bytes)"),
            res,
        ));
    }
    if got != want {
        return Err(failed(
            format!("short read at offset {offset} ({got} of {want} bytes)"),
            res,
        ));
    }
    Ok(())
}

/// Writes all of `buf` at `offset` with `flags` (e.g. `FS_WRITE_FLUSH`).
pub(super) fn write_file(handle: Handle, offset: u64, buf: &[u8], flags: u32) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let want = u32::try_from(buf.len())
        .map_err(|_| Error::new(ErrorKind::InvalidInput, "write chunk exceeds u32::MAX"))?;
    let mut written: u32 = 0;
    let res = unsafe {
        FSFILE_Write(
            handle,
            &mut written,
            offset,
            buf.as_ptr() as *const _,
            want,
            flags,
        )
    };
    if R_FAILED(res) {
        return Err(failed("could not write a file".to_string(), res));
    }
    if written != want {
        return Err(failed(
            format!("short write ({written} of {want} bytes)"),
            res,
        ));
    }
    Ok(())
}

pub(super) fn file_size(handle: Handle) -> Result<u64> {
    let mut size = 0;
    let res = unsafe { FSFILE_GetSize(handle, &mut size) };
    if R_FAILED(res) {
        return Err(failed("could not read a file's size".to_string(), res));
    }
    Ok(size)
}

pub(super) fn set_file_size(handle: Handle, size: u64) -> Result<()> {
    let res = unsafe { FSFILE_SetSize(handle, size) };
    if R_FAILED(res) {
        return Err(failed("could not resize a file".to_string(), res));
    }
    Ok(())
}

pub(super) fn close_file(handle: Handle) -> Result<()> {
    let res = unsafe { FSFILE_Close(handle) };
    if R_FAILED(res) {
        return Err(failed("could not close a file".to_string(), res));
    }
    Ok(())
}

/// Commits a save data archive: the changes are not on the card until this succeeds.
pub(super) fn commit_archive(archive: FS_Archive) -> Result<()> {
    let res = unsafe {
        FSUSER_ControlArchive(
            archive,
            ARCHIVE_ACTION_COMMIT_SAVE_DATA,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
        )
    };
    if R_FAILED(res) {
        return Err(failed("could not commit the save".to_string(), res));
    }
    Ok(())
}

/// Clears the title's secure value on the SD card, so the game accepts a save written from
/// elsewhere (as Checkpoint and Cloudpoint do). The secure value itself is never synced.
pub(super) fn reset_secure_value(title_id: u64) -> Result<()> {
    let mut input: u64 =
        ((SECUREVALUE_SLOT_SD as u64) << 32) | ((title_id as u32 & 0xffff_ff00) as u64);
    let mut output: u8 = 0;
    let res = unsafe {
        FSUSER_ControlSecureSave(
            SECURESAVE_ACTION_DELETE,
            &mut input as *mut u64 as *mut _,
            8,
            &mut output as *mut u8 as *mut _,
            1,
        )
    };
    if R_FAILED(res) {
        return Err(failed(
            format!("could not reset the secure value of {title_id:016x}"),
            res,
        ));
    }
    Ok(())
}
