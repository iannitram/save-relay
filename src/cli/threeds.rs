//! `save-relay 3ds pack` (#724, roadmap X16): cut one CIA into pieces a cloud and the console
//! can handle (`threeds::pack`), and write `install.json` beside them. A plain file tool: it
//! needs no sign-in and works with no setup. `game-files publish <app> 3ds --folder <out>` then
//! puts the folder on both clouds (docs/3ds.md, "Publishing a game for the console").

use super::{outcome, Context, Outcome};
use crate::error::{Error, Result};
use crate::threeds::pack::{self, PackOptions, MAX_PIECE_BYTES};
use std::path::PathBuf;

/// The default piece size: 256 MiB, well under a FAT32 card's one-file limit.
const DEFAULT_PIECE_MIB: u64 = 256;

/// The most `--piece-mib` accepts: [`MAX_PIECE_BYTES`] in MiB.
const MAX_PIECE_MIB: u64 = MAX_PIECE_BYTES / (1024 * 1024);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreeDsCommand {
    /// `3ds pack <file.cia> --title-id <16 hex> --version <n> --out <dir>
    /// [--piece-mib <n>] [--install-bytes <n>]`
    Pack {
        cia: PathBuf,
        title_id: u64,
        version: u16,
        out: PathBuf,
        piece_bytes: u64,
        install_bytes: Option<u64>,
    },
}

impl ThreeDsCommand {
    /// The envelope's command name.
    pub fn name(&self) -> &'static str {
        match self {
            ThreeDsCommand::Pack { .. } => "3ds-pack",
        }
    }
}

/// The envelope name for arguments that did not parse: `3ds-pack` when the second word is
/// `pack`, else `3ds`.
pub(super) fn guess_name(args: &[String]) -> String {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    words.next();
    match words.next().map(String::as_str) {
        Some("pack") => "3ds-pack".to_string(),
        _ => "3ds".to_string(),
    }
}

/// Parse the words after `3ds`.
pub(super) fn parse(args: &[&str]) -> Result<ThreeDsCommand> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(Error::Usage("3ds needs pack".into()));
    };
    match *sub {
        "pack" => {
            let flags = super::split(
                rest,
                &[
                    "--title-id",
                    "--version",
                    "--out",
                    "--piece-mib",
                    "--install-bytes",
                ],
                &[],
            )?;
            super::require(&flags.positionals, 1, &["<file.cia>"])?;
            let title_id = match flags.flag("--title-id") {
                Some(text) => title_id(text)?,
                None => return super::missing("--title-id"),
            };
            let version = match flags.flag("--version") {
                Some(text) => match text.parse::<u16>() {
                    Ok(version) => version,
                    Err(_) => {
                        return Err(Error::Usage(format!(
                            "--version must be a whole number from 0 to {} (got '{text}')",
                            u16::MAX
                        )));
                    }
                },
                None => return super::missing("--version"),
            };
            let out = match flags.flag("--out") {
                None => return super::missing("--out"),
                Some("") => return Err(Error::Usage("--out must not be empty".into())),
                Some(path) if path.contains('\0') => {
                    return Err(Error::Usage("--out must not contain NUL".into()));
                }
                Some(path) => PathBuf::from(path),
            };
            let piece_bytes = match flags.flag("--piece-mib") {
                None => DEFAULT_PIECE_MIB * 1024 * 1024,
                Some(text) => {
                    let mib = match text.parse::<u64>() {
                        Ok(mib) if (1..=MAX_PIECE_MIB).contains(&mib) => mib,
                        _ => {
                            return Err(Error::Usage(format!(
                                "--piece-mib must be a whole number of MiB from 1 to {MAX_PIECE_MIB} (a piece must fit a FAT32 card; got '{text}')"
                            )));
                        }
                    };
                    mib * 1024 * 1024
                }
            };
            let install_bytes = match flags.flag("--install-bytes") {
                None => None,
                Some(text) => match text.parse::<u64>() {
                    Ok(bytes) => Some(bytes),
                    Err(_) => {
                        return Err(Error::Usage(format!(
                            "--install-bytes must be a whole number of bytes (got '{text}')"
                        )));
                    }
                },
            };
            Ok(ThreeDsCommand::Pack {
                cia: PathBuf::from(flags.positionals[0]),
                title_id,
                version,
                out,
                piece_bytes,
                install_bytes,
            })
        }
        other => Err(Error::Usage(format!(
            "unknown 3ds command '{other}': use pack"
        ))),
    }
}

/// `--title-id`: 16 hex digits, either case, as `threeds::layout::TitleId::parse` reads them.
fn title_id(text: &str) -> Result<u64> {
    if text.len() != 16 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::Usage(format!(
            "--title-id must be 16 hex digits (got '{text}')"
        )));
    }
    u64::from_str_radix(text, 16)
        .map_err(|_| Error::Usage(format!("--title-id must be 16 hex digits (got '{text}')")))
}

/// Run one `3ds` command: cut the CIA, then report what was written.
pub(super) fn execute(command: &ThreeDsCommand, _cx: &Context) -> Result<Outcome> {
    match command {
        ThreeDsCommand::Pack {
            cia,
            title_id,
            version,
            out,
            piece_bytes,
            install_bytes,
        } => {
            let opts = PackOptions {
                title_id: *title_id,
                version: *version,
                piece_bytes: *piece_bytes,
                install_bytes: *install_bytes,
            };
            let packed = pack::pack(cia, out, &opts)?;
            let text = format!(
                "Packed {} into {} {} ({}) in {}.",
                cia.display(),
                packed.pieces.len(),
                if packed.pieces.len() == 1 {
                    "piece"
                } else {
                    "pieces"
                },
                bytes(packed.total_bytes),
                out.display()
            );
            Ok(outcome("3ds-pack", &packed, text, 0))
        }
    }
}

/// `1.5 MiB` style, for people (as `cli::hub` prints it).
fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
