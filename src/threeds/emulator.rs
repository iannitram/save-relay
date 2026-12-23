//! Desktop Azahar on this machine (#397): where its user folder and SD card are, and whether it
//! runs. The folder rules are Azahar's own (`SetUserPath`), with the Flatpak folders and
//! RetroDECK's beside them; EmuDeck keeps the native Linux folders and moves the SD card with
//! Azahar's custom storage setting, which is read from its Qt config. `docs/3ds-layouts.md`,
//! "Where desktop Azahar keeps it".
//!
//! Everything about the machine is passed in ([`Env`], [`Processes`]), so each platform's table
//! is tested on any of them.

use crate::error::{Error, Result};
use crate::platform::Platform;
use std::fs;
use std::path::{Path, PathBuf};

/// Azahar's Flatpak app id on Flathub.
pub const FLATPAK_ID: &str = "org.azahar_emu.Azahar";
/// RetroDECK's Flatpak app id: its Azahar keeps the XDG folders of RetroDECK's sandbox.
pub const RETRODECK_ID: &str = "net.retrodeck.retrodeck";

const DATA_DIR: &str = "azahar-emu";
const CONFIG_FILE: &str = "qt-config.ini";

/// What [`locate`] reads about this machine.
pub struct Env<'a> {
    pub platform: Platform,
    /// An environment variable; an empty value counts as unset.
    pub var: &'a dyn Fn(&str) -> Option<String>,
    /// The folder Azahar starts in (Linux: its `user/` there is the portable user folder).
    pub current_dir: Option<PathBuf>,
    /// The folder of Azahar's program, when known (Windows: `user\` beside it is portable).
    pub exe_dir: Option<PathBuf>,
}

impl Env<'_> {
    fn path(&self, name: &str) -> Option<PathBuf> {
        (self.var)(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    /// An XDG base folder: the variable when it is absolute, else `<home>/<fallback>`.
    fn xdg(&self, name: &str, fallback: &str) -> Option<PathBuf> {
        self.path(name)
            .filter(|p| p.is_absolute())
            .or_else(|| self.path("HOME").map(|home| home.join(fallback)))
    }
}

/// One Azahar user folder and the Qt config that goes with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Install {
    /// `portable`, `native`, `flatpak` or `retrodeck`.
    pub kind: &'static str,
    pub user: PathBuf,
    pub config: PathBuf,
}

/// An [`Install`] with its SD card, after the custom storage settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Azahar {
    pub user: PathBuf,
    /// The folder that holds `Nintendo 3DS/`.
    pub sdmc: PathBuf,
}

fn install(kind: &'static str, user: PathBuf, config_dir: PathBuf) -> Install {
    Install {
        kind,
        user,
        config: config_dir.join(CONFIG_FILE),
    }
}

/// A user folder that holds its own `config/`.
fn whole(kind: &'static str, user: PathBuf) -> Install {
    let config = user.join("config");
    install(kind, user, config)
}

/// Every place an Azahar of this platform may keep its user folder, whether it exists or not, in
/// groups: within a group Azahar itself takes the first that exists.
fn places(env: &Env) -> Vec<Vec<Install>> {
    let mut groups = Vec::new();
    let home = env.path("HOME");
    match env.platform {
        Platform::Windows => {
            let mut group = Vec::new();
            if let Some(exe) = &env.exe_dir {
                group.push(whole("portable", exe.join("user")));
            }
            if let Some(roaming) = env.path("APPDATA") {
                group.push(whole("native", roaming.join("Azahar")));
            }
            groups.push(group);
        }
        Platform::Linux => {
            let mut group = Vec::new();
            if let Some(dir) = &env.current_dir {
                group.push(whole("portable", dir.join("user")));
            }
            if let (Some(data), Some(config)) = (
                env.xdg("XDG_DATA_HOME", ".local/share"),
                env.xdg("XDG_CONFIG_HOME", ".config"),
            ) {
                group.push(install(
                    "native",
                    data.join(DATA_DIR),
                    config.join(DATA_DIR),
                ));
            }
            groups.push(group);
            if let Some(home) = home {
                for (kind, id) in [("flatpak", FLATPAK_ID), ("retrodeck", RETRODECK_ID)] {
                    let app = home.join(".var/app").join(id);
                    groups.push(vec![install(
                        kind,
                        app.join("data").join(DATA_DIR),
                        app.join("config").join(DATA_DIR),
                    )]);
                }
            }
        }
        Platform::Mac => {
            let mut group = Vec::new();
            if let Some(dir) = &env.current_dir {
                group.push(whole("portable", dir.join("user")));
            }
            let data = env.xdg("XDG_DATA_HOME", ".local/share");
            let config = env.xdg("XDG_CONFIG_HOME", ".config");
            let cache = env.xdg("XDG_CACHE_HOME", ".cache");
            // Azahar keeps the XDG folders when any of the three exists from an earlier setup.
            let xdg_in_use = [&data, &config, &cache]
                .iter()
                .any(|base| base.as_ref().is_some_and(|b| b.join(DATA_DIR).exists()));
            match (data, config) {
                (Some(data), Some(config)) if xdg_in_use => group.push(install(
                    "native",
                    data.join(DATA_DIR),
                    config.join(DATA_DIR),
                )),
                _ => {
                    if let Some(home) = home {
                        group.push(whole(
                            "native",
                            home.join("Library/Application Support/Azahar"),
                        ));
                    }
                }
            }
            groups.push(group);
        }
        Platform::Android | Platform::Ios => {}
    }
    groups
}

/// The user folders that exist, one per group.
pub fn installs(env: &Env) -> Vec<Install> {
    places(env)
        .into_iter()
        .filter_map(|group| group.into_iter().find(|i| i.user.is_dir()))
        .collect()
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The Azahar to work on. `user_dir` (`--user-dir`) always wins; else the one user folder that
/// exists. None, or more than one, is `Error::Usage` naming them.
pub fn locate(env: &Env, user_dir: Option<&Path>) -> Result<Azahar> {
    let found = match user_dir {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(Error::Usage(format!(
                    "--user-dir {}: not a folder",
                    dir.display()
                )));
            }
            places(env)
                .into_iter()
                .flatten()
                .find(|i| same_folder(&i.user, dir))
                .unwrap_or_else(|| whole("given", dir.to_path_buf()))
        }
        None => {
            let mut found = installs(env);
            if found.len() > 1 {
                let list: Vec<String> = found
                    .iter()
                    .map(|i| format!("{} ({})", i.user.display(), i.kind))
                    .collect();
                return Err(Error::Usage(format!(
                    "more than one Azahar user folder; pass one as --user-dir: {}",
                    list.join(", ")
                )));
            }
            found.pop().ok_or_else(|| {
                Error::Usage(
                    "no Azahar user folder found; start Azahar once, or pass --user-dir".into(),
                )
            })?
        }
    };
    let sdmc = sdmc_dir(&found)?;
    Ok(Azahar {
        user: found.user,
        sdmc,
    })
}

/// The SD card folder: `<user>/sdmc`, or the custom one from Azahar's Qt config. A setting that
/// cannot be honoured is refused, never passed over.
fn sdmc_dir(install: &Install) -> Result<PathBuf> {
    let default = install.user.join("sdmc");
    let bytes = match fs::read(&install.config) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(default),
        Err(error) => return Err(Error::Io(format!("{}: {error}", install.config.display()))),
    };
    let refuse = |why: &str| {
        Error::StateInvalid(format!(
            "Azahar's config {}: {why}",
            install.config.display()
        ))
    };
    let text = String::from_utf8(bytes).map_err(|_| refuse("is not UTF-8"))?;
    // Qt reads past a byte-order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut settings = std::collections::BTreeMap::new();
    let mut in_storage = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            in_storage = section == "Data%20Storage]";
        } else if in_storage {
            if let Some((key, value)) = line.split_once('=') {
                settings.insert(key.trim().to_string(), value.trim().to_string());
            }
        }
    }
    // A switch as Qt reads it (`QVariant::toBool`): off when empty, `0` or `false` in any case,
    // on for everything else.
    let on = |raw: &str| -> Result<bool> {
        let value = ini_string(raw)
            .ok_or_else(|| refuse("a storage setting cannot be read"))?
            .to_lowercase();
        Ok(!matches!(value.as_str(), "" | "0" | "false"))
    };
    // Qt writes `<key>\default=true` beside a setting left at its default.
    let setting = |key: &str| -> Result<Option<&String>> {
        let is_default = match settings.get(&format!("{key}\\default")) {
            Some(raw) => on(raw)?,
            None => false,
        };
        Ok(settings.get(key).filter(|_| !is_default))
    };
    if let Some(raw) = setting("use_virtual_sd")? {
        if !on(raw)? {
            return Err(refuse(
                "the virtual SD card is off, so there is no save to sync",
            ));
        }
    }
    match setting("use_custom_storage")? {
        Some(raw) if on(raw)? => {}
        _ => return Ok(default),
    }
    let Some(raw) = setting("sdmc_directory")?.filter(|v| !v.is_empty()) else {
        return Ok(default);
    };
    let value =
        ini_string(raw).ok_or_else(|| refuse("the custom SD card folder cannot be read"))?;
    if value.is_empty() {
        return Ok(default);
    }
    let dir = PathBuf::from(&value);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(refuse(&format!(
            "the custom SD card folder {value:?} is not a folder here"
        )));
    }
    Ok(dir)
}

/// A string value of a `QSettings` INI file: quotes, backslash escapes, `\x` UTF-16 units and
/// the doubled leading `@`. `None` for an escape this does not know.
fn ini_string(raw: &str) -> Option<String> {
    let raw = raw
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(raw);
    let mut units: Vec<u16> = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            continue;
        }
        match chars.next()? {
            c @ ('\\' | '"') => units.push(c as u16),
            'x' => {
                let mut value: u32 = 0;
                let mut digits = 0;
                while let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) {
                    value = value.checked_mul(16)?.checked_add(digit)?;
                    digits += 1;
                    chars.next();
                }
                if digits == 0 {
                    return None;
                }
                units.push(u16::try_from(value).ok()?);
            }
            _ => return None,
        }
    }
    let text = String::from_utf16(&units).ok()?;
    Some(match text.strip_prefix("@@") {
        Some(rest) => format!("@{rest}"),
        None => text,
    })
}

// ---- is Azahar running ----

/// Lists the program names (or paths) of the processes running now.
pub type Processes<'a> = dyn Fn() -> Result<Vec<String>> + 'a;

/// True for Azahar's own program: `azahar`, `azahar.exe`, an `azahar*.AppImage`. A Flatpak's and
/// RetroDECK's Azahar show as `azahar` too. `azahar-room` (a server, no saves) is not one.
pub fn is_azahar(program: &str) -> bool {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "azahar" | "azahar.exe" | "azahar-qt" | "azahar-qt.exe"
    ) || (name.starts_with("azahar") && name.ends_with(".appimage"))
}

/// `Error::Busy` while Azahar runs; a check that cannot run is an error too.
pub fn refuse_running(processes: &Processes) -> Result<()> {
    if processes()?.iter().any(|p| is_azahar(p)) {
        return Err(Error::Busy("Azahar is running; close it, then sync".into()));
    }
    Ok(())
}

/// The processes of this machine: `/proc` on Linux, `tasklist` on Windows, `ps` on macOS.
pub fn system_processes() -> Result<Vec<String>> {
    if cfg!(target_os = "windows") {
        let out = command_output("tasklist", &["/FO", "CSV", "/NH"])?;
        listed(tasklist_names(&out))
    } else if cfg!(target_os = "macos") {
        let out = command_output("ps", &["-axo", "comm="])?;
        listed(out.lines().map(|l| l.trim().to_string()).collect())
    } else {
        proc_names(Path::new("/proc"))
    }
}

fn cannot_check(why: impl std::fmt::Display) -> Error {
    Error::Io(format!("cannot check whether Azahar is running: {why}"))
}

fn command_output(program: &str, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| cannot_check(format!("{program}: {error}")))?;
    if !out.status.success() {
        return Err(cannot_check(format!("{program} failed")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A process list with nothing in it was not read: this process is always there.
fn listed(names: Vec<String>) -> Result<Vec<String>> {
    if names.iter().all(String::is_empty) {
        return Err(cannot_check("the process list is empty"));
    }
    Ok(names)
}

/// The image names of `tasklist /FO CSV /NH`: the first quoted field of each line.
pub fn tasklist_names(csv: &str) -> Vec<String> {
    csv.lines()
        .filter_map(|line| line.trim().strip_prefix('"')?.split('"').next())
        .map(str::to_string)
        .collect()
}

/// Each process of a Linux `/proc`: its `comm` (15 bytes at most) and its first argument. One
/// that ends while it is read is left out.
pub fn proc_names(proc_dir: &Path) -> Result<Vec<String>> {
    let entries = fs::read_dir(proc_dir).map_err(cannot_check)?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(cannot_check)?;
        let pid = entry.file_name();
        if !pid.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read(entry.path().join("comm")) {
            names.push(String::from_utf8_lossy(&comm).trim().to_string());
        }
        if let Ok(cmdline) = fs::read(entry.path().join("cmdline")) {
            if let Some(first) = cmdline.split(|b| *b == 0).next().filter(|a| !a.is_empty()) {
                names.push(String::from_utf8_lossy(first).into_owned());
            }
        }
    }
    listed(names)
}
