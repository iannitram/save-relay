//! Handle-relative, no-follow file operations for the game-file engine (docs/assets.md
//! "Destination, checkpoint and publication", #309).
//!
//! Every folder and file the engine touches inside the destination or the state folder is
//! reached one component at a time through a `Dir` handle, and no step follows a link:
//!
//! - **Unix** (Linux, Android, macOS, iOS): `openat`/`mkdirat`/`unlinkat`/`renameat2` relative to
//!   a directory descriptor with `O_NOFOLLOW`, so a symlink swapped in for a component after a
//!   check is still refused when it is opened, and publication is `RENAME_NOREPLACE`
//!   (`RENAME_EXCL` on Apple), with a hard link as the fallback where the file system lacks
//!   it. There is never a replacing rename on the publish path.
//! - **Windows**: there are no handle-relative opens in `std`, so each component is opened with
//!   `FILE_FLAG_OPEN_REPARSE_POINT` and refused if it is a reparse point (symlink, junction,
//!   mount point), and the handle of every folder from the root down is held open without
//!   `FILE_SHARE_DELETE`, so Windows refuses to rename or remove a held folder and replace it
//!   with a junction while a run holds it. Publication is `MoveFileExW` without
//!   `MOVEFILE_REPLACE_EXISTING`. Residual risk: a file *leaf* is opened by path, so a
//!   process that can already write inside the app-private folders could still swap a leaf
//!   between the check and the use; the open itself refuses a reparse point, which closes
//!   the swap-to-link case but not a swap to another regular file.
//!
//! The roots (`dest_dir`, `state_dir`) are what the host chose, so they may themselves sit
//! behind links (`/data/user/0` -> `/data/data` on Android, `/var` on macOS); the engine
//! canonicalizes them once and opens the canonical path. On Linux and Android the folders
//! above a root are crossed with search-only (`O_PATH`) handles and elsewhere in one `open`
//! of the canonical path, because an app sandbox lets the app search but not read-open them.
//!
//! A plain-entry failure (a link or a file where a folder belongs, a link where a file
//! belongs) is `io::ErrorKind::InvalidData`; see [`is_not_plain`].

use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(not(target_os = "horizon"))]
use std::path::Component;
use std::path::{Path, PathBuf};

/// What a directory entry is, without following it.
#[cfg_attr(target_os = "horizon", allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    /// A link (symlink, junction), device, socket or anything else that is not ours to follow.
    Other,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Meta {
    pub kind: Kind,
    pub len: u64,
    /// Hard link count (1 where the platform does not say).
    pub nlink: u64,
    /// Modification time in nanoseconds since 1970, where the platform says and it fits.
    pub mtime_ns: Option<i64>,
}

/// Platform file identity of a plain directory entry (device/volume + inode/file index).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    volume: u64,
    index: u64,
}

#[cfg_attr(target_os = "horizon", allow(dead_code))]
pub(crate) fn not_plain(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{what} is a link, or not the kind of entry that belongs there"),
    )
}

/// A link or the wrong kind of entry stood where a plain folder or file must be.
pub(crate) fn is_not_plain(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData
}

#[cfg_attr(target_os = "horizon", allow(dead_code))]
fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid file name",
        ))
    } else {
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "horizon")))]
mod imp {
    use super::*;
    use rustix::fd::OwnedFd;
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags};
    use rustix::io::Errno;
    use std::os::unix::fs::MetadataExt;

    const DIR_FLAGS: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    fn dir_mode() -> Mode {
        Mode::RWXU
    }
    fn file_mode() -> Mode {
        Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
    }
    fn io_err(error: Errno) -> io::Error {
        error.into()
    }
    fn dir_err(error: Errno) -> io::Error {
        if error == Errno::LOOP || error == Errno::NOTDIR {
            not_plain("a path component")
        } else {
            error.into()
        }
    }
    fn file_err(error: Errno) -> io::Error {
        if error == Errno::LOOP || error == Errno::ISDIR || error == Errno::NXIO {
            not_plain("a file")
        } else {
            error.into()
        }
    }

    pub(crate) struct Dir {
        fd: OwnedFd,
    }

    impl Dir {
        /// Open an existing absolute (canonical) folder, refusing a link at every component.
        pub(crate) fn open(path: &Path) -> io::Result<Dir> {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an absolute folder is required",
                ));
            }
            // Only the last component needs read permission. An app's sandbox usually lets it
            // search (x) but not read (r) the folders above its own (`/data` on Android is
            // 0771 system:system), and a read-open of such an ancestor fails with EACCES. So
            // the ancestors are traversed with a search-only handle where the kernel has one
            // (O_PATH), and elsewhere the canonical path is opened in one call, which needs
            // search permission on each ancestor only. The path is canonical (the engine
            // resolved it once and the roots are the host's own choice), so there is no link
            // to follow above the last component, and O_NOFOLLOW refuses one there.
            let components: Vec<Component> = path.components().collect();
            for component in &components {
                if !matches!(component, Component::RootDir | Component::Normal(_)) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "a canonical folder is required",
                    ));
                }
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let fd = {
                let walk = DIR_FLAGS.difference(OFlags::RDONLY).union(OFlags::PATH);
                let mut fd = fs::open("/", walk, Mode::empty()).map_err(io_err)?;
                let names: Vec<&std::ffi::OsStr> = components
                    .iter()
                    .filter_map(|c| match c {
                        Component::Normal(name) => Some(*name),
                        _ => None,
                    })
                    .collect();
                match names.split_last() {
                    None => fs::open("/", DIR_FLAGS, Mode::empty()).map_err(io_err)?,
                    Some((last, ancestors)) => {
                        for name in ancestors {
                            fd = fs::openat(&fd, *name, walk, Mode::empty()).map_err(dir_err)?;
                        }
                        fs::openat(&fd, *last, DIR_FLAGS, Mode::empty()).map_err(dir_err)?
                    }
                }
            };
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let fd = fs::open(path, DIR_FLAGS, Mode::empty()).map_err(dir_err)?;
            Ok(Dir { fd })
        }

        pub(crate) fn try_clone(&self) -> io::Result<Dir> {
            Ok(Dir {
                fd: self.fd.try_clone()?,
            })
        }

        /// The folder `name` inside this one, created when `create` and missing (the new folder
        /// and this one are then synced). `NotFound` when missing and not `create`.
        pub(crate) fn sub(&self, name: &str, create: bool) -> io::Result<Dir> {
            check_name(name)?;
            let mut created = false;
            if create {
                match fs::mkdirat(&self.fd, name, dir_mode()) {
                    Ok(()) => created = true,
                    Err(e) if e == Errno::EXIST => {}
                    Err(e) => return Err(io_err(e)),
                }
            }
            let fd = fs::openat(&self.fd, name, DIR_FLAGS, Mode::empty()).map_err(dir_err)?;
            if created {
                fs::fsync(&fd).map_err(io_err)?;
                fs::fsync(&self.fd).map_err(io_err)?;
            }
            Ok(Dir { fd })
        }

        // nlink_t differs per platform (see below); the conversion is a no-op on Linux.
        #[allow(clippy::useless_conversion)]
        pub(crate) fn stat(&self, name: &str) -> io::Result<Option<Meta>> {
            check_name(name)?;
            match fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => {
                    let kind = match FileType::from_raw_mode(st.st_mode as _) {
                        FileType::RegularFile => Kind::File,
                        FileType::Directory => Kind::Dir,
                        _ => Kind::Other,
                    };
                    // The field types differ per platform.
                    #[allow(clippy::unnecessary_cast)]
                    let mtime_ns = (st.st_mtime as i64)
                        .checked_mul(1_000_000_000)
                        .and_then(|ns| ns.checked_add(st.st_mtime_nsec as i64));
                    Ok(Some(Meta {
                        kind,
                        mtime_ns,
                        len: st.st_size as u64,
                        // nlink_t is u16 on macOS, u32 on Android, u64 on Linux x86_64.
                        nlink: u64::from(st.st_nlink),
                    }))
                }
                Err(e) if e == Errno::NOENT => Ok(None),
                Err(e) => Err(io_err(e)),
            }
        }

        /// Device + inode of a plain file or folder without following links (`None` when missing
        /// or a link/special file).
        #[allow(clippy::unnecessary_cast)]
        pub(crate) fn file_id(&self, name: &str) -> io::Result<Option<FileId>> {
            check_name(name)?;
            match fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(st) => match FileType::from_raw_mode(st.st_mode as _) {
                    FileType::RegularFile | FileType::Directory => Ok(Some(FileId {
                        volume: st.st_dev as u64,
                        index: st.st_ino as u64,
                    })),
                    _ => Ok(None),
                },
                Err(e) if e == Errno::NOENT => Ok(None),
                Err(e) => Err(io_err(e)),
            }
        }

        fn open_with(&self, name: &str, flags: OFlags) -> io::Result<File> {
            check_name(name)?;
            let fd =
                fs::openat(&self.fd, name, flags | FILE_FLAGS, file_mode()).map_err(file_err)?;
            let file = File::from(fd);
            if !file.metadata()?.is_file() {
                return Err(not_plain("a file"));
            }
            Ok(file)
        }

        /// A new regular file; `AlreadyExists` when the name is taken, by anything.
        pub(crate) fn create_new(&self, name: &str) -> io::Result<File> {
            self.open_with(name, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)
        }

        /// An existing regular file for reading and writing, created when `create`.
        pub(crate) fn open_rw(&self, name: &str, create: bool) -> io::Result<File> {
            let flags = if create {
                OFlags::RDWR | OFlags::CREATE
            } else {
                OFlags::RDWR
            };
            self.open_with(name, flags)
        }

        pub(crate) fn open_read(&self, name: &str) -> io::Result<File> {
            self.open_with(name, OFlags::RDONLY)
        }

        /// Remove a file (or link) entry; a missing name is `NotFound`.
        pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
            check_name(name)?;
            fs::unlinkat(&self.fd, name, AtFlags::empty()).map_err(io_err)
        }

        /// Remove an empty folder entry.
        pub(crate) fn remove_dir(&self, name: &str) -> io::Result<()> {
            check_name(name)?;
            fs::unlinkat(&self.fd, name, AtFlags::REMOVEDIR).map_err(io_err)
        }

        /// The UTF-8 names in this folder (others are skipped: they are not ours).
        pub(crate) fn names(&self) -> io::Result<Vec<String>> {
            Ok(self.list()?.0)
        }

        /// The names in this folder, or `None` when one of them is not UTF-8.
        pub(crate) fn names_if_text(&self) -> io::Result<Option<Vec<String>>> {
            let (names, all) = self.list()?;
            Ok(all.then_some(names))
        }

        /// The UTF-8 names in this folder, and whether those are all its names.
        fn list(&self) -> io::Result<(Vec<String>, bool)> {
            let mut dir = fs::Dir::read_from(&self.fd).map_err(io_err)?;
            let mut names = Vec::new();
            let mut all = true;
            while let Some(entry) = dir.read() {
                let entry = entry.map_err(io_err)?;
                match entry.file_name().to_str() {
                    Ok("." | "..") => {}
                    Ok(name) => names.push(name.to_string()),
                    Err(_) => all = false,
                }
            }
            Ok((names, all))
        }

        pub(crate) fn sync(&self) -> io::Result<()> {
            fs::fsync(&self.fd).map_err(io_err)
        }

        /// The device the folder is on.
        // dev_t is u64 on Linux but i32 on macOS, so the cast is needed off Linux.
        #[allow(clippy::unnecessary_cast)]
        pub(crate) fn device(&self) -> io::Result<u64> {
            Ok(fs::fstat(&self.fd).map_err(io_err)?.st_dev as u64)
        }

        /// Rename within this folder, replacing `to` (only for the library's own state files).
        pub(crate) fn replace(&self, from: &str, to: &str) -> io::Result<()> {
            check_name(from)?;
            check_name(to)?;
            fs::renameat(&self.fd, from, &self.fd, to).map_err(io_err)
        }

        /// Clear every write bit of the file or folder `name` (`locked`), or give its owner
        /// write back (#497). A link is refused, never followed; a mode that already fits is
        /// not written.
        pub(crate) fn set_read_only(&self, name: &str, locked: bool) -> io::Result<()> {
            check_name(name)?;
            let fd = fs::openat(&self.fd, name, OFlags::RDONLY | FILE_FLAGS, Mode::empty())
                .map_err(file_err)?;
            let file = File::from(fd);
            let md = file.metadata()?;
            if !md.is_file() && !md.is_dir() {
                return Err(not_plain("a file"));
            }
            let mode = md.mode() & 0o7777;
            let want = if locked { mode & !0o222 } else { mode | 0o200 };
            if want != mode {
                file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(want))?;
            }
            Ok(())
        }

        /// Move `from` (here) to `to` in `to_dir` without replacing anything: `AlreadyExists`
        /// when the name is taken, and then nothing has moved. Both folders are synced.
        pub(crate) fn publish(&self, from: &str, to_dir: &Dir, to: &str) -> io::Result<()> {
            check_name(from)?;
            check_name(to)?;
            match fs::renameat_with(&self.fd, from, &to_dir.fd, to, RenameFlags::NOREPLACE) {
                Ok(()) => {}
                Err(e) if e == Errno::EXIST => {
                    return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                }
                // The file system or the kernel has no no-replace rename: a hard link fails if
                // the name exists, then the part's own name goes. Never a replacing rename.
                Err(e)
                    if e == Errno::NOSYS
                        || e == Errno::INVAL
                        || e == Errno::NOTSUP
                        || e == Errno::PERM =>
                {
                    match fs::linkat(&self.fd, from, &to_dir.fd, to, AtFlags::empty()) {
                        Ok(()) => {
                            let _ = fs::unlinkat(&self.fd, from, AtFlags::empty());
                        }
                        Err(l) if l == Errno::EXIST => {
                            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
                        }
                        Err(l) => {
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!(
                                    "this file system can neither rename without replacing ({e}) nor hard-link ({l})"
                                ),
                            ));
                        }
                    }
                }
                Err(e) => return Err(io_err(e)),
            }
            fs::fsync(&to_dir.fd).map_err(io_err)?;
            fs::fsync(&self.fd).map_err(io_err)
        }
    }

    /// Hard link count of an open file.
    pub(crate) fn nlink(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.nlink())
    }

    /// Bytes an unprivileged process may still write on the volume that holds `path`.
    pub(crate) fn free_bytes(path: &Path) -> io::Result<u64> {
        let stat = fs::statvfs(path).map_err(io_err)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    pub(crate) fn sync_folder(path: &Path) {
        if let Ok(handle) = File::open(path) {
            let _ = handle.sync_all();
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, GetDiskFreeSpaceExW, GetFileInformationByHandle, MoveFileExW,
        SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
        MOVEFILE_WRITE_THROUGH,
    };

    fn is_reparse(attributes: u32) -> bool {
        attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }

    /// Open a folder without following it, holding it so it cannot be renamed or removed
    /// (no `FILE_SHARE_DELETE`) for as long as the handle lives.
    fn hold(path: &Path) -> io::Result<Arc<File>> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let md = file.metadata()?;
        if !md.is_dir() || is_reparse(md.file_attributes()) {
            return Err(not_plain("a path component"));
        }
        Ok(Arc::new(file))
    }

    fn info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: a zeroed out-structure and a handle that stays open for the call.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info)
        }
    }

    pub(crate) struct Dir {
        path: PathBuf,
        /// This folder's handle last, after those of every folder above it.
        held: Vec<Arc<File>>,
    }

    impl Dir {
        pub(crate) fn open(path: &Path) -> io::Result<Dir> {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "an absolute folder is required",
                ));
            }
            let mut acc = PathBuf::new();
            let mut held = Vec::new();
            for component in path.components() {
                acc.push(component.as_os_str());
                if matches!(component, Component::Normal(_)) {
                    held.push(hold(&acc)?);
                }
            }
            if held.is_empty() {
                held.push(hold(&acc)?);
            }
            Ok(Dir { path: acc, held })
        }

        pub(crate) fn try_clone(&self) -> io::Result<Dir> {
            Ok(Dir {
                path: self.path.clone(),
                held: self.held.clone(),
            })
        }

        pub(crate) fn sub(&self, name: &str, create: bool) -> io::Result<Dir> {
            check_name(name)?;
            let path = self.path.join(name);
            if create {
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
            }
            let mut held = self.held.clone();
            held.push(hold(&path)?);
            Ok(Dir { path, held })
        }

        pub(crate) fn stat(&self, name: &str) -> io::Result<Option<Meta>> {
            check_name(name)?;
            match std::fs::symlink_metadata(self.path.join(name)) {
                Ok(md) => {
                    let kind = if md.file_type().is_symlink() || is_reparse(md.file_attributes()) {
                        Kind::Other
                    } else if md.is_dir() {
                        Kind::Dir
                    } else if md.is_file() {
                        Kind::File
                    } else {
                        Kind::Other
                    };
                    Ok(Some(Meta {
                        kind,
                        len: md.len(),
                        nlink: 1,
                        mtime_ns: md
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .and_then(|t| i64::try_from(t.as_nanos()).ok()),
                    }))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }

        /// Volume serial + file index of a plain file or folder without following reparse points
        /// (`None` when missing or a reparse point).
        pub(crate) fn file_id(&self, name: &str) -> io::Result<Option<FileId>> {
            check_name(name)?;
            let file = match std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))
            {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let info = info(&file)?;
            if is_reparse(info.dwFileAttributes) {
                return Ok(None);
            }
            Ok(Some(FileId {
                volume: u64::from(info.dwVolumeSerialNumber),
                index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            }))
        }

        fn open_with(&self, name: &str, options: &mut std::fs::OpenOptions) -> io::Result<File> {
            check_name(name)?;
            let file = options
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))?;
            let md = file.metadata()?;
            if !md.is_file() || is_reparse(md.file_attributes()) {
                return Err(not_plain("a file"));
            }
            Ok(file)
        }

        pub(crate) fn create_new(&self, name: &str) -> io::Result<File> {
            self.open_with(
                name,
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true),
            )
        }

        pub(crate) fn open_rw(&self, name: &str, create: bool) -> io::Result<File> {
            self.open_with(
                name,
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(create),
            )
        }

        pub(crate) fn open_read(&self, name: &str) -> io::Result<File> {
            self.open_with(name, std::fs::OpenOptions::new().read(true))
        }

        pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
            check_name(name)?;
            std::fs::remove_file(self.path.join(name))
        }

        pub(crate) fn remove_dir(&self, name: &str) -> io::Result<()> {
            check_name(name)?;
            std::fs::remove_dir(self.path.join(name))
        }

        pub(crate) fn names(&self) -> io::Result<Vec<String>> {
            Ok(self.list()?.0)
        }

        /// The names in this folder, or `None` when one of them is not valid UTF-16.
        pub(crate) fn names_if_text(&self) -> io::Result<Option<Vec<String>>> {
            let (names, all) = self.list()?;
            Ok(all.then_some(names))
        }

        fn list(&self) -> io::Result<(Vec<String>, bool)> {
            let mut names = Vec::new();
            let mut all = true;
            for entry in std::fs::read_dir(&self.path)? {
                match entry?.file_name().into_string() {
                    Ok(name) => names.push(name),
                    Err(_) => all = false,
                }
            }
            Ok((names, all))
        }

        /// Windows has no folder `fsync` through `std`; NTFS journals its metadata.
        pub(crate) fn sync(&self) -> io::Result<()> {
            Ok(())
        }

        pub(crate) fn device(&self) -> io::Result<u64> {
            let held = self.held.last().expect("a folder holds its own handle");
            Ok(u64::from(info(held)?.dwVolumeSerialNumber))
        }

        pub(crate) fn replace(&self, from: &str, to: &str) -> io::Result<()> {
            check_name(from)?;
            check_name(to)?;
            std::fs::rename(self.path.join(from), self.path.join(to))
        }

        /// Set or clear the read-only attribute of the file or folder `name` (#497) through a
        /// handle that does not follow a reparse point; a link is refused.
        pub(crate) fn set_read_only(&self, name: &str, locked: bool) -> io::Result<()> {
            check_name(name)?;
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))?;
            let attributes = info(&file)?.dwFileAttributes;
            if is_reparse(attributes) {
                return Err(not_plain("a file"));
            }
            let mut want = if locked {
                attributes | FILE_ATTRIBUTE_READONLY
            } else {
                attributes & !FILE_ATTRIBUTE_READONLY
            };
            if want == attributes {
                return Ok(());
            }
            // Zero would mean "leave as it is"; zero times do mean that.
            if want == 0 {
                want = FILE_ATTRIBUTE_NORMAL;
            }
            let basic = FILE_BASIC_INFO {
                CreationTime: 0,
                LastAccessTime: 0,
                LastWriteTime: 0,
                ChangeTime: 0,
                FileAttributes: want,
            };
            // SAFETY: a handle that stays open and a structure of the size given, both living
            // through the call.
            let set = unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as HANDLE,
                    FileBasicInfo,
                    std::ptr::from_ref(&basic).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(crate) fn publish(&self, from: &str, to_dir: &Dir, to: &str) -> io::Result<()> {
            use std::os::windows::ffi::OsStrExt;
            check_name(from)?;
            check_name(to)?;
            let wide = |path: PathBuf| -> Vec<u16> {
                path.as_os_str().encode_wide().chain(Some(0)).collect()
            };
            let source = wide(self.path.join(from));
            let target = wide(to_dir.path.join(to));
            // Flag 0 for replacing: the move fails if the target exists. No copy across volumes.
            // SAFETY: both are NUL-terminated wide strings that live through the call.
            let moved =
                unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), MOVEFILE_WRITE_THROUGH) };
            if moved == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    pub(crate) fn nlink(file: &File) -> io::Result<u64> {
        Ok(u64::from(info(file)?.nNumberOfLinks))
    }

    /// Bytes this user may still write on the volume that holds the folder `path` (quotas
    /// included: the figure is the caller's, not the volume's).
    pub(crate) fn free_bytes(path: &Path) -> io::Result<u64> {
        use std::os::windows::ffi::OsStrExt;
        // A trailing separator, so a volume root or share is read as a folder.
        let wide: Vec<u16> = path
            .join("")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut free = 0u64;
        // SAFETY: a NUL-terminated wide string and one out-value that live through the call;
        // the two totals are not asked for.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }

    pub(crate) fn sync_folder(_path: &Path) {}
}

/// The 3DS (`horizon`): rustix has no support for it, and the console app never installs game
/// files (it syncs saves through `ctr_fs`), so every operation says `Unsupported`.
#[cfg(not(any(all(unix, not(target_os = "horizon")), windows)))]
mod imp {
    use super::*;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "game-file installs are not supported on this platform",
        ))
    }

    pub(crate) struct Dir;

    #[allow(clippy::unused_self)]
    impl Dir {
        pub(crate) fn open(_path: &Path) -> io::Result<Dir> {
            unsupported()
        }
        pub(crate) fn try_clone(&self) -> io::Result<Dir> {
            unsupported()
        }
        pub(crate) fn sub(&self, _name: &str, _create: bool) -> io::Result<Dir> {
            unsupported()
        }
        pub(crate) fn stat(&self, _name: &str) -> io::Result<Option<Meta>> {
            unsupported()
        }
        pub(crate) fn file_id(&self, _name: &str) -> io::Result<Option<FileId>> {
            unsupported()
        }
        pub(crate) fn create_new(&self, _name: &str) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn open_rw(&self, _name: &str, _create: bool) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn open_read(&self, _name: &str) -> io::Result<File> {
            unsupported()
        }
        pub(crate) fn unlink(&self, _name: &str) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn remove_dir(&self, _name: &str) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn names(&self) -> io::Result<Vec<String>> {
            unsupported()
        }
        pub(crate) fn names_if_text(&self) -> io::Result<Option<Vec<String>>> {
            unsupported()
        }
        pub(crate) fn sync(&self) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn device(&self) -> io::Result<u64> {
            unsupported()
        }
        pub(crate) fn replace(&self, _from: &str, _to: &str) -> io::Result<()> {
            unsupported()
        }
        pub(crate) fn publish(&self, _from: &str, _to_dir: &Dir, _to: &str) -> io::Result<()> {
            unsupported()
        }
        /// No game files are installed here, so there is nothing to lock.
        pub(crate) fn set_read_only(&self, _name: &str, _locked: bool) -> io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn nlink(_file: &File) -> io::Result<u64> {
        unsupported()
    }

    pub(crate) fn free_bytes(_path: &Path) -> io::Result<u64> {
        unsupported()
    }

    pub(crate) fn sync_folder(_path: &Path) {}
}

pub(crate) use imp::{nlink, sync_folder, Dir};

/// Free bytes on the volume of `path`, asked of the nearest folder that exists (a plan runs
/// before the folders are made). `None` when the system does not say: the caller then checks
/// nothing, and a full disk still surfaces as the write error it is.
pub(crate) fn free_bytes_near(path: &Path) -> Option<u64> {
    let absolute = std::path::absolute(path).ok()?;
    absolute
        .ancestors()
        .find(|folder| folder.is_dir())
        .and_then(|folder| imp::free_bytes(folder).ok())
}

/// A write that failed because the volume (or the user's quota on it) is full.
pub(crate) fn is_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// Largest small state file read (`session.json`, a checkpoint).
pub(crate) const SMALL_MAX: usize = 64 * 1024;

impl Dir {
    /// A small file's bytes, `None` when it does not exist. A link or non-file is
    /// `is_not_plain`; a file over `max` bytes is `InvalidData` too.
    pub(crate) fn read_small(&self, name: &str, max: usize) -> io::Result<Option<Vec<u8>>> {
        let file = match self.open_read(name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(max as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file too long"));
        }
        Ok(Some(bytes))
    }

    /// Crash-safe replacement of one of the library's own files: write a temporary name, sync
    /// it, rename over the target, sync the folder.
    pub(crate) fn write_atomic(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let temp = format!("{name}.tmp");
        match self.unlink(&temp) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut file = self.create_new(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        self.replace(&temp, name)?;
        self.sync()
    }

    /// `unlink` that treats a missing name as done.
    pub(crate) fn remove(&self, name: &str) -> io::Result<()> {
        match self.unlink(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// `canonicalize` for a path whose tail may not exist yet: the longest existing prefix is
/// resolved, the rest appended. Used to compare roots before anything is created.
pub(crate) fn resolve_lenient(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut missing = Vec::new();
    let mut probe = absolute.as_path();
    loop {
        match std::fs::canonicalize(probe) {
            Ok(mut resolved) => {
                resolved.extend(missing.iter().rev());
                return Ok(resolved);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match (probe.parent(), probe.file_name()) {
                    (Some(parent), Some(name)) => {
                        missing.push(name.to_os_string());
                        probe = parent;
                    }
                    _ => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// `create_dir_all` that then syncs the parent of every folder it made, so none of them can
/// vanish after the call returns.
pub(crate) fn create_dir_all_synced(path: &Path) -> io::Result<()> {
    let mut made = Vec::new();
    let mut probe = path;
    while !probe.exists() {
        made.push(probe.to_path_buf());
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent,
            _ => break,
        }
    }
    std::fs::create_dir_all(path)?;
    for folder in made.iter().rev() {
        sync_folder(folder);
        if let Some(parent) = folder.parent() {
            sync_folder(parent);
        }
    }
    Ok(())
}

#[cfg(test)]
mod free_space_tests {
    use super::*;

    #[test]
    #[cfg_attr(
        miri,
        ignore = "Miri has no statfs syscall, so free_bytes_near cannot ask the file system"
    )]
    fn free_space_is_reported_for_a_folder_and_for_one_not_made_yet() {
        let here = std::env::temp_dir();
        let free = free_bytes_near(&here).expect("this system reports free space");
        assert!(free > 0);
        // A plan asks before the folders exist: the nearest existing folder answers.
        let later = here
            .join(format!("sr-free-{}", std::process::id()))
            .join("not/made/yet");
        assert!(!later.exists());
        assert!(free_bytes_near(&later).is_some());
    }

    #[test]
    fn a_full_volume_is_told_apart_from_other_write_errors() {
        // ERROR_DISK_FULL on Windows, ENOSPC elsewhere: what a write to a full volume returns.
        let full = io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 });
        assert!(is_full(&full), "{full:?}");
        assert!(is_full(&io::Error::from(io::ErrorKind::QuotaExceeded)));
        assert!(!is_full(&io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(!is_full(&not_plain("a file")));
    }
}

#[cfg(all(test, any(unix, windows)))]
mod read_only_tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path =
                std::env::temp_dir().join(format!("sr-fsx-ro-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }
        fn dir(&self) -> Dir {
            Dir::open(&std::fs::canonicalize(&self.0).unwrap()).unwrap()
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read_only(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .readonly()
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot open a folder by handle (O_PATH)")]
    fn a_file_and_a_folder_are_locked_and_unlocked_by_name() {
        let root = Scratch::new("plain");
        std::fs::write(root.0.join("file"), b"x").unwrap();
        std::fs::create_dir(root.0.join("folder")).unwrap();
        let dir = root.dir();
        for name in ["file", "folder"] {
            let path = root.0.join(name);
            assert!(!read_only(&path), "{name}");
            // Twice each: one that already fits is left as it is.
            for locked in [true, true, false, false] {
                dir.set_read_only(name, locked).unwrap();
                assert_eq!(read_only(&path), locked, "{name}");
            }
        }
        assert_eq!(std::fs::read(root.0.join("file")).unwrap(), b"x");
        assert!(dir.set_read_only("missing", true).is_err());
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot open a folder by handle (O_PATH)")]
    fn a_link_is_never_locked_and_its_target_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = Scratch::new("link");
        let target = root.0.join("target");
        std::fs::write(&target, b"x").unwrap();
        std::os::unix::fs::symlink(&target, root.0.join("link")).unwrap();
        let mode = || std::fs::metadata(&target).unwrap().permissions().mode();
        let before = mode();
        let dir = root.dir();
        for locked in [true, false] {
            let error = dir.set_read_only("link", locked).unwrap_err();
            assert!(is_not_plain(&error), "{error:?}");
            assert_eq!(mode(), before);
        }
        dir.set_read_only("target", true).unwrap();
        assert_eq!(mode() & 0o222, 0);
        dir.set_read_only("target", false).unwrap();
        assert_eq!(mode() & 0o222, 0o200);
    }

    /// A junction needs no privilege to make, unlike a Windows symlink.
    #[cfg(windows)]
    #[test]
    fn a_junction_is_never_locked_and_its_target_keeps_its_attribute() {
        let root = Scratch::new("junction");
        let target = root.0.join("target");
        std::fs::create_dir(&target).unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.0.join("link"))
            .arg(&target)
            .output()
            .unwrap();
        if !made.status.success() {
            eprintln!("cannot make a junction here; skipped");
            return;
        }
        let dir = root.dir();
        for locked in [true, false] {
            let error = dir.set_read_only("link", locked).unwrap_err();
            assert!(is_not_plain(&error), "{error:?}");
            assert!(!read_only(&target));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot open a folder by handle (O_PATH)")]
    fn a_name_that_is_not_text_makes_the_listing_incomplete() {
        use std::os::unix::ffi::OsStrExt;
        let root = Scratch::new("names");
        std::fs::write(root.0.join("plain"), b"x").unwrap();
        let dir = root.dir();
        assert_eq!(
            dir.names_if_text().unwrap(),
            Some(vec!["plain".to_string()])
        );
        let odd = std::ffi::OsStr::from_bytes(b"odd-\xff");
        std::fs::write(root.0.join(odd), b"x").unwrap();
        assert_eq!(dir.names_if_text().unwrap(), None);
        assert_eq!(dir.names().unwrap(), ["plain"]);
    }
}
