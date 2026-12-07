//! `save-relay install-wrap` (SPEC.md M13): put `save-relay wrap -- %command%` in the launch
//! options of the Steam games picked, in every Steam user's
//! `<root>/userdata/<id>/config/localconfig.vdf`
//! (`UserLocalConfigStore/Software/Valve/Steam/apps/<app id>/LaunchOptions`).
//!
//! Steam must not be running (it rewrites the file when it quits): refused with
//! `Error::SteamRunning`, and Steam is never closed for the person. A dated backup goes next to
//! the file before the first change. An existing launch option is kept by wrapping it, the
//! change is idempotent, and `--remove` undoes only save-relay's part. The text rules are pure.

use crate::api::{InstallWrapApp, InstallWrapData, InstallWrapSkipReason, InstallWrapSkipped};
use crate::error::{Error, Result};
use crate::platform::Platform;
use crate::stamp;
use crate::steam;
use crate::steam::vdf::{self, Vdf};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The words that mark save-relay's part of a launch option.
pub const MARKER: &str = "wrap --";

/// Steam's placeholder for the game's own command line.
const COMMAND: &str = "%command%";

/// Where Steam keeps its process id on Linux, relative to the home folder: the classic folder,
/// the XDG one, and the Flatpak one. Any of them naming a live process means Steam runs.
const LINUX_PID_FILES: [&str; 3] = [
    ".steam/steam.pid",
    ".local/share/Steam/steam.pid",
    ".var/app/com.valvesoftware.Steam/.local/share/Steam/steam.pid",
];

/// Steam's process id on Mac, relative to the home folder (unverified on a real Mac: see the
/// steam_running doc).
const MAC_PID_FILE: &str = "Library/Application Support/Steam/steam.pid";

/// The launch option with save-relay around it. `binary` is the save-relay program's path,
/// in double quotes when it holds a space or on Windows. `current` empty or `None`:
/// `<binary> wrap -- %command%`. `current` holding `%command%` (`gamemoderun %command% -fps`):
/// `%command%` becomes `<binary> wrap -- %command%`, the rest kept. `current` with no
/// `%command%` (game arguments only, `-novid`): `<binary> wrap -- %command% -novid`. Already
/// wrapped (`is_wrapped`): unchanged.
pub fn wrapped(current: Option<&str>, binary: &str, platform: Platform) -> String {
    if let Some(current) = current {
        if is_wrapped(current) {
            return current.to_string();
        }
    }
    let invocation = format!("{} {MARKER} {COMMAND}", program(binary, platform));
    let base = match current {
        Some(current) if current.contains(COMMAND) => current.to_string(),
        Some(current) if !current.is_empty() => format!("{COMMAND} {current}"),
        _ => COMMAND.to_string(),
    };
    base.replacen(COMMAND, &invocation, 1)
}

/// True when `current` has save-relay's part: a program path ending in `save-relay` or
/// `save-relay.exe` (quoted or not) followed by `MARKER %command%`.
pub fn is_wrapped(current: &str) -> bool {
    locate(current).is_some()
}

/// The inverse of `wrapped`: the launch option with save-relay's part taken out (`None` when
/// nothing else was there). Not wrapped: `current` unchanged (`None` for an empty one).
///
/// Exact for every text except these groups, which come back as shown. `wrapped` writes the same
/// text for the members of each group, so no function can tell them apart:
/// - `None`, `""` and `%command%` alone: all three come back `None`.
/// - `%command%` at the start of the option, followed by a space: `unwrapped` drops that
///   `%command%` and one space after it. So `%command% -novid` comes back as `-novid` (the text
///   `-novid` wraps to too), `%command%  -novid` (two spaces) as ` -novid`, `%command% ` (one
///   trailing space) as `None`, and `%command% %command% -fps` as `%command% -fps`.
/// - An option `is_wrapped` already: `wrapped` keeps it, so `unwrapped` takes save-relay's part
///   out. `/opt/save-relay/save-relay wrap -- %command%` comes back as `None`.
pub fn unwrapped(current: &str) -> Option<String> {
    let Some((start, command)) = locate(current) else {
        return (!current.is_empty()).then(|| current.to_string());
    };
    let head = &current[..start];
    let tail = &current[command + COMMAND.len()..];
    let text = if head.is_empty() {
        match tail.strip_prefix(' ') {
            Some(rest) => rest.to_string(),
            None => format!("{COMMAND}{tail}"),
        }
    } else {
        format!("{head}{COMMAND}{tail}")
    };
    (!text.is_empty() && text != COMMAND).then_some(text)
}

/// The `LaunchOptions` of `app_id` in a parsed `localconfig.vdf`.
pub fn launch_options(config: &Vdf, app_id: u32) -> Option<String> {
    let id = app_id.to_string();
    config
        .get_path(&option_path(&id))?
        .as_str()
        .map(str::to_owned)
}

/// Set (or with `None` remove) the `LaunchOptions` of `app_id`.
pub fn set_launch_options(config: &mut Vdf, app_id: u32, value: Option<&str>) {
    let id = app_id.to_string();
    config.set_path(
        &option_path(&id),
        value.map(|text| Vdf::Str(text.to_string())),
    );
}

/// The backup's file name: `localconfig.vdf.save-relay-<entry stamp>.bak`.
pub fn backup_name(file_name: &str, now: u64) -> String {
    format!("{file_name}.save-relay-{}.bak", stamp::entry_stamp(now))
}

/// The ids in `known` that some library holds installed, sorted, without repeats. The ludusavi
/// index knows every Steam game, installed or not: `install-wrap --all-known` writes only these.
pub fn installed_among(
    libraries: &[steam::Library],
    known: impl IntoIterator<Item = u32>,
) -> Vec<u32> {
    let installed: BTreeSet<u32> = libraries
        .iter()
        .flat_map(|library| library.apps.iter().copied())
        .collect();
    let wanted: BTreeSet<u32> = known.into_iter().collect();
    wanted.intersection(&installed).copied().collect()
}

/// The variable the integration tests set (issue #329): in a debug build, `1` makes
/// `steam_running` answer true and `0` false without looking at the host, so a test with a
/// fixture Steam folder does not depend on a real Steam being open (on Windows the check is
/// `tasklist`, which sees the host). Any other value, or unset, runs the real check. A release
/// build never reads it.
pub const TEST_STEAM_RUNNING_VAR: &str = "SAVE_RELAY_TEST_STEAM_RUNNING";

/// The answer `TEST_STEAM_RUNNING_VAR` forces, in a debug build only; `None` otherwise.
#[cfg(debug_assertions)]
pub fn test_steam_running_from_env(var: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    match var(TEST_STEAM_RUNNING_VAR)?.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// A release build has no test override.
#[cfg(not(debug_assertions))]
pub fn test_steam_running_from_env(_: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    None
}

/// True when Steam is running. Linux (`steam_running_linux` with `/proc`): a pid in one of
/// `LINUX_PID_FILES` under `home` names a Steam process, meaning its `comm` is `steam`; failing
/// that, some numeric folder of `/proc` has a `steam` comm, which finds Flatpak Steam (its pid
/// file holds a sandbox pid, but its processes show in the host `/proc`). Mac: the pid in
/// `MAC_PID_FILE` answers `kill -0` (unverified on a real Mac: the pid file's place is from
/// Steam's usual layout). Windows: `tasklist` lists `steam.exe`. Android and iOS have no Steam:
/// false. A check that cannot run, a pid file that is not a number, or a `/proc` that cannot be
/// listed, is `Error::Io`. A debug build first honours `TEST_STEAM_RUNNING_VAR` (issue #329).
pub fn steam_running(platform: Platform, home: &Path) -> Result<bool> {
    if let Some(running) = test_steam_running_from_env(&|name| std::env::var(name).ok()) {
        return Ok(running);
    }
    match platform {
        Platform::Linux => steam_running_linux(home, Path::new("/proc")),
        Platform::Mac => match read_pid(&home.join(MAC_PID_FILE))? {
            Some(pid) => Ok(Command::new("kill")
                .arg("-0")
                .arg(pid.to_string())
                .status()?
                .success()),
            None => Ok(false),
        },
        Platform::Windows => {
            let listing = Command::new("tasklist")
                .args(["/FI", "IMAGENAME eq steam.exe", "/NH"])
                .output()?;
            // A failed listing says nothing about Steam: it is an error, not "not running".
            if !listing.status.success() {
                return Err(Error::Io(format!(
                    "tasklist failed ({}): {}",
                    listing.status,
                    String::from_utf8_lossy(&listing.stderr).trim()
                )));
            }
            Ok(String::from_utf8_lossy(&listing.stdout)
                .lines()
                .any(|line| {
                    line.split_whitespace()
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case("steam.exe"))
                }))
        }
        Platform::Android | Platform::Ios => Ok(false),
    }
}

/// The whole command, after the caller refused with `Error::SteamRunning` when
/// `steam_running` (`cli::run` does): for every user's
/// `localconfig.vdf` and every app in `app_ids`, apply `wrapped` (or `unwrapped` with
/// `remove`); unless `dry_run`, write a backup (once per file per run) and then the file via a
/// temp file and rename. Returns what changed, apps already in the wanted state left out.
/// When wrapping (`!remove`), `binary` must be named `save-relay` or `save-relay.exe`
/// (`Error::Usage` otherwise). A wrap refuses (`Error::Io`) when there is no Steam user; a user
/// without `localconfig.vdf` is reported in `skipped`. A real run with a Steam user holds
/// `<root>/userdata/.save-relay-install-wrap.lock` until it ends (`Error::Io` when it is already
/// there).
pub fn install(
    root: &Path,
    app_ids: &[u32],
    binary: &Path,
    remove: bool,
    dry_run: bool,
    platform: Platform,
    now: u64,
) -> Result<InstallWrapData> {
    let program_path = binary.display().to_string();
    if !remove && !is_program_name(&program_path) {
        return Err(Error::Usage(format!(
            "install-wrap needs the program named save-relay or save-relay.exe, not {program_path}: rename it, then run install-wrap again"
        )));
    }
    let users = steam::user_ids(root)?;
    // A wrap with no Steam user to write to is refused, not reported as done. `--remove` has
    // nothing to take out, so it reports and succeeds.
    if users.is_empty() && !remove {
        return Err(no_user(root));
    }
    // A real run with a Steam user holds the lock until it has written, or failed, so a second
    // run refuses instead of rewriting a file this run is changing.
    let _lock = if dry_run || users.is_empty() {
        None
    } else {
        Some(InstallLock::take(&root.join("userdata"))?)
    };
    let mut changed = Vec::new();
    let mut skipped = Vec::new();
    let mut backups = Vec::new();
    let mut pending: Vec<(PathBuf, Vec<u8>, fs::Permissions, Vdf)> = Vec::new();
    for user_id in &users {
        let path = root
            .join("userdata")
            .join(user_id)
            .join("config")
            .join("localconfig.vdf");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            // Steam may leave numeric userdata directories without a config (for example
            // userdata/0). They are not usable accounts; continue with the other users.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                skipped.push(InstallWrapSkipped {
                    app_id: 0,
                    name: format!("Steam user {user_id}"),
                    reason: InstallWrapSkipReason::NoLocalConfig,
                });
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // The rewritten file and its backup keep the original's permission bits on Unix and its
        // read-only attribute on Windows.
        let permissions = fs::metadata(&path)?.permissions();
        let text = String::from_utf8(bytes.clone())
            .map_err(|_| Error::Io(format!("{}: not UTF-8", path.display())))?;
        let mut config =
            vdf::parse(&text).map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
        let mut file_changed = false;
        for &app_id in app_ids {
            let before = launch_options(&config, app_id);
            let after = next_option(before.as_deref(), &program_path, remove, platform);
            if after == before {
                continue;
            }
            // A removed option is kept as "" so the key stays; `after` reports it as None.
            set_launch_options(&mut config, app_id, Some(after.as_deref().unwrap_or("")));
            changed.push(InstallWrapApp {
                app_id,
                user_id: user_id.clone(),
                before,
                after,
            });
            file_changed = true;
        }
        if file_changed {
            pending.push((path, bytes, permissions, config));
        }
    }
    // Every file is read and parsed before the first write, so a file that cannot be read or
    // parsed leaves the others as they were. A write that fails part way can still leave the
    // files before it rewritten; their backups are listed in the result.
    if !dry_run {
        for (path, bytes, permissions, config) in &pending {
            backups.push(
                write_backup(path, bytes, permissions, now)?
                    .display()
                    .to_string(),
            );
            write_config(path, config, permissions)?;
        }
    }
    let count = changed.len();
    let verb = match (remove, dry_run) {
        (false, false) => "wrapped",
        (false, true) => "would wrap",
        (true, false) => "removed save-relay from",
        (true, true) => "would remove save-relay from",
    };
    // Only a `--remove` gets here with no Steam user; a wrap was refused above.
    let message = if users.is_empty() {
        no_user(root).to_string()
    } else if count == 0 {
        "no launch option needed a change".to_string()
    } else {
        format!("{verb} {count} launch option(s)")
    };
    Ok(InstallWrapData {
        dry_run,
        changed,
        skipped,
        backups,
        message,
    })
}

/// How many of save-relay's own `localconfig.vdf` backups `uninstall` keeps in each Steam user's
/// folder: the newest ones.
pub const KEEP_BACKUPS: usize = 3;

/// The result of `uninstall` on Steam's side: the launch options taken out (the same answer
/// `install-wrap --remove` gives), and the save-relay backups deleted and kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uninstalled {
    pub removed: InstallWrapData,
    pub backups_deleted: Vec<String>,
    pub backups_kept: Vec<String>,
}

/// `save-relay uninstall`, Steam's part (the caller refused with `Error::SteamRunning` when
/// `steam_running`): take save-relay out of every launch option that has it, for every game and
/// every Steam user (`install` with `remove`, so each option goes back to what it was before and
/// a backup is written first), then `prune_backups` down to `KEEP_BACKUPS` per user. With
/// `dry_run` nothing is written or deleted. Never touches anything but `localconfig.vdf` and
/// save-relay's own backups of it.
pub fn uninstall(
    root: &Path,
    binary: &Path,
    dry_run: bool,
    platform: Platform,
    now: u64,
) -> Result<Uninstalled> {
    let app_ids = wrapped_app_ids(root)?;
    let removed = install(root, &app_ids, binary, true, dry_run, platform, now)?;
    let (backups_deleted, backups_kept) = prune_backups(root, KEEP_BACKUPS, dry_run)?;
    Ok(Uninstalled {
        removed,
        backups_deleted,
        backups_kept,
    })
}

/// The app ids whose launch option, in any Steam user's `localconfig.vdf` under `root`, has
/// save-relay's part (`is_wrapped`), sorted, without repeats. A user without the file adds
/// nothing; a file that cannot be read or parsed is `Error::Io`.
pub fn wrapped_app_ids(root: &Path) -> Result<Vec<u32>> {
    let mut ids = BTreeSet::new();
    for user_id in steam::user_ids(root)? {
        let path = localconfig_path(root, &user_id);
        let text = match fs::read(&path) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| Error::Io(format!("{}: not UTF-8", path.display())))?,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let config =
            vdf::parse(&text).map_err(|error| Error::Io(format!("{}: {error}", path.display())))?;
        let Some(Vdf::Map(apps)) = config.get_path(&APPS_PATH) else {
            continue;
        };
        for (key, app) in apps {
            let wrapped = app
                .get("LaunchOptions")
                .and_then(Vdf::as_str)
                .is_some_and(is_wrapped);
            if let (Ok(id), true) = (key.parse::<u32>(), wrapped) {
                ids.insert(id);
            }
        }
    }
    Ok(ids.into_iter().collect())
}

/// Delete save-relay's own `localconfig.vdf` backups (`backup_name`: exactly
/// `localconfig.vdf.save-relay-<stamp>.bak`) in every Steam user's config folder under `root`,
/// except the newest `keep` of each folder (the stamps sort as text, so by time). Any other file
/// there, Steam's own included, is left alone. Returns the paths deleted and the paths kept; with
/// `dry_run` nothing is deleted and the first list says what would be.
pub fn prune_backups(
    root: &Path,
    keep: usize,
    dry_run: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut deleted = Vec::new();
    let mut kept = Vec::new();
    for user_id in steam::user_ids(root)? {
        let path = localconfig_path(root, &user_id);
        let Some(folder) = path.parent() else {
            continue;
        };
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_backup_name(&name, &file_name_of(&path)) {
                names.push(name);
            }
        }
        // Newest first: the stamp is fixed-width, so the text order is the time order.
        names.sort_unstable_by(|a, b| b.cmp(a));
        for (index, name) in names.into_iter().enumerate() {
            let file = folder.join(&name);
            if index < keep {
                kept.push(file.display().to_string());
                continue;
            }
            if !dry_run {
                match fs::remove_file(&file) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            deleted.push(file.display().to_string());
        }
    }
    Ok((deleted, kept))
}

/// True for exactly what `backup_name` writes for `file_name`:
/// `<file name>.save-relay-<YYYYMMDD>T<HHMMSS>Z.bak`.
fn is_backup_name(name: &str, file_name: &str) -> bool {
    let Some(stamp) = name
        .strip_prefix(file_name)
        .and_then(|rest| rest.strip_prefix(".save-relay-"))
        .and_then(|rest| rest.strip_suffix(".bak"))
    else {
        return false;
    };
    let bytes = stamp.as_bytes();
    bytes.len() == 16
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 => *byte == b'T',
            15 => *byte == b'Z',
            _ => byte.is_ascii_digit(),
        })
}

fn localconfig_path(root: &Path, user_id: &str) -> PathBuf {
    root.join("userdata")
        .join(user_id)
        .join("config")
        .join("localconfig.vdf")
}

/// The `apps` block of a `localconfig.vdf`: one block per app id.
const APPS_PATH: [&str; 5] = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"];

/// The refusal for a wrap when `<root>/userdata` has no Steam user.
fn no_user(root: &Path) -> Error {
    Error::Io(format!(
        "no Steam user under {}/userdata: sign in to Steam once, then run install-wrap again",
        root.display()
    ))
}

/// Where save-relay's part starts in `current` (its program path's first byte) and the byte
/// index of the `%command%` after the marker. Only the first occurrence with a save-relay
/// program path counts.
fn locate(current: &str) -> Option<(usize, usize)> {
    let needle = "wrap";
    let mut from = 0;
    while let Some(offset) = current[from..].find(needle) {
        let marker = from + offset;
        from = marker + needle.len();
        if marker > 0 && !current[..marker].ends_with(char::is_whitespace) {
            continue;
        }
        let head = current[..marker].trim_end();
        let after_wrap = marker + needle.len();
        let Some(separator) = current[after_wrap..].find(" -- ") else {
            continue;
        };
        let command_from = after_wrap + separator + 4;
        if !current[command_from..].starts_with(COMMAND) {
            continue;
        }
        if let Some(start) = program_start(head) {
            return Some((start, command_from));
        }
    }
    None
}

/// Where the program path ending `head` starts, when it is a save-relay program: quoted (the
/// opening quote's index) or not (after the last whitespace).
fn program_start(head: &str) -> Option<usize> {
    let (start, token) = match head.strip_suffix('"') {
        Some(inner) => {
            let open = inner.rfind('"')?;
            (open, &inner[open + 1..])
        }
        None => {
            let start = match head.char_indices().rev().find(|(_, c)| c.is_whitespace()) {
                Some((index, c)) => index + c.len_utf8(),
                None => 0,
            };
            (start, &head[start..])
        }
    };
    let lower = token.to_ascii_lowercase();
    (lower.ends_with("save-relay") || lower.ends_with("save-relay.exe")).then_some(start)
}

/// True when the program path's last part is `save-relay` or `save-relay.exe` (any case): the
/// names `is_wrapped` finds. Another name (a release build's, `save-relay (1).exe`) would be
/// written into the launch option and never found again by `--remove` or a second run.
pub(crate) fn is_program_name(binary: &str) -> bool {
    let name = binary.rsplit(['/', '\\']).next().unwrap_or(binary);
    name.eq_ignore_ascii_case("save-relay") || name.eq_ignore_ascii_case("save-relay.exe")
}

/// The program path as it goes in the launch option: in double quotes on Windows or when it
/// holds a space.
fn program(binary: &str, platform: Platform) -> String {
    if platform == Platform::Windows || binary.contains(' ') {
        format!("\"{binary}\"")
    } else {
        binary.to_string()
    }
}

/// The `LaunchOptions` path under `apps` for an app id text.
fn option_path(id: &str) -> [&str; 7] {
    [
        "UserLocalConfigStore",
        "Software",
        "Valve",
        "Steam",
        "apps",
        id,
        "LaunchOptions",
    ]
}

/// The option after `install`: wrapped, or with save-relay's part taken out. `None` when the
/// option is not there (or not wrapped, for `remove`), so nothing changes.
fn next_option(
    before: Option<&str>,
    program_path: &str,
    remove: bool,
    platform: Platform,
) -> Option<String> {
    if remove {
        match before {
            Some(current) if is_wrapped(current) => unwrapped(current),
            _ => before.map(str::to_owned),
        }
    } else {
        Some(wrapped(before, program_path, platform))
    }
}

/// Whether Steam runs on Linux, reading processes from `proc_root` (`/proc` in the program; a
/// fake folder in the tests). A pid file in `LINUX_PID_FILES` under `home` counts only when
/// `<proc_root>/<pid>/comm` is `steam`: a live process with another name is a stale file.
/// Flatpak Steam writes its pid file from inside its own pid namespace, so that number means
/// nothing in the host's `proc_root`: when the Flatpak pid file exists and no pid file named
/// Steam, every numeric folder of `proc_root` is looked at for a `steam` comm. Without the
/// Flatpak pid file there is no scan, so a home with no Steam of its own (a test's) never sees
/// the host's. An unreadable `comm` (the process is gone, or not allowed) is skipped. A
/// `proc_root` that cannot be listed, or a pid file that is not a number, is `Error::Io`.
#[doc(hidden)]
pub fn steam_running_linux(home: &Path, proc_root: &Path) -> Result<bool> {
    for file in LINUX_PID_FILES {
        if let Some(pid) = read_pid(&home.join(file))? {
            if is_steam_comm(&proc_root.join(pid.to_string()).join("comm")) {
                return Ok(true);
            }
        }
    }
    let flatpak = LINUX_PID_FILES
        .iter()
        .find(|file| file.starts_with(".var/app/"))
        .is_some_and(|file| home.join(file).exists());
    if !flatpak {
        return Ok(false);
    }
    for entry in fs::read_dir(proc_root)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let numeric = name.to_string_lossy().bytes().all(|b| b.is_ascii_digit());
        if numeric && is_steam_comm(&entry.path().join("comm")) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// True when the `comm` file at `path` reads `steam` once trimmed. Any read error is `false`:
/// the process is gone or its name is not readable, so it is not Steam.
fn is_steam_comm(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|comm| comm.trim() == "steam")
}

/// The pid in a Steam pid file: `None` when the file is missing.
fn read_pid(path: &Path) -> Result<Option<u32>> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| Error::Io(format!("{}: not a process id", path.display()))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Write the original bytes to a new backup file beside `path`, named with `now`; a name
/// already taken (two runs in one second) moves on to the next second. The backup keeps
/// `permissions`, the original file's (permission bits on Unix, read-only attribute on
/// Windows). Refuses to overwrite.
fn write_backup(
    path: &Path,
    bytes: &[u8],
    permissions: &fs::Permissions,
    now: u64,
) -> Result<PathBuf> {
    let file_name = file_name_of(path);
    for step in 0..100 {
        let backup = path.with_file_name(backup_name(&file_name, now + step));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                // On disk before the rewrite of the file it backs up.
                file.sync_all()?;
                drop(file);
                fs::set_permissions(&backup, permissions.clone())?;
                return Ok(backup);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(Error::Io(format!(
        "no free backup name beside {}",
        path.display()
    )))
}

/// Write `config` to `path` through a temp file beside it and a rename, keeping the original's
/// `permissions` (permission bits on Unix, read-only attribute on Windows). The temp file is
/// flushed to disk and closed before the rename, so a power cut cannot leave `path` empty.
fn write_config(path: &Path, config: &Vdf, permissions: &fs::Permissions) -> Result<()> {
    let temp = path.with_file_name(format!("{}.save-relay-tmp", file_name_of(path)));
    {
        let mut file = fs::File::create(&temp)?;
        file.write_all(vdf::to_text(config).as_bytes())?;
        file.sync_all()?;
    }
    fs::set_permissions(&temp, permissions.clone())?;
    // A read-only file cannot be replaced by a rename on Windows: make the destination
    // writable first. The temp file above already carries the wanted read-only attribute, so
    // the rewritten file gets it from the rename.
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    if permissions.readonly() {
        if let Ok(metadata) = fs::metadata(path) {
            let mut writable = metadata.permissions();
            writable.set_readonly(false);
            let _ = fs::set_permissions(path, writable);
        }
    }
    let renamed = crate::transfer::rename_retrying(&temp, path);
    // A failed rename must not leave the destination writable: put its read-only attribute back.
    #[cfg(windows)]
    if renamed.is_err() && permissions.readonly() {
        if let Ok(metadata) = fs::metadata(path) {
            let mut readonly = metadata.permissions();
            readonly.set_readonly(true);
            let _ = fs::set_permissions(path, readonly);
        }
    }
    renamed?;
    Ok(())
}

/// The lock a real `install` run holds in `<root>/userdata` (where the backups go) while it reads
/// and writes the `localconfig.vdf` files. Created exclusively, so a second run refuses; removed
/// when the run ends, whether it wrote or failed.
const LOCK_NAME: &str = ".save-relay-install-wrap.lock";

struct InstallLock(PathBuf);

impl InstallLock {
    fn take(userdata: &Path) -> Result<Self> {
        let path = userdata.join(LOCK_NAME);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => Ok(Self(path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(Error::Io(format!(
                "another install-wrap is running, or one stopped: {} is there (delete it if no install-wrap is running)",
                path.display()
            ))),
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "localconfig.vdf".to_string())
}
