//! Cutting one CIA into pieces a cloud and the console can handle (#724, roadmap X16): the
//! console's FAT32 card holds no single file over 4 GiB, and the console's installer (#341, X20)
//! wants resumable, individually verified pieces. This module splits one CIA into `piece_bytes`
//! pieces (`title.cia.000`, `title.cia.001`, ...), hashes each piece with SHA-256 and writes
//! `install.json`, which the console's install core reads.
//!
//! It does no cryptography of its own and reads no keys: it does not build a CIA from a cartridge
//! dump (that conversion needs keys and stays outside this repo). The output folder is a plain
//! game-files folder, so `game-files publish <app> 3ds --folder <out>` (#723's token) puts
//! `manifest.json`, `files/install.json` and the pieces on both clouds.

use crate::error::{Error, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The most one piece may be: 2 GiB, so a piece always fits a FAT32 card's one-file limit.
pub const MAX_PIECE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// A CIA's first field: its header size, `0x2020`, little endian. Every CIA starts with it; a
/// file that does not is not a CIA.
const CIA_HEADER_SIZE: u32 = 0x2020;

/// How much of the input is read at once while a piece fills. A piece is written and hashed as
/// it is read, so the input is never held in memory: a 4 GiB CIA streams through one chunk.
const CHUNK: usize = 1024 * 1024;

/// What to cut: the title the pieces install, the size of one piece, and the size the console
/// checks its free space against (`None`: the CIA's own size, the conservative figure).
#[derive(Debug, Clone, Copy)]
pub struct PackOptions {
    pub title_id: u64,
    pub version: u16,
    pub piece_bytes: u64,
    pub install_bytes: Option<u64>,
}

/// One piece: its name in the output folder, its size, and its SHA-256 in lowercase hex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PieceInfo {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// What [`pack`] wrote: the pieces in order, the `install.json` it wrote, and the input's size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Packed {
    pub pieces: Vec<PieceInfo>,
    pub install_json: PathBuf,
    pub total_bytes: u64,
}

/// Cut `cia` into `out_dir` as `title.cia.000`, `title.cia.001`, ... of `opts.piece_bytes` each
/// (the last holding the rest; an exact multiple has no empty last piece), hash each piece and
/// write `install.json` beside them. The input is read once, streamed: a 4 GiB CIA is never held
/// in memory.
///
/// The output folder must not exist or be empty; a refused input or a folder that already holds
/// files writes nothing. A `piece_bytes` outside `1..=MAX_PIECE_BYTES` is `Error::Usage` (a piece
/// must always fit FAT32); a missing input is `Error::NotFound`; a file that is empty or does not
/// start with the CIA header size is `Error::Usage("not a CIA")`.
pub fn pack(cia: &Path, out_dir: &Path, opts: &PackOptions) -> Result<Packed> {
    if opts.piece_bytes == 0 || opts.piece_bytes > MAX_PIECE_BYTES {
        return Err(Error::Usage(format!(
            "a piece must be 1 to {MAX_PIECE_BYTES} bytes so it always fits a FAT32 card, not {}",
            opts.piece_bytes
        )));
    }
    let mut input = match File::open(cia) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::NotFound(format!("{}: {error}", cia.display())));
        }
        Err(error) => {
            return Err(Error::Io(format!("cannot read {}: {error}", cia.display())));
        }
    };
    let total = input.metadata()?.len();
    if total == 0 {
        return Err(Error::Usage(format!(
            "{} is empty: not a CIA",
            cia.display()
        )));
    }
    let mut header = [0u8; 4];
    let mut head = 0;
    while head < header.len() {
        let read = input.read(&mut header[head..])?;
        if read == 0 {
            break;
        }
        head += read;
    }
    if head < header.len() || u32::from_le_bytes(header) != CIA_HEADER_SIZE {
        return Err(Error::Usage(format!(
            "{} is not a CIA: its first four bytes are not the header size {CIA_HEADER_SIZE:#x}",
            cia.display()
        )));
    }
    refuse_mixed_folder(out_dir)?;
    input.seek(SeekFrom::Start(0))?;
    fs::create_dir_all(out_dir)?;
    let mut pieces = Vec::new();
    cut(&mut input, out_dir, opts.piece_bytes, total, &mut pieces)?;
    let install_json = out_dir.join("install.json");
    fs::write(&install_json, install_json_text(opts, total, &pieces)?)?;
    Ok(Packed {
        pieces,
        install_json,
        total_bytes: total,
    })
}

/// Refuse an output folder that exists and is not empty, or is not a folder: `pack` writes a
/// fresh folder and never mixes into one that already holds files. A folder that does not exist
/// is made when the first piece is written.
fn refuse_mixed_folder(out_dir: &Path) -> Result<()> {
    match fs::symlink_metadata(out_dir) {
        Ok(meta) if !meta.is_dir() => Err(Error::Usage(format!(
            "{} is not a folder",
            out_dir.display()
        ))),
        Ok(_) => match fs::read_dir(out_dir)?.next() {
            Some(Ok(_)) => Err(Error::Usage(format!(
                "{} already holds files: pack writes a fresh folder",
                out_dir.display()
            ))),
            Some(Err(error)) => Err(Error::Io(format!(
                "cannot read {}: {error}",
                out_dir.display()
            ))),
            None => Ok(()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(format!(
            "cannot read {}: {error}",
            out_dir.display()
        ))),
    }
}

/// Read `input` once from its start, filling one piece at a time: each chunk goes to the open
/// piece file and into that piece's SHA-256 as it is read, so memory stays at one chunk. The
/// pieces land in `pieces` in order, each with its name, size and digest.
fn cut(
    input: &mut File,
    out_dir: &Path,
    piece_bytes: u64,
    total: u64,
    pieces: &mut Vec<PieceInfo>,
) -> Result<()> {
    let mut chunk = vec![0u8; (piece_bytes as usize).min(CHUNK)];
    let mut remaining = total;
    let mut index = 0u64;
    let mut current = 0u64;
    let mut hasher = Sha256::new();
    let mut piece = File::create(out_dir.join(piece_name(index)))?;
    while remaining > 0 {
        let want = chunk
            .len()
            .min(remaining as usize)
            .min((piece_bytes - current) as usize);
        let read = input.read(&mut chunk[..want])?;
        if read == 0 {
            break;
        }
        piece.write_all(&chunk[..read])?;
        hasher.update(&chunk[..read]);
        current += read as u64;
        remaining -= read as u64;
        if current == piece_bytes {
            pieces.push(finished(index, current, hasher));
            index += 1;
            current = 0;
            hasher = Sha256::new();
            if remaining > 0 {
                piece = File::create(out_dir.join(piece_name(index)))?;
            }
        }
    }
    if current > 0 {
        pieces.push(finished(index, current, hasher));
    }
    Ok(())
}

/// The piece's name: `title.cia.000`, `title.cia.001`, ...
fn piece_name(index: u64) -> String {
    format!("title.cia.{index:03}")
}

/// One finished piece: its name, size and the digest of the bytes it holds.
fn finished(index: u64, size: u64, hasher: Sha256) -> PieceInfo {
    PieceInfo {
        name: piece_name(index),
        size,
        sha256: hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    }
}

/// The `install.json` document: exactly the fields the console's install core reads.
#[derive(Serialize)]
struct InstallJson<'a> {
    format: u8,
    title_id: String,
    version: u16,
    install_bytes: u64,
    pieces: &'a [PieceInfo],
}

/// `install.json` as pretty JSON: the format, the title, the size the console checks its free
/// space against (`opts.install_bytes`, or the CIA's own size when it is `None`), and the pieces
/// with their sizes and digests.
fn install_json_text(opts: &PackOptions, total: u64, pieces: &[PieceInfo]) -> Result<String> {
    let document = InstallJson {
        format: 1,
        title_id: format!("{:016x}", opts.title_id),
        version: opts.version,
        install_bytes: opts.install_bytes.unwrap_or(total),
        pieces,
    };
    serde_json::to_string_pretty(&document)
        .map_err(|error| Error::Io(format!("cannot write install.json: {error}")))
}
