//! The console's install core (#728, X20/X21): install a published game on the 3DS from a cloud.
//!
//! The 3DS cannot use `gamefiles::engine` (it needs Unix file calls the console does not have), so
//! this is a small installer of its own over the same [`GameSource`] trait the three clouds (and
//! the `MirrorSource` that reads "either cloud", X14) already implement. It:
//!
//! 1. reads the game's [`plan`] from `game-files/<app>/3ds/manifest.json` (the "complete" marker,
//!    written last, X16) and `game-files/<app>/3ds/files/install.json` (the document X16 writes),
//!    checks the installed version and the SD card's room before fetching a byte;
//! 2. downloads each piece to `staging/<name>.part`, resuming from whatever is already on the
//!    card, and checks its SHA-256 before it is trusted;
//! 3. once every piece is verified on the card, opens the console's install service ([`InstallTarget`],
//!    X21), streams the pieces in order, and deletes them on success.
//!
//! A dropped connection keeps the `.part` for the next run; a wrong hash removes it; a failed
//! `write` or `finish` cancels the one install and keeps the verified pieces; a set `stop` ends the
//! run `Cancelled` at a piece boundary with the pieces kept. Nothing here logs game bytes.
//!
//! Host-testable only: the real console install service (libctru's FS/title install) is a separate
//! issue, and no console run is claimed. Invented bytes only.

use save_relay::gamefiles::{self, GameSource, HostOs, MANIFEST_MAX_BYTES};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Room the installer keeps free on the SD card beyond the game, in bytes (the comment of the
/// install service and the game's own future saves). `need_bytes` adds it to the pieces and the
/// installed size.
pub const FREE_MARGIN: u64 = 8 * 1024 * 1024;

/// The format of the `install.json` document this reads (X16).
const INSTALL_DOC_FORMAT: u32 = 1;

/// The range length one piece is fetched in, in bytes. Kept small on purpose: the console's heap
/// is tiny and one request's answer is held whole, so a small range bounds that memory and makes
/// the download checkpoint often. The pieces a 3DS game publishes are themselves small.
pub const DEFAULT_CHUNK: u64 = 256 * 1024;

/// The buffer a verified piece is read in when it is streamed into the install service, in bytes.
const COPY_BUFFER: usize = 16 * 1024;

/// The longest `install.json` this reads (it lists pieces and their hashes, never the payload).
const INSTALL_DOC_MAX_BYTES: usize = 256 * 1024;

/// What the console's install service is, from the installer's side (X21).
///
/// The real implementation (libctru: free space on `sdmc:`, the installed title version, and a
/// CIA streamed into the title install service) is a separate issue; this trait is the seam the
/// host tests stand in for it.
pub trait InstallTarget {
    /// Free bytes on the SD card.
    fn free_bytes(&self) -> io::Result<u64>;
    /// The installed version of `title_id`, or `None` when it is not installed.
    fn installed_version(&self, title_id: u64) -> io::Result<Option<u16>>;
    /// Begin one CIA install for `title_id`.
    fn begin(&mut self, title_id: u64) -> io::Result<()>;
    /// Append `bytes` to the install in progress.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Finish the install in progress.
    fn finish(&mut self) -> io::Result<()>;
    /// Abandon the install in progress. Never fails.
    fn cancel(&mut self);
}

/// What installing `app_id` amounts to, from the documents alone: nothing is fetched or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The title id the `install.json` names.
    pub title_id: u64,
    /// The version the `install.json` names.
    pub version: u16,
    /// The sum of the piece sizes: the bytes the installer downloads.
    pub download_bytes: u64,
    /// The bytes the install service writes when the CIA is installed (the document's
    /// `install_bytes`, typically the pieces plus the CIA's headers).
    pub install_bytes: u64,
    /// The room the SD card must have: `download_bytes + install_bytes + FREE_MARGIN`.
    pub need_bytes: u64,
    /// The number of pieces.
    pub pieces: usize,
}

/// Why an install did not finish, or would not start. `PartialEq` so a caller (and the tests) can
/// pin it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    /// The game has no `3ds/manifest.json` on the service: it was never published completely.
    NotPublished,
    /// The SD card does not have `need` bytes free (it has `have`). Nothing was fetched.
    NoSpace { need: u64, have: u64 },
    /// `version` or newer of the title is already installed. Nothing was fetched.
    AlreadyInstalled { version: u16 },
    /// A downloaded `piece` failed its SHA-256 check; its `.part` was removed.
    Corrupt { piece: String },
    /// The caller set `stop`; the verified pieces were kept for the next run.
    Cancelled,
    /// The service failed (the message is save-relay's error, no game bytes). A `.part` in flight
    /// was kept.
    Source(String),
    /// The console's install service failed. The one install was cancelled and the verified
    /// pieces were kept.
    Target(String),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstallError::NotPublished => write!(f, "the game is not published for the 3DS"),
            InstallError::NoSpace { need, have } => write!(
                f,
                "not enough room on the SD card: need {need} bytes, have {have}"
            ),
            InstallError::AlreadyInstalled { version } => {
                write!(f, "version {version} or newer is already installed")
            }
            InstallError::Corrupt { piece } => {
                write!(f, "the piece {piece} failed its SHA-256 check")
            }
            InstallError::Cancelled => write!(f, "the install was cancelled"),
            InstallError::Source(msg) => write!(f, "the service failed: {msg}"),
            InstallError::Target(msg) => write!(f, "the install service failed: {msg}"),
        }
    }
}

impl std::error::Error for InstallError {}

/// Which half of the work a [`Progress`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Downloading,
    Installing,
}

/// One progress report, handed to the caller's `progress` callback after each chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    /// The piece in flight, 1-based.
    pub piece: usize,
    /// How many pieces there are.
    pub pieces: usize,
    /// Bytes handled so far in this phase.
    pub bytes_done: u64,
    /// The payload's total size (`Plan::download_bytes`), whatever the phase.
    pub bytes_total: u64,
    pub phase: Phase,
}

/// One piece of the `install.json` document (X16): a file under `.../files/`, its size and hash.
#[derive(Debug, Deserialize)]
struct InstallPiece {
    name: String,
    size: u64,
    sha256: String,
}

/// The `install.json` document (X16, format 1).
#[derive(Debug, Deserialize)]
struct InstallDoc {
    format: u32,
    title_id: String,
    version: u16,
    install_bytes: u64,
    pieces: Vec<InstallPiece>,
}

/// What installing `app_id` would do: read the documents, check the installed version and the
/// room on the SD card. Nothing is fetched and nothing is written; `target` is only queried.
pub fn plan(
    source: &dyn GameSource,
    app_id: &str,
    target: &dyn InstallTarget,
) -> Result<Plan, InstallError> {
    prepare(source, app_id, target).map(|(plan, _)| plan)
}

/// Install `app_id` from `source` into `target`, staging downloads under `staging`.
///
/// The plan's checks run first, before any piece is fetched. Then each piece is downloaded to
/// `staging/<name>.part` (resuming from the bytes already there) and checked against its SHA-256;
/// once every piece is verified on the card, `target`'s install is begun and the pieces are
/// streamed in order. `stop` ends the run `Cancelled` at the next piece boundary; `progress` is
/// called after each chunk. On success the pieces are deleted and the [`Plan`] is returned.
pub fn install(
    source: &dyn GameSource,
    app_id: &str,
    staging: &Path,
    target: &mut dyn InstallTarget,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Result<Plan, InstallError> {
    install_with_chunk(
        source,
        app_id,
        staging,
        DEFAULT_CHUNK,
        target,
        stop,
        progress,
    )
}

/// Install with a caller-selected range size. A zero-sized range is clamped to one byte.
pub fn install_with_chunk(
    source: &dyn GameSource,
    app_id: &str,
    staging: &Path,
    chunk: u64,
    target: &mut dyn InstallTarget,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(&Progress),
) -> Result<Plan, InstallError> {
    let (plan, pieces) = prepare(source, app_id, target)?;
    let mut session = Session {
        source,
        target,
        app_id,
        staging,
        title_id: plan.title_id,
        pieces_total: plan.pieces,
        bytes_total: plan.download_bytes,
        progress,
        bytes_in: 0,
        bytes_out: 0,
        chunk: chunk.max(1),
    };
    session.download_all(&pieces, stop)?;
    // A stop that arrived during the last download still cancels, before anything is installed.
    if stop.load(Ordering::Relaxed) {
        return Err(InstallError::Cancelled);
    }
    session.stream(&pieces)?;
    session.clean_up(&pieces);
    log::info!("3ds install complete: title {:#018x}", plan.title_id);
    Ok(plan)
}

/// The state one install carries while it runs.
struct Session<'a> {
    source: &'a dyn GameSource,
    target: &'a mut dyn InstallTarget,
    app_id: &'a str,
    staging: &'a Path,
    title_id: u64,
    pieces_total: usize,
    bytes_total: u64,
    progress: &'a mut dyn FnMut(&Progress),
    /// Payload bytes now verified on the card.
    bytes_in: u64,
    /// Bytes handed to the install service so far.
    bytes_out: u64,
    chunk: u64,
}

impl Session<'_> {
    /// Download every piece, in order, resuming each. A `.part` already verified as `<name>` is
    /// skipped. `stop` is checked only at piece boundaries, so a piece in flight finishes first.
    fn download_all(
        &mut self,
        pieces: &[InstallPiece],
        stop: &AtomicBool,
    ) -> Result<(), InstallError> {
        for (index, piece) in pieces.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                log::info!("3ds install: stop requested at piece {}", index + 1);
                return Err(InstallError::Cancelled);
            }
            let final_path = self.staging.join(&piece.name);
            if final_path.is_file() {
                // Kept from an earlier run: trust it only if it still has the piece's size and
                // SHA-256; anything else is removed and fetched again.
                if staged_piece_is_intact(&final_path, piece) {
                    self.bytes_in = self.bytes_in.saturating_add(piece.size);
                    continue;
                }
                fs::remove_file(&final_path).map_err(target_error)?;
            }
            self.download_piece(piece, index)?;
        }
        Ok(())
    }

    /// Download one piece to `staging/<name>.part` in configured byte ranges, hashing as it goes,
    /// then rename it to `staging/<name>` when the hash matches. A mismatch removes the `.part`;
    /// a source error keeps it.
    fn download_piece(&mut self, piece: &InstallPiece, index: usize) -> Result<(), InstallError> {
        fs::create_dir_all(self.staging).map_err(target_error)?;
        let part_path = self.staging.join(format!("{}.part", piece.name));
        let final_path = self.staging.join(&piece.name);

        let mut hash = Sha256::new();
        let mut have = match fs::metadata(&part_path) {
            Ok(meta) => meta.len(),
            Err(_) => 0,
        };
        if have > piece.size {
            // A stale or oversized partial cannot be resumed from: start it over.
            fs::remove_file(&part_path).map_err(target_error)?;
            have = 0;
        }
        // The resumed prefix counts as done.
        self.bytes_in = self.bytes_in.saturating_add(have);
        if have > 0 {
            let mut file = File::open(&part_path).map_err(target_error)?;
            let mut buf = vec![0u8; COPY_BUFFER];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => hash.update(&buf[..n]),
                    Err(err) => return Err(target_error(err)),
                }
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_path)
            .map_err(target_error)?;

        while have < piece.size {
            let remaining = piece.size - have;
            let want = remaining.min(self.chunk);
            let path = gamefiles::remote_file_path(self.app_id, HostOs::Threeds, &piece.name);
            let answer = self
                .source
                .fetch(&path, have, want)
                .map_err(|err| InstallError::Source(err.to_string()))?;
            // A resume must be answered with the bytes from `have`: anything else (a refusal's
            // error page, the whole file again, an encoded body) is a source error, and the
            // `.part` stays for a later resume.
            let starts_here = |range: &str| range.trim().starts_with(&format!("bytes {have}-"));
            let range_ok = if have == 0 {
                // A 200 is the whole file; a 206 must say it starts at the beginning.
                answer.status == 200
                    || (answer.status == 206
                        && answer.content_range.as_deref().is_none_or(starts_here))
            } else {
                answer.status == 206 && answer.content_range.as_deref().is_some_and(starts_here)
            };
            let plain = answer.content_encoding.as_deref().is_none_or(|encoding| {
                let encoding = encoding.trim();
                encoding.is_empty() || encoding.eq_ignore_ascii_case("identity")
            });
            if !range_ok || !plain {
                return Err(InstallError::Source(format!(
                    "the service did not answer the range for {path} as asked (status {})",
                    answer.status
                )));
            }
            let body = answer.body;
            if body.is_empty() {
                return Err(InstallError::Source(format!(
                    "the service sent no bytes for {path}"
                )));
            }
            let take = usize::try_from(remaining)
                .map_or(body.len(), |remaining| body.len().min(remaining));
            file.write_all(&body[..take]).map_err(target_error)?;
            hash.update(&body[..take]);
            have += take as u64;
            self.bytes_in += take as u64;
            let report = Progress {
                piece: index + 1,
                pieces: self.pieces_total,
                bytes_done: self.bytes_in,
                bytes_total: self.bytes_total,
                phase: Phase::Downloading,
            };
            (self.progress)(&report);
        }
        file.flush().map_err(target_error)?;
        drop(file);

        let got = format!("{:x}", hash.finalize());
        if !got.eq_ignore_ascii_case(&piece.sha256) {
            let _ = fs::remove_file(&part_path);
            log::warn!("3ds install: piece {} failed its SHA-256 check", piece.name);
            return Err(InstallError::Corrupt {
                piece: piece.name.clone(),
            });
        }
        fs::rename(&part_path, &final_path).map_err(target_error)?;
        Ok(())
    }

    /// Begin the one install and stream every verified piece, in order, into it.
    fn stream(&mut self, pieces: &[InstallPiece]) -> Result<(), InstallError> {
        self.target.begin(self.title_id).map_err(target_error)?;
        for (index, piece) in pieces.iter().enumerate() {
            let path = self.staging.join(&piece.name);
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(err) => return self.fail(err),
            };
            let mut buf = vec![0u8; COPY_BUFFER];
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) => return self.fail(err),
                };
                if let Err(err) = self.target.write(&buf[..n]) {
                    return self.fail(err);
                }
                self.bytes_out += n as u64;
                let report = Progress {
                    piece: index + 1,
                    pieces: self.pieces_total,
                    bytes_done: self.bytes_out,
                    bytes_total: self.bytes_total,
                    phase: Phase::Installing,
                };
                (self.progress)(&report);
            }
        }
        if let Err(err) = self.target.finish() {
            return self.fail(err);
        }
        Ok(())
    }

    /// Cancel the one install exactly once and return the `Target` error.
    fn fail(&mut self, err: io::Error) -> Result<(), InstallError> {
        self.target.cancel();
        Err(target_error(err))
    }

    /// Delete the verified pieces after a successful install.
    fn clean_up(&self, pieces: &[InstallPiece]) {
        for piece in pieces {
            let path = self.staging.join(&piece.name);
            if let Err(err) = fs::remove_file(&path) {
                if err.kind() != io::ErrorKind::NotFound {
                    log::warn!("3ds install: could not remove piece {}", piece.name);
                }
            }
        }
    }
}

/// Read the layout, the `install.json`, and check the version and the room. Returns the plan and
/// the pieces, so `install` need not read the document twice.
fn prepare(
    source: &dyn GameSource,
    app_id: &str,
    target: &dyn InstallTarget,
) -> Result<(Plan, Vec<InstallPiece>), InstallError> {
    // The manifest is written last (X16): its absence means the game is not published completely.
    let manifest_path = gamefiles::remote_manifest_path(app_id, HostOs::Threeds);
    match source.read_bounded(&manifest_path, MANIFEST_MAX_BYTES) {
        Ok(_) => {}
        Err(save_relay::Error::NotFound(_)) => return Err(InstallError::NotPublished),
        Err(err) => return Err(InstallError::Source(err.to_string())),
    }

    let doc_path = gamefiles::remote_file_path(app_id, HostOs::Threeds, "install.json");
    let bytes = match source.read_bounded(&doc_path, INSTALL_DOC_MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(save_relay::Error::NotFound(_)) => return Err(InstallError::NotPublished),
        Err(err) => return Err(InstallError::Source(err.to_string())),
    };
    let doc: InstallDoc = serde_json::from_slice(&bytes)
        .map_err(|err| InstallError::Source(format!("install.json is not valid: {err}")))?;
    if doc.format != INSTALL_DOC_FORMAT {
        return Err(InstallError::Source(format!(
            "install.json format {} is not supported",
            doc.format
        )));
    }

    let title_id = parse_title_id(&doc.title_id)?;
    let mut names = std::collections::HashSet::new();
    for piece in &doc.pieces {
        check_piece_name(&piece.name)?;
        // The SD card is FAT: names that differ only in case are the same file.
        if !names.insert(piece.name.to_ascii_lowercase()) {
            return Err(InstallError::Source(format!(
                "install.json names the piece {:?} twice",
                piece.name
            )));
        }
    }

    // Saturating: a sum that overflows is far past any card, so it answers NoSpace below.
    let download_bytes: u64 = doc
        .pieces
        .iter()
        .fold(0u64, |total, piece| total.saturating_add(piece.size));
    let need_bytes = download_bytes
        .saturating_add(doc.install_bytes)
        .saturating_add(FREE_MARGIN);

    if let Some(installed) = target.installed_version(title_id).map_err(target_error)? {
        if installed >= doc.version {
            return Err(InstallError::AlreadyInstalled { version: installed });
        }
    }

    let have = target.free_bytes().map_err(target_error)?;
    if have < need_bytes {
        return Err(InstallError::NoSpace {
            need: need_bytes,
            have,
        });
    }

    let plan = Plan {
        title_id,
        version: doc.version,
        download_bytes,
        install_bytes: doc.install_bytes,
        need_bytes,
        pieces: doc.pieces.len(),
    };
    log::info!(
        "3ds install plan: title {title_id:016x} version {} needs {need_bytes} bytes",
        doc.version
    );
    Ok((plan, doc.pieces))
}

/// The title id of the document, 16 hex digits (`install.json`'s own text).
fn parse_title_id(text: &str) -> Result<u64, InstallError> {
    u64::from_str_radix(text.trim(), 16)
        .map_err(|_| InstallError::Source(format!("install.json title id {text:?} is not hex")))
}

/// Refuse a piece name that is empty or could escape `staging/`.
fn check_piece_name(name: &str) -> Result<(), InstallError> {
    // `<name>.part` is the download's own partial file, so no piece may end that way.
    let unsafe_name = name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || matches!(name, "." | "..")
        || name.contains(':')
        || name.contains('\0')
        || name.to_ascii_lowercase().ends_with(".part");
    if unsafe_name {
        return Err(InstallError::Source(format!(
            "install.json names an unsafe piece: {name:?}"
        )));
    }
    Ok(())
}

/// An install-service I/O failure as [`InstallError::Target`], naming no game bytes.
fn target_error(err: io::Error) -> InstallError {
    InstallError::Target(err.to_string())
}

/// Whether a piece kept in staging from an earlier run still has the size and SHA-256 the
/// install document gives for it.
fn staged_piece_is_intact(path: &Path, piece: &InstallPiece) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() != piece.size {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; COPY_BUFFER];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hash.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&piece.sha256)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(bytes: &[u8]) -> InstallPiece {
        InstallPiece {
            name: "a.part1".into(),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        }
    }

    struct Scratch(std::path::PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = std::path::Path;

        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl AsRef<std::path::Path> for Scratch {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(name: &str) -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sr3ds-install-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn piece_names_are_safe_on_a_fat_card() {
        for bad in ["", "a/b", "a\\b", "..", "x.part", "x.PART", "c:x", "a\0b"] {
            assert!(check_piece_name(bad).is_err(), "{bad:?}");
        }
        assert!(check_piece_name("title.cia.001").is_ok());
    }

    #[test]
    fn a_kept_piece_is_trusted_only_with_its_size_and_hash() {
        let dir = scratch("staged");
        let path = dir.join("a.part1");
        let good = b"piece bytes";
        fs::write(&path, good).unwrap();
        assert!(staged_piece_is_intact(&path, &piece(good)));
        // Same size, different bytes: not the piece.
        fs::write(&path, b"PIECE bytes").unwrap();
        assert!(!staged_piece_is_intact(&path, &piece(good)));
        // Wrong size.
        fs::write(&path, b"piece").unwrap();
        assert!(!staged_piece_is_intact(&path, &piece(good)));
        assert!(!staged_piece_is_intact(&dir.join("missing"), &piece(good)));
    }
}
