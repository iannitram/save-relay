//! The console's install target (X21): install a CIA through the 3DS install service (AM) and
//! read the SD card's free space. Console only, like [`crate::ctr_fs`]: it cannot run on a host,
//! so it is checked by building it in the console CI job (#622) and later by the owner (X28).
//!
//! It is the console half of [`crate::install::InstallTarget`]; the behaviour is pinned by X20's
//! tests through that trait. Only SD-card installs, never NAND. Before any byte reaches the
//! install service the CIA's own title id is read from its start ([`crate::ctr_cia`]) and a CIA
//! that is not the title `install.json` named is refused with `InvalidData`: the id in
//! `install.json` is a hint this target checks, not trust. No keys or CIA contents are logged.
//!
//! libctru calls, with their headers (devkitPro `libctru/include/3ds/`):
//! - `amInit`, `amExit`, `AM_GetTitleCount`, `AM_GetTitleList`, `AM_GetTitleInfo`,
//!   `AM_StartCiaInstall`, `AM_FinishCiaInstall`, `AM_CancelCIAInstall`, `AM_TitleEntry`: `services/am.h`.
//! - `FSUSER_GetSdmcArchiveResource`, `FS_ArchiveResource`, `FSFILE_Write`, `FS_WRITE_FLUSH`,
//!   `MEDIATYPE_SD`: `services/fs.h`.

use crate::ctr_cia::{self, Prefix, MAX_PREFIX};
use crate::install::InstallTarget;
use ctru_sys::{
    amExit, amInit, AM_CancelCIAInstall, AM_FinishCiaInstall, AM_GetTitleCount, AM_GetTitleInfo,
    AM_GetTitleList, AM_StartCiaInstall, AM_TitleEntry, FSFILE_Write,
    FSUSER_GetSdmcArchiveResource, FS_ArchiveResource, Handle, FS_WRITE_FLUSH, MEDIATYPE_SD,
    R_FAILED,
};
use std::io::{Error, ErrorKind, Result};

fn failed(what: &str, res: i32) -> Error {
    Error::other(format!("{what} [{res:#010X}]"))
}

fn invalid(what: &str) -> Error {
    Error::new(ErrorKind::InvalidData, what.to_string())
}

/// The AM service while it is initialised, and the CIA install in progress, if any.
pub struct CtrTarget {
    /// The open CIA handle while installing (`AM_StartCiaInstall` .. finish or cancel).
    handle: Option<Handle>,
    /// The title id `install.json` named for the install in progress.
    title_id: u64,
    /// The next write offset in the CIA handle.
    offset: u64,
    /// The CIA's first bytes, held until its own title id has been read and matched.
    held: Vec<u8>,
    /// Whether the CIA's own title id was read and matched `title_id`.
    checked: bool,
}

impl CtrTarget {
    /// Start the AM service (`amInit`); [`Drop`] ends it (`amExit`).
    pub fn new() -> Result<CtrTarget> {
        // SAFETY: amInit has no arguments; it is paired with amExit in Drop, which only runs for
        // a value that exists, that is, after this succeeded.
        let res = unsafe { amInit() };
        if R_FAILED(res) {
            return Err(failed("could not start the install service", res));
        }
        Ok(CtrTarget {
            handle: None,
            title_id: 0,
            offset: 0,
            held: Vec::new(),
            checked: false,
        })
    }

    /// Write `bytes` to the open CIA handle at the current offset (`FSFILE_Write`, flushed).
    fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(handle) = self.handle else {
            return Err(Error::other("no install is in progress"));
        };
        if bytes.is_empty() {
            return Ok(());
        }
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "write chunk exceeds u32::MAX"))?;
        let mut written: u32 = 0;
        // SAFETY: `handle` is the live CIA handle from AM_StartCiaInstall; the pointer and `len`
        // describe `bytes`, which outlives the call; `written` is a valid out pointer.
        let res = unsafe {
            FSFILE_Write(
                handle,
                &mut written,
                self.offset,
                bytes.as_ptr() as *const _,
                len,
                FS_WRITE_FLUSH as u32,
            )
        };
        if R_FAILED(res) {
            return Err(failed("could not write to the install", res));
        }
        if written != len {
            return Err(Error::new(
                ErrorKind::WriteZero,
                "the install service took fewer bytes than were sent",
            ));
        }
        self.offset = self
            .offset
            .checked_add(u64::from(written))
            .ok_or_else(|| invalid("the install is too long"))?;
        Ok(())
    }
}

impl Drop for CtrTarget {
    fn drop(&mut self) {
        // An install left open is abandoned, never half-finished.
        self.cancel();
        // SAFETY: paired with the successful amInit in `new`.
        unsafe { amExit() };
    }
}

impl InstallTarget for CtrTarget {
    /// Free bytes on the SD card: free clusters times the cluster size.
    fn free_bytes(&self) -> Result<u64> {
        // SAFETY: an all-zero FS_ArchiveResource is a valid plain-data value.
        let mut resource: FS_ArchiveResource = unsafe { std::mem::zeroed() };
        // SAFETY: `resource` is a valid out pointer for the call.
        let res = unsafe { FSUSER_GetSdmcArchiveResource(&mut resource) };
        if R_FAILED(res) {
            return Err(failed("could not read the SD card's free space", res));
        }
        u64::from(resource.freeClusters)
            .checked_mul(u64::from(resource.clusterSize))
            .ok_or_else(|| invalid("the SD card's free space overflows"))
    }

    /// The version of `title_id` installed on the SD card, `None` when it is not there.
    fn installed_version(&self, title_id: u64) -> Result<Option<u16>> {
        let mut count: u32 = 0;
        // SAFETY: `count` is a valid out pointer.
        let res = unsafe { AM_GetTitleCount(MEDIATYPE_SD as _, &mut count) };
        if R_FAILED(res) {
            return Err(failed("could not count the installed titles", res));
        }
        if count == 0 {
            return Ok(None);
        }
        let mut ids = vec![0u64; count as usize];
        let mut read: u32 = 0;
        // SAFETY: `ids` holds `count` u64s; `read` is a valid out pointer.
        let res = unsafe { AM_GetTitleList(&mut read, MEDIATYPE_SD as _, count, ids.as_mut_ptr()) };
        if R_FAILED(res) {
            return Err(failed("could not list the installed titles", res));
        }
        ids.truncate(read as usize);
        if !ids.contains(&title_id) {
            return Ok(None);
        }
        let mut wanted = [title_id];
        // SAFETY: an all-zero AM_TitleEntry is a valid plain-data value.
        let mut entry: AM_TitleEntry = unsafe { std::mem::zeroed() };
        // SAFETY: `wanted` holds one id and `entry` has room for one entry, as `1` says.
        let res = unsafe { AM_GetTitleInfo(MEDIATYPE_SD as _, 1, wanted.as_mut_ptr(), &mut entry) };
        if R_FAILED(res) {
            return Err(failed("could not read the installed title", res));
        }
        Ok(Some(entry.version))
    }

    /// Open one CIA install on the SD card (`AM_StartCiaInstall`).
    fn begin(&mut self, title_id: u64) -> Result<()> {
        if self.handle.is_some() {
            return Err(Error::other("an install is already in progress"));
        }
        let mut handle: Handle = 0;
        // SAFETY: `handle` is a valid out pointer; the media type is the SD card, never NAND.
        let res = unsafe { AM_StartCiaInstall(MEDIATYPE_SD as _, &mut handle) };
        if R_FAILED(res) {
            return Err(failed("could not start the install", res));
        }
        self.handle = Some(handle);
        self.title_id = title_id;
        self.offset = 0;
        self.held.clear();
        self.checked = false;
        Ok(())
    }

    /// Append `bytes`. Until the CIA's own title id has been read from its start, the bytes are
    /// held; a CIA that is not the title named is refused before the install service sees it.
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        if self.handle.is_none() {
            return Err(Error::other("no install is in progress"));
        }
        if self.checked {
            return self.write_raw(bytes);
        }
        self.held.extend_from_slice(bytes);
        // Read first, then cap: a chunk that completes the start may itself be large.
        match ctr_cia::title_id(&self.held) {
            Prefix::Need(more) if more > MAX_PREFIX => {
                Err(invalid("the CIA's start is not readable"))
            }
            Prefix::Need(_) => Ok(()),
            Prefix::Unreadable => Err(invalid("the CIA's start is not readable")),
            Prefix::TitleId(id) if id != self.title_id => {
                Err(invalid("the CIA is not the title the install named"))
            }
            Prefix::TitleId(_) => {
                self.checked = true;
                let held = std::mem::take(&mut self.held);
                self.write_raw(&held)
            }
        }
    }

    /// Finish the install (`AM_FinishCiaInstall`), then confirm the named title is installed.
    fn finish(&mut self) -> Result<()> {
        if self.handle.is_none() {
            return Err(Error::other("no install is in progress"));
        }
        if !self.checked {
            return Err(invalid("the CIA ended before its title id could be read"));
        }
        let Some(handle) = self.handle.take() else {
            return Err(Error::other("no install is in progress"));
        };
        // SAFETY: `handle` is the live CIA handle; AM_FinishCiaInstall closes it, and it was
        // taken out of `self` so it is never used again.
        let res = unsafe { AM_FinishCiaInstall(handle) };
        if R_FAILED(res) {
            return Err(failed("could not finish the install", res));
        }
        match self.installed_version(self.title_id)? {
            Some(_) => Ok(()),
            None => Err(invalid(
                "the install finished but the named title is not there",
            )),
        }
    }

    /// Abandon the install in progress (`AM_CancelCIAInstall`); never fails.
    fn cancel(&mut self) {
        self.held.clear();
        if let Some(handle) = self.handle.take() {
            // SAFETY: `handle` is the live CIA handle; AM_CancelCIAInstall closes it, and it was
            // taken out of `self`. The result is ignored: there is nothing left to do on failure.
            let _ = unsafe { AM_CancelCIAInstall(handle) };
        }
    }
}
