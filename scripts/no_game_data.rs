//! The no-game-data check (#394): fails when the repo holds anything that looks like 3DS or
//! Switch game data, a console dump or keys. The owner's rule: no game files, ROMs, decrypted
//! titles, saves from real games, `boot9.bin`, `movable.sed`, `seeddb.bin`, `aes_keys.txt`, seeds
//! or other keys or dumps in this repo, a PR, CI, a release, a log or an issue.
//!
//! Standalone, standard library only, so CI builds it with `rustc` in seconds, before any cargo
//! build:
//!
//! ```text
//! rustc --edition 2021 -O scripts/no_game_data.rs -o no-game-data
//! ./no-game-data              # the files git tracks, from the repo root
//! ./no-game-data --all        # tracked and untracked files, not ignored ones
//! ./no-game-data --dir PATH   # every file under PATH (the fixture generator's output)
//! ```
//!
//! `tests/no_game_data.rs` includes this file as a module, so `cargo test` runs the same rules
//! on the tree, on the synthetic fixture generator's output and on planted files.
//!
//! What it refuses, and the allowlists, are in `docs/3ds-testing.md`.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// File names (any folder, any case) that are console keys, dumps or their databases.
pub const FORBIDDEN_NAMES: &[&str] = &[
    "boot9.bin",
    "boot9_prot.bin",
    "boot11.bin",
    "movable.sed",
    "seeddb.bin",
    "aes_keys.txt",
    "otp.bin",
    "secret_sector.bin",
    "sector0x96.bin",
    "nand.bin",
    "nand_minsize.bin",
    "essential.exefs",
    "enctitlekeys.bin",
    "dectitlekeys.bin",
    "ticket.db",
    "title.db",
    "import.db",
    "prod.keys",
    "dev.keys",
    "title.keys",
];

/// Extensions (any case) of 3DS and Switch game, title, ticket and key files. `.keys` covers
/// every Switch key file.
pub const FORBIDDEN_EXTENSIONS: &[&str] = &[
    "3ds", "cci", "cia", "cxi", "cfa", "app", "tmd", "tik", "cetk", "3dsx", "smdh", "firm", "ncch",
    "nsp", "nsz", "xci", "xcz", "nca", "ncz", "nro", "nso", "keys",
];

/// Magic bytes of 3DS and Switch formats, at their offset. Checked in binary files only (a NUL
/// in the first 8 KiB, or not UTF-8), so a text file that happens to say `HEAD` passes.
pub const MAGICS: &[(usize, &[u8], &str)] = &[
    (0x000, b"SMDH", "an SMDH icon (3DS title metadata)"),
    (0x000, b"3DSX", "a 3DSX homebrew executable"),
    (0x000, b"FIRM", "a 3DS firmware image"),
    (0x000, b"PFS0", "a Switch PFS0 (NSP) container"),
    (0x000, b"NSO0", "a Switch NSO executable"),
    (0x010, b"NRO0", "a Switch NRO executable"),
    (0x100, b"NCSD", "a 3DS NCSD image (cartridge or NAND)"),
    (0x100, b"NCCH", "a 3DS NCCH container (CXI or CFA)"),
    (
        0x100,
        b"DISA",
        "a 3DS DISA save archive (an encrypted console save)",
    ),
    (0x100, b"DIFF", "a 3DS DIFF archive (encrypted extdata)"),
    (0x100, b"HEAD", "a Switch XCI cartridge image"),
];

/// Folders whose binary files may be larger than [`BINARY_CAP`]: design mock-ups and the
/// panel's bundled fonts. Never a game format: the name, extension and magic rules still apply.
pub const ALLOWED_BINARY_DIRS: &[&str] = &["docs/design/", "panel/src/fonts/"];

/// The largest binary file allowed outside [`ALLOWED_BINARY_DIRS`] (64 KiB). A 3DS save is
/// 128 KiB or more; a cartridge image, megabytes.
pub const BINARY_CAP: u64 = 64 * 1024;
/// The largest binary file allowed under `tests/` (4 KiB): fixtures are made up and tiny.
pub const TEST_BINARY_CAP: u64 = 4 * 1024;
/// The largest file of any kind allowed anywhere (1 MiB).
pub const FILE_CAP: u64 = 1024 * 1024;

/// The first unique id of the invented range: title ids whose unique id is `0xE00000` to
/// `0xEFFFFF` (low half `e0000000` to `efffffff`) are synthetic. Retail titles use unique ids up
/// to `0xF7FFF` and homebrew `0xF8000` to `0xFFFFF` (3dbrew's title list; not checked here), so
/// no real title is in this range. The fixture generator draws from it.
pub const INVENTED_UNIQUE_FIRST: u32 = 0x00E0_0000;
/// The last unique id of the invented range.
pub const INVENTED_UNIQUE_LAST: u32 = 0x00EF_FFFF;

/// Files where any title id may appear, each with why. A title id is a number, not game data;
/// this rule only keeps real-looking ids out of fixtures and examples by accident.
pub const ALLOWED_TITLE_FILES: &[(&str, &str)] = &[(
    "3ds/src/skip.rs",
    "the console app's list of titles never synced, from Cloudpoint (MIT, #405): ids and reasons, no game data",
)];

/// The title id high halves checked: applications, demos, updates and DLC (system titles are
/// not game data a fixture would copy).
pub const APPLICATION_FAMILY: [u32; 4] = [0x0004_0000, 0x0004_0002, 0x0004_000e, 0x0004_008c];

/// One reason a file fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The file, relative to the checked root, `/`-separated.
    pub path: String,
    pub why: String,
}

/// Checks one file. `rel` is its path relative to the root, `/`-separated; the allowlists match
/// against it.
pub fn check_file(root: &Path, rel: &str) -> Vec<Finding> {
    let mut found = Vec::new();
    let mut fail = |why: String| {
        found.push(Finding {
            path: rel.to_string(),
            why,
        })
    };
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    if FORBIDDEN_NAMES.contains(&name.as_str()) {
        fail(format!(
            "{name} is a console key, dump or title database name"
        ));
    }
    if let Some((_, ext)) = name.rsplit_once('.') {
        if FORBIDDEN_EXTENSIONS.contains(&ext) {
            fail(format!(".{ext} is a 3DS or Switch game, title or key file"));
        }
    }
    let path = root.join(rel);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        // Deleted in the work tree but still tracked: nothing to read.
        return found;
    };
    if !meta.is_file() {
        return found;
    }
    let size = meta.len();
    if size > FILE_CAP {
        fail(format!(
            "{size} bytes is over the {FILE_CAP}-byte cap for any file"
        ));
    }
    let Ok(bytes) = read_all(&path) else {
        fail("could not be read".into());
        return found;
    };
    let head = &bytes[..bytes.len().min(8192)];
    let binary = head.contains(&0) || std::str::from_utf8(&bytes).is_err();
    if binary {
        for (offset, magic, what) in MAGICS {
            if bytes.get(*offset..offset + magic.len()) == Some(magic) {
                fail(format!("looks like {what} (magic at {offset:#x})"));
            }
        }
        // A CIA starts with its header size, 0x2020, and its certificate chain size, 0xA00.
        if bytes.len() >= 0x2020
            && bytes[0..4] == [0x20, 0x20, 0, 0]
            && bytes[8..12] == [0, 0x0a, 0, 0]
        {
            fail("looks like a 3DS CIA (header size 0x2020)".into());
        }
        let allowed_dir = ALLOWED_BINARY_DIRS.iter().any(|d| rel.starts_with(d));
        if rel.starts_with("tests/") && size > TEST_BINARY_CAP {
            fail(format!(
                "a {size}-byte binary under tests/ (cap {TEST_BINARY_CAP}): fixtures are made up and tiny"
            ));
        } else if !allowed_dir && size > BINARY_CAP {
            fail(format!(
                "a {size}-byte binary (cap {BINARY_CAP} outside {ALLOWED_BINARY_DIRS:?})"
            ));
        }
    } else if let (Ok(text), false) = (
        std::str::from_utf8(&bytes),
        ALLOWED_TITLE_FILES.iter().any(|(p, _)| *p == rel),
    ) {
        for (line, id) in title_ids(text) {
            fail(format!(
                "line {line}: title id {id} is not an invented one (unique id {:#x}..={:#x}, the only range a made-up id may use)",
                INVENTED_UNIQUE_FIRST, INVENTED_UNIQUE_LAST
            ));
        }
    }
    found
}

fn read_all(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Title ids of the application family (high half `00040000` applications, `00040002` demos, `0004000e` updates,
/// DLC) in `text` that are not invented, with their 1-based line. Three
/// spellings: 16 hex digits (`00040000e00abc00`), an emulator folder pair (`00040000/e00abc00`)
/// and a Rust literal (`0004_0000_e00a_bc00`). Either case.
pub fn title_ids(text: &str) -> Vec<(usize, String)> {
    let b = text.as_bytes();
    let hex = |i: usize, n: usize| -> Option<u32> {
        let s = b.get(i..i + n)?;
        if s.iter().all(u8::is_ascii_hexdigit) {
            u32::from_str_radix(std::str::from_utf8(s).ok()?, 16).ok()
        } else {
            None
        }
    };
    let is_hex_at = |i: usize| b.get(i).is_some_and(u8::is_ascii_hexdigit);
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= b.len() {
        if !b[i..i + 4].eq_ignore_ascii_case(b"0004") || (i > 0 && is_hex_at(i - 1)) {
            i += 1;
            continue;
        }
        // (high, low, length of the match)
        let parsed = if let (Some(high), Some(low)) = (hex(i, 8), hex(i + 8, 8)) {
            (!is_hex_at(i + 16)).then_some((high, low, 16))
        } else if let (Some(high), Some(b'/'), Some(low)) = (hex(i, 8), b.get(i + 8), hex(i + 9, 8))
        {
            (!is_hex_at(i + 17)).then_some((high, low, 17))
        } else if let (Some(a), Some(b'_'), Some(c), Some(b'_'), Some(d), Some(b'_'), Some(e)) = (
            hex(i, 4),
            b.get(i + 4),
            hex(i + 5, 4),
            b.get(i + 9),
            hex(i + 10, 4),
            b.get(i + 14),
            hex(i + 15, 4),
        ) {
            (!is_hex_at(i + 19)).then_some(((a << 16) | c, (d << 16) | e, 19))
        } else {
            None
        };
        match parsed {
            Some((high, low, len)) if APPLICATION_FAMILY.contains(&high) => {
                if !title_allowed(low) {
                    let line = 1 + b[..i].iter().filter(|&&c| c == b'\n').count();
                    out.push((line, format!("{high:08x}{low:08x}")));
                }
                i += len;
            }
            _ => i += 1,
        }
    }
    out
}

/// True for a low half in the invented range. There is no other exception for an id: an id
/// invented for a test or a doc is drawn from this range (PM ruling on #428).
pub fn title_allowed(low: u32) -> bool {
    let unique = low >> 8;
    (INVENTED_UNIQUE_FIRST..=INVENTED_UNIQUE_LAST).contains(&unique)
}

/// The files git tracks under `root` (the index, so a staged file counts), `/`-separated.
pub fn tracked_files(root: &Path) -> Result<Vec<String>, String> {
    git_files(root, &["--cached"])
}

/// The files git tracks plus the untracked ones no ignore rule hides (`--all`), so a dump is
/// caught before it is staged.
pub fn all_files(root: &Path) -> Result<Vec<String>, String> {
    git_files(root, &["--cached", "--others", "--exclude-standard"])
}

fn git_files(root: &Path, flags: &[&str]) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .args(flags)
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out
        .stdout
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// Every file under `dir`, relative and `/`-separated, sorted. Symlinks are listed, not followed.
pub fn walk(dir: &Path) -> std::io::Result<Vec<String>> {
    fn go(base: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                go(base, &path, out)?;
            } else {
                let rel = path.strip_prefix(base).unwrap_or(&path);
                let parts: Vec<String> = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                out.push(parts.join("/"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Checks every file in `files` under `root`.
pub fn check_files(root: &Path, files: &[String]) -> Vec<Finding> {
    files.iter().flat_map(|f| check_file(root, f)).collect()
}

#[allow(dead_code)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (root, files) = match args.as_slice() {
        [] => {
            let root = PathBuf::from(".");
            match tracked_files(&root) {
                Ok(files) => (root, files),
                Err(e) => {
                    eprintln!("no-game-data: {e}");
                    return ExitCode::from(2);
                }
            }
        }
        [flag] if flag == "--all" => {
            let root = PathBuf::from(".");
            match all_files(&root) {
                Ok(files) => (root, files),
                Err(e) => {
                    eprintln!("no-game-data: {e}");
                    return ExitCode::from(2);
                }
            }
        }
        [flag, dir] if flag == "--dir" => {
            let root = PathBuf::from(dir);
            match walk(&root) {
                Ok(files) => (root, files),
                Err(e) => {
                    eprintln!("no-game-data: {dir}: {e}");
                    return ExitCode::from(2);
                }
            }
        }
        _ => {
            eprintln!("usage: no-game-data [--all | --dir PATH]");
            return ExitCode::from(2);
        }
    };
    let found = check_files(&root, &files);
    for f in &found {
        println!("{}: {}", f.path, f.why);
    }
    if found.is_empty() {
        println!(
            "no-game-data: {} files checked, none looks like game data or keys",
            files.len()
        );
        ExitCode::SUCCESS
    } else {
        println!(
            "no-game-data: {} finding(s) in {} files. No game files, saves, dumps or keys in this repo (docs/3ds-testing.md).",
            found.len(),
            files.len()
        );
        ExitCode::FAILURE
    }
}
