//! `save-relay game-files plan|download|cleanup|manifest` (#310, #485): the installer engine
//! (`gamefiles`) from the command line, over the service and credential store this machine is set
//! up with (`service::open_game_source`). The envelopes are the C interface's (`game-files-plan`,
//! `game-files-download`) plus `game-files-cleanup` and `game-files-manifest`, and failures carry
//! `error.class`.
//!
//! The files are read from `game-files/<app-id>/<os>/`, `<os>` being this machine's (the flat
//! `game-files/<app-id>/` of 1.0.0-rc.3 is read in place when that folder has no manifest). A
//! download that needs more room than the drive has ends in `storage_full` (exit 1) before the
//! file is fetched.
//!
//! The operator names the folders: `--dest` (the game's files) and `--state` (the library's
//! checkpoints). Neither may be, contain or sit inside a saves folder this machine syncs, this
//! program's own config and data folders, or the other. A remote manifest never chooses a root:
//! `--legacy-root` is an explicit, relative, validated operator argument.

use super::{outcome, Command, Context, Outcome};
use crate::error::{Error, Result};
use crate::gamefiles::engine::{self, Options};
use crate::gamefiles::{self, manifest, HostOs, Layout, Progress, State, DEFAULT_CHUNK, MAX_CHUNK};
use crate::http::IDLE_TIMEOUT;
use crate::local::LocalStore;
use crate::platform::AppDirs;
use crate::remote::Remote;
use crate::service;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The exit code of a download that stopped on Ctrl-C after a durable checkpoint: nothing is
/// wrong, nothing is finished; run the same command again to continue.
pub const EXIT_CANCELLED: i32 = 7;

/// The most retries `--retries` accepts.
const MAX_RETRIES: u32 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameFilesCommand {
    /// `game-files plan <app-id> --dest <dir> --state <dir> [--legacy-root <root>]`
    Plan {
        app_id: String,
        dest: PathBuf,
        state: PathBuf,
        legacy_root: Option<String>,
        expect_build_ids: Vec<String>,
        expect_abi: Option<String>,
    },
    /// `game-files download <app-id> --dest <dir> --state <dir> [--chunk <bytes>]
    /// [--retries <n>] [--legacy-root <root>] [--read-only]`
    Download {
        app_id: String,
        dest: PathBuf,
        state: PathBuf,
        chunk: Option<u64>,
        retries: Option<u32>,
        legacy_root: Option<String>,
        expect_build_ids: Vec<String>,
        expect_abi: Option<String>,
        read_only: bool,
    },
    /// `game-files installed <app-id> --dest <dir> --state <dir> [--verify]`
    Installed {
        app_id: String,
        dest: PathBuf,
        state: PathBuf,
        verify: bool,
    },
    /// `game-files cleanup --state <dir>`
    Cleanup { state: PathBuf },
    /// `game-files manifest <app-id> --folder <dir> [--build-id <label>] [--abi <label>]
    /// [--legacy-root <root>]`
    Manifest {
        app_id: String,
        folder: PathBuf,
        build_id: Option<String>,
        abi: Option<String>,
        legacy_root: Option<String>,
    },
    /// `game-files publish <app-id> <os> --folder <dir> [--build-id <label>] [--abi <label>]
    /// [--legacy-root <root>] [--mirror | --into-folder <synced app folder>]`
    Publish {
        app_id: String,
        os: HostOs,
        folder: PathBuf,
        build_id: Option<String>,
        abi: Option<String>,
        legacy_root: Option<String>,
        mirror: bool,
        /// Lay the files out in this locally synced folder instead of uploading them (#508).
        into_folder: Option<PathBuf>,
    },
}

impl GameFilesCommand {
    /// The envelope's command name (the C interface's names).
    pub fn name(&self) -> &'static str {
        match self {
            GameFilesCommand::Plan { .. } => "game-files-plan",
            GameFilesCommand::Download { .. } => "game-files-download",
            GameFilesCommand::Installed { .. } => "game-files-installed",
            GameFilesCommand::Cleanup { .. } => "game-files-cleanup",
            GameFilesCommand::Manifest { .. } => "game-files-manifest",
            GameFilesCommand::Publish { .. } => "game-files-publish",
        }
    }
}

/// The envelope name for arguments that did not parse: `game-files-<sub>` when the second word
/// is a known subcommand, else `game-files`.
pub(super) fn guess_name(args: &[String]) -> String {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    words.next();
    match words.next().map(String::as_str) {
        Some(sub @ ("plan" | "download" | "installed" | "cleanup" | "manifest" | "publish")) => {
            format!("game-files-{sub}")
        }
        _ => "game-files".to_string(),
    }
}

/// Parse the words after `game-files`.
pub(super) fn parse(args: &[&str]) -> Result<GameFilesCommand> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(Error::Usage(
            "game-files needs plan, download, installed, cleanup, manifest or publish".into(),
        ));
    };
    match *sub {
        "plan" => {
            let flags = super::split_with(
                rest,
                &[
                    "--dest",
                    "--state",
                    "--legacy-root",
                    "--expect-build-id",
                    "--expect-abi",
                ],
                &[],
                &["--expect-build-id"],
            )?;
            super::require(&flags.positionals, 1, &["<app-id>"])?;
            Ok(GameFilesCommand::Plan {
                app_id: app_id(flags.positionals[0])?,
                dest: folder(&flags, "--dest")?,
                state: folder(&flags, "--state")?,
                legacy_root: legacy_root(&flags)?,
                expect_build_ids: expect_build_ids(&flags)?,
                expect_abi: expect_abi(&flags)?,
            })
        }
        "download" => {
            let flags = super::split_with(
                rest,
                &[
                    "--dest",
                    "--state",
                    "--chunk",
                    "--retries",
                    "--legacy-root",
                    "--expect-build-id",
                    "--expect-abi",
                ],
                &["--read-only"],
                &["--expect-build-id"],
            )?;
            super::require(&flags.positionals, 1, &["<app-id>"])?;
            let chunk = match flags.flag("--chunk") {
                None => None,
                Some(text) => match text.parse::<u64>() {
                    Ok(n) if (1..=MAX_CHUNK).contains(&n) => Some(n),
                    _ => {
                        return Err(Error::Usage(format!(
                            "--chunk must be a whole number of bytes from 1 to {MAX_CHUNK}"
                        )));
                    }
                },
            };
            let retries = match flags.flag("--retries") {
                None => None,
                Some(text) => match text.parse::<u32>() {
                    Ok(n) if n <= MAX_RETRIES => Some(n),
                    _ => {
                        return Err(Error::Usage(format!(
                            "--retries must be a whole number from 0 to {MAX_RETRIES}"
                        )));
                    }
                },
            };
            Ok(GameFilesCommand::Download {
                app_id: app_id(flags.positionals[0])?,
                dest: folder(&flags, "--dest")?,
                state: folder(&flags, "--state")?,
                chunk,
                retries,
                legacy_root: legacy_root(&flags)?,
                expect_build_ids: expect_build_ids(&flags)?,
                expect_abi: expect_abi(&flags)?,
                read_only: flags.has("--read-only"),
            })
        }
        "installed" => {
            let flags = super::split(rest, &["--dest", "--state"], &["--verify"])?;
            super::require(&flags.positionals, 1, &["<app-id>"])?;
            Ok(GameFilesCommand::Installed {
                app_id: app_id(flags.positionals[0])?,
                dest: folder(&flags, "--dest")?,
                state: folder(&flags, "--state")?,
                verify: flags.has("--verify"),
            })
        }
        "cleanup" => {
            let flags = super::split(rest, &["--state"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            Ok(GameFilesCommand::Cleanup {
                state: folder(&flags, "--state")?,
            })
        }
        // The `manifest` subcommand is adapted from iannitram/ACNH-Universal (MIT)
        // `crates/cli/src/cloud.rs` (lines 21-28, 59-90), commit
        // d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e.
        "manifest" => {
            let flags = super::split(
                rest,
                &["--folder", "--build-id", "--abi", "--legacy-root"],
                &[],
            )?;
            super::require(&flags.positionals, 1, &["<app-id>"])?;
            Ok(GameFilesCommand::Manifest {
                app_id: app_id(flags.positionals[0])?,
                folder: folder(&flags, "--folder")?,
                build_id: optional_label(&flags, "--build-id")?,
                abi: optional_label(&flags, "--abi")?,
                legacy_root: legacy_root(&flags)?,
            })
        }
        // The `publish` subcommand is adapted from iannitram/ACNH-Universal (MIT)
        // `crates/core/src/cloud_stream.rs` (156-247, 369-451), commit
        // d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e: the skip/sha256 loop, over `Remote`.
        "publish" => {
            let flags = super::split(
                rest,
                &[
                    "--folder",
                    "--build-id",
                    "--abi",
                    "--legacy-root",
                    "--into-folder",
                ],
                &["--mirror"],
            )?;
            super::require(&flags.positionals, 2, &["<app-id>", "<os>"])?;
            let os = host_os(flags.positionals[1])?;
            let legacy_root = legacy_root(&flags)?;
            let mirror = flags.has("--mirror");
            let into_folder = match flags.flag("--into-folder") {
                None => None,
                Some(_) => Some(folder(&flags, "--into-folder")?),
            };
            if into_folder.is_some() {
                if mirror {
                    return Err(Error::Usage(
                        "--into-folder writes one synced folder; it does not take --mirror".into(),
                    ));
                }
                if let Some(root) = legacy_root.as_deref() {
                    universal_root(root, os)?;
                }
            }
            Ok(GameFilesCommand::Publish {
                app_id: app_id(flags.positionals[0])?,
                os,
                folder: folder(&flags, "--folder")?,
                build_id: optional_label(&flags, "--build-id")?,
                abi: optional_label(&flags, "--abi")?,
                legacy_root,
                mirror,
                into_folder,
            })
        }
        other => Err(Error::Usage(format!(
            "unknown game-files command '{other}': use plan, download, installed, cleanup, manifest or publish"
        ))),
    }
}

/// The `<os>` folder token of `publish`: exactly one of `HostOs::from_token`.
fn host_os(text: &str) -> Result<HostOs> {
    HostOs::from_token(text).ok_or_else(|| {
        Error::Usage(format!(
            "<os> must be android, ios, linux, macos, windows or 3ds (got '{text}')"
        ))
    })
}

/// With `--into-folder` the whole `--legacy-root` folder is replaced on disk, so only the
/// allowlisted `<app>-universal-game/<os>` is accepted, `<os>` being the command's: a shorter or
/// mistyped root would delete whatever else the synced folder holds there.
fn universal_root(root: &str, os: HostOs) -> Result<()> {
    let app = root
        .strip_suffix(os.token())
        .and_then(|rest| rest.strip_suffix("-universal-game/"));
    match app.map(|app| Layout::legacy_universal(app, os)) {
        Some(Ok(_)) => Ok(()),
        _ => Err(Error::Usage(format!(
            "with --into-folder, --legacy-root must be <app>-universal-game/{} (got '{root}')",
            os.token()
        ))),
    }
}

fn optional_label(flags: &super::Flags<'_>, name: &str) -> Result<Option<String>> {
    let value = flags.flag(name).map(str::to_owned);
    if let Err(Error::ManifestInvalid(msg)) = manifest::check_label(name, &value) {
        return Err(Error::Usage(msg));
    }
    Ok(value)
}

fn app_id(text: &str) -> Result<String> {
    manifest::check_app_id(text).map_err(|e| Error::Usage(format!("<app-id>: {e}")))?;
    Ok(text.to_string())
}

fn folder(flags: &super::Flags<'_>, name: &str) -> Result<PathBuf> {
    match flags.flag(name) {
        None => super::missing(name),
        Some("") => Err(Error::Usage(format!("{name} must not be empty"))),
        Some(path) if path.contains('\0') => {
            Err(Error::Usage(format!("{name} must not contain NUL")))
        }
        Some(path) => Ok(PathBuf::from(path)),
    }
}

/// `--legacy-root`: explicit, relative and valid by the same rules as a payload path. It names
/// where an owner staged an old app's files (`acnh-universal-game/android`); only the operator
/// passes it, never a manifest.
fn legacy_root(flags: &super::Flags<'_>) -> Result<Option<String>> {
    match flags.flag("--legacy-root") {
        None => Ok(None),
        Some(root) => {
            manifest::check_remote_root(root)?;
            Ok(Some(root.to_string()))
        }
    }
}

/// `--expect-build-id`, repeatable: the build ids this host accepts. Compared without regard
/// to case by the engine.
///
/// Ported from ACNH-Universal (MIT), `crates/core/src/appgame.rs` (`Manifest::validate`'s
/// `expected_build_ids`) and `android/java/io/github/acnhrecomp/GameDownload.java`
/// (`checkStamp`), commit d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e.
fn expect_build_ids(flags: &super::Flags<'_>) -> Result<Vec<String>> {
    flags
        .all("--expect-build-id")
        .into_iter()
        .map(|id| {
            if id.is_empty() {
                Err(Error::Usage("--expect-build-id must not be empty".into()))
            } else {
                Ok(id.to_string())
            }
        })
        .collect()
}

/// `--expect-abi`: the runtime ABI this host accepts, compared exactly. Empty skips the check.
fn expect_abi(flags: &super::Flags<'_>) -> Result<Option<String>> {
    match flags.flag("--expect-abi") {
        None | Some("") => Ok(None),
        Some(abi) => Ok(Some(abi.to_string())),
    }
}

// ---------------------------------------------------------------------------------------
// Folder refusals
// ---------------------------------------------------------------------------------------

/// `path` made absolute and free of `.` and `..`, with the part that exists resolved through
/// links (so a link into a saves folder is seen), and the rest appended as written. A `..` is
/// applied to the folder the links before it lead to (`link/..` is the parent of the link's
/// target, as the file system reads it), never to the name written before it.
fn resolve(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)
        .map_err(|e| Error::Usage(format!("cannot use {}: {e}", path.display())))?;
    let mut normal = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                if let Ok(real) = std::fs::canonicalize(&normal) {
                    normal = real;
                }
                normal.pop();
            }
            Component::CurDir => {}
            other => normal.push(other.as_os_str()),
        }
    }
    let mut head = normal.clone();
    let mut tail = Vec::new();
    let mut base = loop {
        match std::fs::canonicalize(&head) {
            Ok(resolved) => break resolved,
            Err(_) => match head.file_name().map(|n| n.to_owned()) {
                Some(name) => {
                    tail.push(name);
                    head.pop();
                }
                None => break head,
            },
        }
    };
    for name in tail.iter().rev() {
        base.push(name);
    }
    Ok(base)
}

/// The components of a resolved path, case-folded where the file system usually is.
fn key(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| {
            let text = c.as_os_str().to_string_lossy().into_owned();
            if cfg!(any(
                windows,
                target_os = "macos",
                target_os = "ios",
                target_os = "android"
            )) {
                text.to_lowercase()
            } else {
                text
            }
        })
        .collect()
}

/// True when one path is the other, or inside it.
fn overlaps(a: &Path, b: &Path) -> bool {
    let (a, b) = (key(a), key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

/// The folders this machine syncs saves from (`gamefiles::saves_folders`, fail closed), and
/// its own config and data folders.
fn protected(store: &LocalStore, cx: &Context) -> Result<Vec<(String, PathBuf, bool)>> {
    let dirs = AppDirs::from_vars(cx.vars);
    // The flag says whether a game folder may hold it: a saves folder may sit inside one (a
    // port keeps `user/` in its install folder; the engine then checks the manifest), this
    // program's own folders may not.
    let mut found: Vec<(String, PathBuf, bool)> = vec![
        ("this program's config folder".into(), dirs.config, false),
        ("this program's data folder".into(), dirs.data, false),
    ];
    found.extend(
        gamefiles::saves_folders(store, cx.platform, cx.vars)?
            .into_iter()
            .map(|(what, path)| (what, path, true)),
    );
    Ok(found)
}

/// Refuse a `--state` that is, holds or sits inside a protected folder, and a `--dest` that is or
/// sits inside one (a saves folder may sit inside `--dest`: the engine then checks the manifest);
/// this program's own folders may not be held by `--dest` either. And a
/// `dest` and `state` that overlap each other. An early refusal before any request: the engine
/// judges the same folders again (`Options::protected`, returned here for it) with the same
/// `destination_conflict` code.
pub(super) fn refuse_overlaps(
    dest: Option<&Path>,
    state: &Path,
    store: &LocalStore,
    cx: &Context,
) -> Result<Vec<PathBuf>> {
    let state = resolve(state)?;
    let dest = dest.map(resolve).transpose()?;
    let guarded = protected(store, cx)?;
    let folders = guarded.iter().map(|(_, path, _)| path.clone()).collect();
    for (what, saves, may_be_held) in guarded {
        let saves = resolve(&saves)?;
        if overlaps(&state, &saves) {
            return Err(Error::DestinationConflict(format!(
                "--state overlaps {what}; use a folder of its own"
            )));
        }
        let refused = dest.as_deref().is_some_and(|d| {
            if may_be_held {
                key(d).starts_with(&key(&saves))
            } else {
                overlaps(d, &saves)
            }
        });
        if refused {
            return Err(Error::DestinationConflict(format!(
                "--dest overlaps {what}; use a folder of its own"
            )));
        }
    }
    if dest.as_deref().is_some_and(|d| overlaps(d, &state)) {
        return Err(Error::DestinationConflict(
            "--dest and --state must be separate folders, neither inside the other".into(),
        ));
    }
    if let Some(dest) = dest.as_deref() {
        if !same_volume(dest, &state) {
            return Err(Error::DestinationConflict(
                "--dest and --state must be on the same drive or volume: a finished file is moved from the state folder into place"
                    .into(),
            ));
        }
    }
    Ok(folders)
}

/// Whether two resolved paths sit on one volume, judged by their nearest existing folders
/// (device id on unix, drive or share elsewhere). Unknown counts as the same.
fn same_volume(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fn device(path: &Path) -> Option<u64> {
            path.ancestors()
                .find_map(|p| std::fs::metadata(p).ok())
                .map(|m| m.dev())
        }
        match (device(a), device(b)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
    }
    #[cfg(not(unix))]
    {
        use std::path::Prefix;
        fn drive(path: &Path) -> Option<String> {
            match path.components().next()? {
                Component::Prefix(p) => Some(match p.kind() {
                    Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                        (d as char).to_ascii_lowercase().to_string()
                    }
                    _ => p.as_os_str().to_string_lossy().to_lowercase(),
                }),
                _ => None,
            }
        }
        match (drive(a), drive(b)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
    }
}

/// A state folder holds only what the engine writes there. Refuse to run or clean in a folder
/// with anything else (the game folder, a home folder), so nothing foreign is ever swept or
/// deleted. The names are the engine's own (`engine::is_state_name`, `engine::is_part_name`,
/// `engine::is_old_name`: the ownership marker, `lock`, `session.json`, `installed.json`,
/// `placed.jsonl`, `prepared-index.json`, `update.json`, `update.aside.<n>.json`, `parts/<32 hex>.part` and `.json`,
/// `old/<32 hex>`, the `kept/` and `safety/` folders, and an interrupted atomic
/// write's `.tmp`), so this early refusal never contradicts the engine's ownership rules; it is
/// stricter only in kind: `parts`, `old`, `kept` and `safety` must be real folders (not links or junctions) and
/// every other name a plain file. The engine judges ownership again (marker or adoption) with the
/// same `destination_conflict` code. A missing folder is fine.
pub(super) fn refuse_foreign_state(state: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(state) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::Io(format!("cannot read --state: {e}"))),
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(foreign_state)?;
        let kind = std::fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        if name == "parts" {
            if !kind.is_dir() || is_link(&kind) {
                return Err(foreign_state());
            }
            refuse_foreign_parts(&entry.path())?;
        } else if name == "old" {
            if !kind.is_dir() || is_link(&kind) {
                return Err(foreign_state());
            }
            refuse_foreign_old(&entry.path())?;
        } else if name == "kept" || name == "safety" || is_hub_stage_dir(name) {
            if !kind.is_dir() || is_link(&kind) {
                return Err(foreign_state());
            }
        } else if !engine::is_state_name(name) || !kind.is_file() || is_link(&kind) {
            return Err(foreign_state());
        }
    }
    Ok(())
}

/// True when `name` is the hub pull staging directory (`.hub-stage`) allowed inside `--state`.
#[cfg(feature = "hub")]
fn is_hub_stage_dir(name: &str) -> bool {
    name == crate::hub::HUB_STAGE_DIR
}

/// Always `false` when built without the `hub` feature.
#[cfg(not(feature = "hub"))]
fn is_hub_stage_dir(_name: &str) -> bool {
    false
}

fn foreign_state() -> Error {
    Error::DestinationConflict(
        "--state holds files that are not game-file checkpoints; use an empty folder of its own"
            .into(),
    )
}

fn refuse_foreign_parts(parts: &Path) -> Result<()> {
    let entries =
        std::fs::read_dir(parts).map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(foreign_state)?;
        let kind = std::fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        if !engine::is_part_name(name) || !kind.is_file() || is_link(&kind) {
            return Err(foreign_state());
        }
    }
    Ok(())
}

fn refuse_foreign_old(old: &Path) -> Result<()> {
    let entries =
        std::fs::read_dir(old).map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(foreign_state)?;
        let kind = std::fs::symlink_metadata(entry.path())
            .map_err(|e| Error::Io(format!("cannot read --state: {e}")))?;
        if !engine::is_old_name(name) || !kind.is_file() || is_link(&kind) {
            return Err(foreign_state());
        }
    }
    Ok(())
}

/// A symbolic link, or a Windows junction or other reparse point.
fn is_link(meta: &std::fs::Metadata) -> bool {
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

// ---------------------------------------------------------------------------------------
// Publishing into a synced folder (#508)
// ---------------------------------------------------------------------------------------

/// Google Drive hands an app only the files that app made (`drive.file`), so what the desktop
/// client uploads can never be downloaded. No service set up is fine: nothing is sent.
fn refuse_drive_folder(store: &LocalStore) -> Result<()> {
    let server = match store.load_config()? {
        Some(config) => Some(config.server),
        None => store.load_game_files_setup()?.map(|setup| setup.server),
    };
    if let Some(server) = server {
        if service::Service::from_server(&server)? == service::Service::Gdrive {
            return Err(Error::Usage(
                "--into-folder cannot be used with Google Drive: Drive does not give the app files uploaded by its desktop client; publish without --into-folder"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// Refuse an `--into-folder` that is not a folder, or that is, holds or sits inside `--folder` or
/// a protected folder. `inside`, the folder the publish writes in, is judged too: a link below
/// `into` may lead elsewhere.
fn refuse_into_overlaps(into: &Path, inside: &Path, folder: &Path, cx: &Context) -> Result<()> {
    if !into.is_dir() {
        return Err(Error::Usage(format!(
            "--into-folder {} is not an existing folder; name the folder your sync client uploads",
            into.display()
        )));
    }
    let written = [resolve(into)?, resolve(inside)?];
    let hits = |other: &Path| written.iter().any(|path| overlaps(path, other));
    if hits(&resolve(folder)?) {
        return Err(Error::DestinationConflict(
            "--into-folder and --folder must be separate folders, neither inside the other".into(),
        ));
    }
    for (what, path, _) in protected(cx.store, cx)? {
        if hits(&resolve(&path)?) {
            return Err(Error::DestinationConflict(format!(
                "--into-folder overlaps {what}; use a folder of its own"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------

/// Set by Ctrl-C once `install_interrupt` ran; read between chunks. A new download clears it.
static INTERRUPT: AtomicBool = AtomicBool::new(false);

/// Ask the running download to stop after its next durable checkpoint (what Ctrl-C does).
pub fn request_interrupt() {
    INTERRUPT.store(true, Ordering::SeqCst);
}

/// Route Ctrl-C to `request_interrupt`: the first stops after a durable chunk, a second ends
/// the process at once (the checkpoint on disk is still good).
pub fn install_interrupt() {
    // Clear before the handler exists, so a press that lands later is never wiped.
    INTERRUPT.store(false, Ordering::SeqCst);
    HANDLER_INSTALLED.store(true, Ordering::SeqCst);
    interrupt::install();
}

/// True once `install_interrupt` ran: from then on only Ctrl-C sets `INTERRUPT`.
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Return the shared Ctrl-C flag, clearing any stale in-process stop when `install_interrupt` has
/// not been installed (`run_with` / `run_with_net`).
pub(super) fn prepare_interrupt() -> &'static AtomicBool {
    if !HANDLER_INSTALLED.load(Ordering::SeqCst) {
        INTERRUPT.store(false, Ordering::SeqCst);
    }
    &INTERRUPT
}

#[cfg(unix)]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    const SIGINT: i32 = 2;
    static SEEN: AtomicBool = AtomicBool::new(false);
    extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
        fn _exit(status: i32) -> !;
    }
    extern "C" fn on_signal(_: i32) {
        if SEEN.swap(true, Ordering::SeqCst) {
            // SAFETY: `_exit` is async-signal-safe and never returns.
            unsafe { _exit(130) }
        }
        super::request_interrupt();
    }
    pub fn install() {
        SEEN.store(false, Ordering::SeqCst);
        let handler = on_signal as extern "C" fn(i32) as usize;
        // SAFETY: the handler only touches atomics and calls `_exit`.
        unsafe {
            signal(SIGINT, handler);
        }
    }
}

#[cfg(windows)]
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    type Handler = unsafe extern "system" fn(u32) -> i32;
    static SEEN: AtomicBool = AtomicBool::new(false);
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }
    unsafe extern "system" fn on_event(event: u32) -> i32 {
        // CTRL_C_EVENT 0 and CTRL_BREAK_EVENT 1; the first is ours, the second ends the process.
        if event > 1 || SEEN.swap(true, Ordering::SeqCst) {
            return 0;
        }
        super::request_interrupt();
        1
    }
    pub fn install() {
        SEEN.store(false, Ordering::SeqCst);
        // SAFETY: `on_event` is a valid console handler that only touches atomics.
        unsafe {
            SetConsoleCtrlHandler(Some(on_event), 1);
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod interrupt {
    pub fn install() {}
}

#[derive(Serialize)]
struct DownloadData {
    #[serde(flatten)]
    progress: Progress,
    /// Files this run fetched and published.
    downloaded_files: u64,
    /// Files already in the destination and verified.
    skipped_files: u64,
    /// Payload bytes this run received (a resumed prefix is not counted).
    bytes_fetched: u64,
}

#[derive(Serialize)]
struct CleanupData {
    cleaned: bool,
}

#[derive(Serialize)]
struct ManifestData {
    app_id: String,
    path: String,
    files_total: u64,
    bytes_total: u64,
    digest: String,
    build_id: Option<String>,
    nx_game_abi: Option<String>,
}

#[derive(Serialize)]
struct IntoFolderData {
    app_id: String,
    os: String,
    remote_root: String,
    manifest_path: String,
    /// The folder on disk that now holds the game.
    folder: String,
    files_total: u64,
    bytes_total: u64,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct PublishData {
    app_id: String,
    os: String,
    remote_root: String,
    files_total: u64,
    files_uploaded: u64,
    files_skipped: u64,
    bytes_total: u64,
    bytes_uploaded: u64,
    manifest_path: String,
    /// The second cloud's result, only with `--mirror` (absent otherwise, so the single-cloud
    /// envelope is unchanged).
    #[serde(skip_serializing_if = "Option::is_none")]
    secondary: Option<Box<PublishData>>,
}

/// The envelope's `data` for one cloud's publish. `secondary` is filled only by the mirror path.
fn publish_data(
    app_id: &str,
    os: HostOs,
    published: &gamefiles::publish::Published,
) -> PublishData {
    PublishData {
        app_id: app_id.to_string(),
        os: os.token().to_string(),
        remote_root: published.remote_root.clone(),
        files_total: published.files_total,
        files_uploaded: published.files_uploaded,
        files_skipped: published.files_skipped,
        bytes_total: published.bytes_total,
        bytes_uploaded: published.bytes_uploaded,
        manifest_path: published.manifest_path.clone(),
        secondary: None,
    }
}

/// The one line printed before a retry wait. `Unreachable` is the idle timeout (no answer
/// within `IDLE_TIMEOUT`); a rate limit and any other retryable error are answers from the
/// server. The error's `Display` text is already safe to print.
pub(super) fn retry_line(attempt: u32, limit: u32, delay: Duration, error: &Error) -> String {
    let wait = delay.as_secs();
    match error {
        Error::Unreachable(_) => format!(
            "save-relay: no answer for {} s; trying again in {wait} s (attempt {attempt} of {limit})",
            IDLE_TIMEOUT.as_secs()
        ),
        Error::RateLimited { .. } => format!(
            "save-relay: the server asked us to wait; trying again in {wait} s (attempt {attempt} of {limit})"
        ),
        other => format!(
            "save-relay: the server answered with an error ({other}); trying again in {wait} s (attempt {attempt} of {limit})"
        ),
    }
}

fn options(
    chunk: Option<u64>,
    retries: Option<u32>,
    legacy_root: &Option<String>,
    expect_build_ids: Vec<String>,
    expect_abi: Option<String>,
    protected: Vec<PathBuf>,
) -> Options {
    let defaults = Options::default();
    Options {
        protected,
        chunk: chunk.unwrap_or(DEFAULT_CHUNK),
        retries: retries.unwrap_or(defaults.retries),
        layout: match legacy_root {
            Some(root) => Layout::Legacy { root: root.clone() },
            None => Layout::Standard,
        },
        expect_build_ids,
        expect_abi,
        ..defaults
    }
}

/// Run `work` with the game source of the configured service; a rotated refresh token is stored
/// the moment it is issued (`service::storing_game_rotation`). After "turn off save sync" this
/// falls back to the game-files record and its own account, so installs keep working.
fn with_source<T>(
    cx: &Context,
    work: impl FnOnce(&dyn crate::gamefiles::GameSource) -> Result<T>,
) -> Result<T> {
    let opened = service::open_game_files_source(
        cx.store,
        cx.creds,
        cx.net.transport.clone(),
        cx.net.clock,
        &cx.net.clients,
    )?;
    service::storing_game_rotation(&opened, cx.creds, || work(opened.source.as_ref()))
}

/// Run `work` with a `Remote` for the configured service: the publisher uses its checked
/// `publish_file` helper. A set-up machine opens its service from the config (a rotated
/// refresh token is stored the moment it is issued); after "turn off save sync" the game-files
/// record and its own account are used, as the game-file downloads do.
fn with_publish_remote<T>(cx: &Context, work: impl FnOnce(&dyn Remote) -> Result<T>) -> Result<T> {
    if let Some(config) = cx.store.load_config()? {
        let opened = service::open_with(
            &config,
            cx.creds,
            cx.net.transport.clone(),
            cx.net.clock,
            &cx.net.clients,
        )?;
        return service::storing_rotation(opened.tokens.as_ref(), &config, cx.creds, || {
            work(&*opened.remote)
        });
    }
    let setup = cx.store.load_game_files_setup()?.ok_or(Error::NotSetUp)?;
    let service = service::Service::from_server(&setup.server)?;
    let account = service::game_files_account(service, &setup.user)?;
    let secret = cx.creds.get(&account)?.ok_or(Error::NotSetUp)?;
    let transport = cx.net.transport.clone();
    if !service.uses_oauth() {
        let url = crate::webdav::files_url(&setup.server, &setup.user)?;
        let remote = crate::webdav::WebDav::new(&url, &setup.user, secret, transport);
        return work(&remote);
    }
    let client = service::client_for(service, &cx.net.clients, setup.client_kind.as_deref())?;
    let provider =
        crate::oauth::provider(service).ok_or_else(|| Error::Usage("no OAuth provider".into()))?;
    let tokens =
        crate::oauth::TokenSource::new(provider, client, secret, transport.clone(), cx.net.clock);
    let handle = tokens.clone();
    let remote: Box<dyn Remote> = match service {
        service::Service::Gdrive => {
            Box::new(crate::gdrive::Drive::new(tokens, transport, cx.net.clock))
        }
        _ => Box::new(crate::dropbox::Dropbox::new(tokens, transport)),
    };
    let result = handle.storing_rotation_in(cx.creds, &account, || work(&*remote));
    if let Some(rotated) = handle.rotated() {
        cx.creds
            .set(&account, &rotated)
            .map_err(|error| match error {
                Error::Credentials(why) => Error::TokenNotStored(why),
                other => Error::TokenNotStored(other.code().to_string()),
            })?;
    }
    result
}

/// Run `work` with a `Remote` for the configured service and the second cloud's, for
/// `publish --mirror`: the primary is opened as `with_publish_remote` opens it and the second
/// through `service::open_mirror`, both with their rotated refresh token stored. No second cloud
/// recorded (or no primary config) is `Error::Usage` naming `--mirror`.
fn with_publish_mirrors<T>(
    cx: &Context,
    work: impl FnOnce(&dyn Remote, &dyn Remote) -> Result<T>,
) -> Result<T> {
    let Some(config) = cx.store.load_config()? else {
        return Err(mirror_needs_second_cloud());
    };
    let mirror = cx
        .store
        .load_mirror()?
        .ok_or_else(mirror_needs_second_cloud)?;
    let primary = service::open_with(
        &config,
        cx.creds,
        cx.net.transport.clone(),
        cx.net.clock,
        &cx.net.clients,
    )?;
    let secondary = service::open_mirror(
        &config,
        &mirror,
        cx.creds,
        cx.net.transport.clone(),
        cx.net.clock,
        &cx.net.clients,
    )?;
    let secondary_config = crate::local::Config {
        format: crate::local::FORMAT,
        server: mirror.server.clone(),
        user: mirror.user.clone(),
        root: config.root.clone(),
        device: config.device.clone(),
    };
    service::storing_rotation(primary.tokens.as_ref(), &config, cx.creds, || {
        service::storing_rotation(
            secondary.tokens.as_ref(),
            &secondary_config,
            cx.creds,
            || work(&*primary.remote, &*secondary.remote),
        )
    })
}

/// `--mirror` needs a second cloud; the flag is named so the message is a useful hint.
fn mirror_needs_second_cloud() -> Error {
    Error::Usage(
        "--mirror needs a second cloud: set one up with 'setup --service <gdrive|dropbox> --mirror'"
            .into(),
    )
}

/// Run one `game-files` command. Text mode prints progress lines to `stdout` while a download
/// runs; `--json` prints nothing until the one envelope the caller prints.
pub(super) fn execute(
    command: &GameFilesCommand,
    json: bool,
    stdout: &mut dyn Write,
    mut stderr: Option<&mut dyn Write>,
    cx: &Context,
) -> Result<Outcome> {
    match command {
        GameFilesCommand::Plan {
            app_id,
            dest,
            state,
            legacy_root,
            expect_build_ids,
            expect_abi,
        } => {
            let protected = refuse_overlaps(Some(dest), state, cx.store, cx)?;
            let plan = with_source(cx, |source| {
                engine::plan(
                    source,
                    app_id,
                    dest,
                    state,
                    &options(
                        None,
                        None,
                        legacy_root,
                        expect_build_ids.clone(),
                        expect_abi.clone(),
                        protected,
                    ),
                )
            })?;
            let text = format!(
                "{}: {} files in {}, {} to fetch ({} already present, {} partly fetched, {} missing{}).{}",
                plan.app_id,
                plan.files_total,
                plan.remote_root,
                bytes(plan.bytes_to_fetch),
                plan.files_present,
                plan.files_partial,
                plan.files_missing,
                if plan.conflict_count > 0 {
                    format!(", {} in the way", plan.conflict_count)
                } else {
                    String::new()
                },
                match plan.bytes_free {
                    Some(free) if free < plan.bytes_to_fetch => format!(
                        " This drive has only {} free: a download would stop with storage_full.",
                        bytes(free)
                    ),
                    _ => String::new(),
                }
            );
            Ok(outcome("game-files-plan", &plan, text, 0))
        }
        GameFilesCommand::Download {
            app_id,
            dest,
            state,
            chunk,
            retries,
            legacy_root,
            expect_build_ids,
            expect_abi,
            read_only,
        } => {
            let protected = refuse_overlaps(Some(dest), state, cx.store, cx)?;
            refuse_foreign_state(state)?;
            // The real binary cleared it before installing its handler (`install_interrupt`);
            // an early Ctrl-C must survive until here. Embedded runs start clean.
            let interrupt = prepare_interrupt();
            let mut shown = Shown::default();
            let mut run_options = options(
                *chunk,
                *retries,
                legacy_root,
                expect_build_ids.clone(),
                expect_abi.clone(),
                protected,
            );
            run_options.read_only = *read_only;
            // The engine's callback must be `'static`, so a caller's writer cannot be reached from
            // it: with a writer the lines queue up and go out at the next progress line and when
            // the run ends; with none they go straight to the process's standard error.
            let queued = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            if !json {
                let queued = std::sync::Arc::clone(&queued);
                let direct = stderr.is_none();
                run_options.retry_notice =
                    Some(std::sync::Arc::new(move |attempt, limit, delay, error| {
                        let line = retry_line(attempt, limit, delay, error);
                        if direct {
                            let _ = writeln!(std::io::stderr().lock(), "{line}");
                        } else if let Ok(mut lines) = queued.lock() {
                            lines.push(line);
                        }
                    }));
            }
            let flush = |stderr: &mut Option<&mut dyn Write>| {
                let lines = queued.lock().map(|mut l| std::mem::take(&mut *l));
                if let (Some(out), Ok(lines)) = (stderr.as_mut(), lines) {
                    for line in lines {
                        let _ = writeln!(out, "{line}");
                    }
                }
            };
            let report = with_source(cx, |source| {
                engine::run_report(
                    source,
                    app_id,
                    dest,
                    state,
                    &run_options,
                    interrupt,
                    &mut |progress| {
                        if !json {
                            flush(&mut stderr);
                            shown.line(progress, stdout);
                        }
                    },
                )
            });
            flush(&mut stderr);
            let report = report?;
            let (text, code) = match report.progress.state {
                State::Cancelled => (
                    format!(
                        "Stopped at {} of {} files ({} of {}). Run the same command again to continue.",
                        report.progress.files_done,
                        report.progress.files_total,
                        bytes(report.progress.bytes_done),
                        bytes(report.progress.bytes_total),
                    ),
                    EXIT_CANCELLED,
                ),
                _ => (
                    format!(
                        "{}: complete, {} files ({} fetched now, {} already there).",
                        report.progress.app_id,
                        report.progress.files_total,
                        report.downloaded_files,
                        report.skipped_files
                    ),
                    0,
                ),
            };
            let data = DownloadData {
                progress: report.progress,
                downloaded_files: report.downloaded_files,
                skipped_files: report.skipped_files,
                bytes_fetched: report.bytes_fetched,
            };
            Ok(outcome("game-files-download", &data, text, code))
        }
        GameFilesCommand::Installed {
            app_id,
            dest,
            state,
            verify,
        } => {
            // An offline answer: the engine reads the state folder and the game folder only.
            refuse_overlaps(Some(dest), state, cx.store, cx)?;
            let installed = if *verify {
                engine::installed_verified(app_id, dest, state)?
            } else {
                engine::installed(app_id, dest, state)?
            };
            let text = if installed.busy {
                format!(
                    "{}: busy: another download is using this state folder; ask again when it finishes.",
                    installed.app_id
                )
            } else if installed.ready && installed.verified {
                format!(
                    "{}: ready (every file verified against the install record).",
                    installed.app_id
                )
            } else if installed.ready {
                format!(
                    "{}: ready (sizes checked; file contents not verified; use --verify to check them).",
                    installed.app_id
                )
            } else if let Some(path) = installed.changed.as_deref() {
                format!(
                    "{}: not ready: {path} has changed (its SHA-256 differs from the install record); run the download again.",
                    installed.app_id
                )
            } else if let Some(path) = installed.missing.as_deref() {
                format!(
                    "{}: not ready: {path} is missing or the wrong size.",
                    installed.app_id
                )
            } else if let Some(hint) = installed.hint.as_deref() {
                format!("{}: not ready: {hint}.", installed.app_id)
            } else {
                format!("{}: not ready.", installed.app_id)
            };
            Ok(outcome("game-files-installed", &installed, text, 0))
        }
        GameFilesCommand::Cleanup { state } => {
            refuse_overlaps(None, state, cx.store, cx)?;
            refuse_foreign_state(state)?;
            let cleaned = engine::cleanup(state)?;
            let text = if cleaned {
                "Removed the partial downloads and checkpoints. Downloaded game files were kept."
            } else {
                "Nothing was removed: an unfinished update is waiting for its game folder, which is not there. Bring the folder back, or run the download again to install afresh."
            };
            Ok(outcome(
                "game-files-cleanup",
                &CleanupData { cleaned },
                text.into(),
                0,
            ))
        }
        GameFilesCommand::Manifest {
            app_id,
            folder,
            build_id,
            abi,
            legacy_root,
        } => {
            let mode = match legacy_root.as_deref() {
                Some(root) => manifest::Mode::Legacy { root },
                None => manifest::Mode::Standard,
            };
            let manifest = manifest::Manifest::scan_with(
                folder,
                app_id,
                build_id.as_deref(),
                abi.as_deref(),
                mode,
                &HashMap::new(),
            )?;
            let path = manifest.write_to_with(folder, mode)?;
            let data = ManifestData {
                app_id: manifest.app_id,
                path: path.to_string_lossy().into_owned(),
                files_total: manifest.files.len() as u64,
                bytes_total: manifest.total_bytes,
                digest: manifest.digest,
                build_id: manifest.build_id,
                nx_game_abi: manifest.nx_game_abi,
            };
            let text = format!(
                "{}: wrote {} ({} files, {})",
                data.app_id,
                path.display(),
                data.files_total,
                bytes(data.bytes_total),
            );
            Ok(outcome("game-files-manifest", &data, text, 0))
        }
        GameFilesCommand::Publish {
            app_id,
            os,
            folder,
            build_id,
            abi,
            legacy_root,
            mirror,
            into_folder,
        } => {
            let mode = match legacy_root.as_deref() {
                Some(root) => manifest::Mode::Legacy { root },
                None => manifest::Mode::Standard,
            };
            if into_folder.is_some() {
                refuse_drive_folder(cx.store)?;
            }
            // Scan (and validate) the folder first, so a refused path fails before any upload,
            // and rebuild its own `manifest.json` the `manifest` command would write.
            let manifest = manifest::Manifest::scan_with(
                folder,
                app_id,
                build_id.as_deref(),
                abi.as_deref(),
                mode,
                &HashMap::new(),
            )?;
            let layout = match legacy_root.as_deref() {
                Some(root) => Layout::Legacy {
                    root: root.to_string(),
                },
                None => Layout::Standard,
            };
            if let Some(into) = into_folder {
                // The prepared folder is only read: its manifest is written in the copy.
                let inside = match legacy_root.as_deref() {
                    Some(root) => into.join(Path::new(root).parent().unwrap_or(Path::new(""))),
                    None => into.join("game-files").join(app_id),
                };
                refuse_into_overlaps(into, &inside, folder, cx)?;
                let done = gamefiles::publish::publish_into_folder(
                    folder,
                    &manifest,
                    &layout,
                    *os,
                    into,
                    gamefiles::publish::FOLDER_TRIES,
                    gamefiles::publish::FOLDER_WAIT,
                )?;
                let data = IntoFolderData {
                    app_id: manifest.app_id,
                    os: os.token().to_string(),
                    remote_root: done.remote_root,
                    manifest_path: done.manifest_path,
                    folder: done.target.to_string_lossy().into_owned(),
                    files_total: done.files_total,
                    bytes_total: done.bytes_total,
                    warnings: done.warnings,
                };
                let mut text = format!(
                    "{}: put {} files ({}) into {}; the sync client uploads them from there.",
                    data.app_id,
                    data.files_total,
                    bytes(data.bytes_total),
                    data.folder,
                );
                for warning in &data.warnings {
                    text.push_str(&format!("\nwarning: {warning}"));
                }
                return Ok(outcome("game-files-publish", &data, text, 0));
            }
            manifest.write_to_with(folder, mode)?;
            if *mirror {
                let done = with_publish_mirrors(cx, |primary, secondary| {
                    gamefiles::publish::publish_mirrored(
                        primary,
                        secondary,
                        folder,
                        &manifest,
                        &layout,
                        *os,
                        &mut |line| {
                            if !json {
                                let _ = writeln!(stdout, "{line}");
                            }
                        },
                    )
                })?;
                let mut data = publish_data(&manifest.app_id, *os, &done.primary);
                let second = publish_data(&manifest.app_id, *os, &done.secondary);
                let text = format!(
                    "{}: published {} files ({}) to {} and {} ({} uploaded, {} unchanged).",
                    data.app_id,
                    data.files_total,
                    bytes(data.bytes_total),
                    data.remote_root,
                    second.remote_root,
                    data.files_uploaded,
                    data.files_skipped,
                );
                data.secondary = Some(Box::new(second));
                return Ok(outcome("game-files-publish", &data, text, 0));
            }
            let published = with_publish_remote(cx, |remote| {
                gamefiles::publish::publish(remote, folder, &manifest, &layout, *os, &mut |line| {
                    if !json {
                        let _ = writeln!(stdout, "{line}");
                    }
                })
            })?;
            let data = publish_data(&manifest.app_id, *os, &published);
            let text = format!(
                "{}: published {} files ({}) to {} ({} uploaded, {} unchanged).",
                data.app_id,
                data.files_total,
                bytes(data.bytes_total),
                data.remote_root,
                data.files_uploaded,
                data.files_skipped,
            );
            Ok(outcome("game-files-publish", &data, text, 0))
        }
    }
}

/// Throttles the text progress: a line when a file finishes, the file in flight changes, or
/// five more percent of the bytes are in.
#[derive(Default)]
struct Shown {
    files: Option<u64>,
    current: Option<String>,
    step: u64,
}

impl Shown {
    fn line(&mut self, progress: &Progress, stdout: &mut dyn Write) {
        if progress.state != State::Running {
            return;
        }
        let step = progress
            .bytes_done
            .saturating_mul(20)
            .checked_div(progress.bytes_total)
            .unwrap_or(0);
        if self.files == Some(progress.files_done)
            && self.current == progress.current
            && self.step == step
        {
            return;
        }
        self.files = Some(progress.files_done);
        self.current = progress.current.clone();
        self.step = step;
        let _ = writeln!(
            stdout,
            "{}: {}/{} files, {} of {}{}",
            progress.app_id,
            progress.files_done,
            progress.files_total,
            bytes(progress.bytes_done),
            bytes(progress.bytes_total),
            progress
                .current
                .as_deref()
                .map(|c| format!(" ({c})"))
                .unwrap_or_default(),
        );
    }
}

/// `1.5 MiB` style, for people.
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

impl From<GameFilesCommand> for Command {
    fn from(command: GameFilesCommand) -> Command {
        Command::GameFiles(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_line_words_the_three_cases() {
        let wait = Duration::from_secs(4);
        assert_eq!(
            retry_line(1, 5, wait, &Error::Unreachable("secret detail".into())),
            "save-relay: no answer for 60 s; trying again in 4 s (attempt 1 of 5)"
        );
        let busy = Error::RateLimited {
            message: "slow down".into(),
            retry_after_secs: Some(4),
        };
        assert_eq!(
            retry_line(2, 5, wait, &busy),
            "save-relay: the server asked us to wait; trying again in 4 s (attempt 2 of 5)"
        );
        let broken = Error::Server("dropbox 503".into());
        assert_eq!(
            retry_line(3, 5, wait, &broken),
            format!(
                "save-relay: the server answered with an error ({broken}); trying again in 4 s (attempt 3 of 5)"
            )
        );
    }

    #[test]
    fn a_ctrl_c_before_install_is_cleared_and_one_after_survives() {
        request_interrupt();
        install_interrupt();
        assert!(!INTERRUPT.load(Ordering::SeqCst), "a stale stop is cleared");
        request_interrupt();
        assert!(
            INTERRUPT.load(Ordering::SeqCst),
            "a press after install stays"
        );
        // Later runs of this test process are embedded runs again.
        INTERRUPT.store(false, Ordering::SeqCst);
        HANDLER_INSTALLED.store(false, Ordering::SeqCst);
    }

    #[test]
    fn engine_names_are_recognised_and_nothing_else() {
        let id = "0123456789abcdef0123456789abcdef";
        for name in [
            ".save-relay-state",
            "lock",
            "session.json",
            "session.json.tmp",
            "prepared-index.json",
            "prepared-index.json.tmp",
            "installed.json",
            "installed.json.tmp",
            "update.json",
            "update.json.tmp",
            "placed.jsonl",
            "placed.jsonl.tmp",
            "update.aside.1.json",
            "old",
            "kept",
        ] {
            assert!(engine::is_state_name(name), "{name}");
        }
        assert!(!engine::is_state_name("notes.txt"));
        assert!(!engine::is_state_name("update.aside.json"));
        assert!(!engine::is_state_name("update.aside.01.json"));
        assert!(!engine::is_state_name(".session.json.12-3.craft_tmp"));
        for ext in ["part", "json", "json.tmp"] {
            assert!(engine::is_part_name(&format!("{id}.{ext}")), "{ext}");
        }
        assert!(!engine::is_part_name(
            "0123456789ABCDEF0123456789abcdef.part"
        ));
        assert!(!engine::is_part_name("notes"));
        assert!(!engine::is_part_name(&format!(".{id}.json.12-3.craft_tmp")));
        assert!(engine::is_old_name(id));
        assert!(!engine::is_old_name("0123456789ABCDEF0123456789abcdef"));
        assert!(!engine::is_old_name("notes.txt"));
        assert!(!engine::is_old_name(&format!("{id}.part")));
    }

    #[test]
    fn a_state_folder_may_hold_the_safety_folder_but_no_file_of_that_name() {
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let state =
            Scratch(std::env::temp_dir().join(format!("sr-cli-safety-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&state.0);
        std::fs::create_dir_all(state.0.join("safety/20261031T195100Z/1")).unwrap();
        refuse_foreign_state(&state.0).unwrap();
        std::fs::remove_dir_all(state.0.join("safety")).unwrap();
        std::fs::write(state.0.join("safety"), b"x").unwrap();
        let file = refuse_foreign_state(&state.0);
        assert_eq!(file.unwrap_err().code(), "destination_conflict");
    }

    #[cfg(windows)]
    #[test]
    fn different_drives_are_different_volumes() {
        assert!(same_volume(Path::new(r"C:\a"), Path::new(r"c:\b\c")));
        assert!(!same_volume(Path::new(r"C:\a"), Path::new(r"D:\a")));
    }
}
