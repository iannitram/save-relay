//! Which OS this is, and the folders a manifest's saves template and this tool's own files
//! resolve against. Injected environments stay pure; this machine's folders also account for
//! Windows known-folder redirection.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A platform a manifest can name a saves folder for. 1.0 builds Linux and Windows
/// (macOS is built in CI too); Android and iOS bindings are a Should for 1.0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Windows,
    Mac,
    Android,
    Ios,
}

impl Platform {
    /// The platform this binary was built for.
    pub fn current() -> Platform {
        if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Mac
        } else if cfg!(target_os = "android") {
            Platform::Android
        } else if cfg!(target_os = "ios") {
            Platform::Ios
        } else {
            Platform::Linux
        }
    }

    /// The manifest key: "linux", "windows", "mac", "android", "ios".
    pub fn key(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::Windows => "windows",
            Platform::Mac => "mac",
            Platform::Android => "android",
            Platform::Ios => "ios",
        }
    }
}

/// The folders a saves template may name: `{home}`, `{data}`, `{config}`, `{documents}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathVars {
    pub home: PathBuf,
    pub data: PathBuf,
    pub config: PathBuf,
    pub documents: Option<PathBuf>,
}

impl PathVars {
    /// Resolve this machine's folders, including redirected Windows Documents.
    pub fn current() -> Result<PathVars> {
        Self::from_system_env(
            Platform::current(),
            &|name| std::env::var(name).ok(),
            &known_documents_folder,
        )
    }

    fn from_system_env(
        platform: Platform,
        var: &dyn Fn(&str) -> Option<String>,
        documents: &dyn Fn() -> Option<PathBuf>,
    ) -> Result<PathVars> {
        let mut vars = Self::from_env(platform, var)?;
        if platform == Platform::Windows {
            vars.documents = Some(windows_documents(&vars.home, documents()));
        }
        Ok(vars)
    }

    /// Resolve the folders for `platform` from environment variables read through `var`
    /// without reading machine state. An empty value counts as unset.
    ///
    /// - Linux: home `$HOME`; data `$XDG_DATA_HOME` else `<home>/.local/share`;
    ///   config `$XDG_CONFIG_HOME` else `<home>/.config`; documents `<home>/Documents`.
    /// - Mac: home `$HOME`; data and config `<home>/Library/Application Support`;
    ///   documents `<home>/Documents`.
    /// - Windows: home `%USERPROFILE%`; data `%LOCALAPPDATA%`; config `%APPDATA%`;
    ///   documents `<home>\Documents`. Use `current` for this machine's known folder.
    /// - Android, iOS: `Error::Usage` (the host app supplies its folders there).
    ///
    /// A required variable that is unset is `Error::Io("<NAME> is not set")`.
    pub fn from_env(platform: Platform, var: &dyn Fn(&str) -> Option<String>) -> Result<PathVars> {
        // An empty value counts as unset.
        let set = |name: &str| var(name).filter(|value| !value.is_empty());
        let required = |name: &str| {
            set(name)
                .map(PathBuf::from)
                .ok_or_else(|| Error::Io(format!("{name} is not set")))
        };
        match platform {
            Platform::Linux => {
                let home = required("HOME")?;
                let data = set("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".local/share"));
                let config = set("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".config"));
                Ok(PathVars {
                    documents: Some(home.join("Documents")),
                    home,
                    data,
                    config,
                })
            }
            Platform::Mac => {
                let home = required("HOME")?;
                let support = home.join("Library/Application Support");
                Ok(PathVars {
                    documents: Some(home.join("Documents")),
                    home,
                    data: support.clone(),
                    config: support,
                })
            }
            Platform::Windows => {
                let home = required("USERPROFILE")?;
                let data = required("LOCALAPPDATA")?;
                let config = required("APPDATA")?;
                Ok(PathVars {
                    documents: Some(home.join("Documents")),
                    home,
                    data,
                    config,
                })
            }
            Platform::Android | Platform::Ios => Err(Error::Usage(format!(
                "{} has no default folders: the host app supplies them",
                platform.key()
            ))),
        }
    }
}

fn windows_documents(home: &Path, known_folder: Option<PathBuf>) -> PathBuf {
    known_folder.unwrap_or_else(|| home.join("Documents"))
}

#[cfg(windows)]
fn known_documents_folder() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath};

    let mut path = std::ptr::null_mut();
    // SAFETY: SHGetKnownFolderPath writes a COM-allocated, NUL-terminated path on success.
    let result =
        unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, 0, std::ptr::null_mut(), &mut path) };
    if result < 0 || path.is_null() {
        return None;
    }
    // SAFETY: the API returned a valid NUL-terminated UTF-16 buffer.
    let length = unsafe {
        let mut length = 0;
        while *path.add(length) != 0 {
            length += 1;
        }
        length
    };
    // SAFETY: `path` points to `length` initialized UTF-16 code units.
    let documents = unsafe { OsString::from_wide(std::slice::from_raw_parts(path, length)) };
    // SAFETY: SHGetKnownFolderPath allocated `path` with the COM task allocator.
    unsafe { CoTaskMemFree(path.cast()) };
    Some(PathBuf::from(documents))
}

#[cfg(not(windows))]
fn known_documents_folder() -> Option<PathBuf> {
    None
}

/// Where this tool keeps its own files on this machine (docs/code-map.md, `local`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDirs {
    /// `<config>/save-relay`: `config.json`.
    pub config: PathBuf,
    /// `<data>/save-relay`: `last/<game>.json`, `games/<game>.json`.
    pub data: PathBuf,
}

impl AppDirs {
    /// `<vars.config>/save-relay` and `<vars.data>/save-relay`.
    pub fn from_vars(vars: &PathVars) -> AppDirs {
        AppDirs {
            config: vars.config.join("save-relay"),
            data: vars.data.join("save-relay"),
        }
    }
}

/// This machine's name, for `setup` when no `--device` is given: `HOSTNAME` or `COMPUTERNAME`,
/// then `/proc/sys/kernel/hostname` and `/etc/hostname` on Linux (minimal Linux images such as
/// SteamOS do not export `HOSTNAME` and omit `hostname(1)`), then the `hostname` command (macOS
/// and most Linux shells do not export `HOSTNAME`), with only the part before the first dot kept
/// (a Mac's host name is `Name.local`). When all are empty it is `device-` and six random hex
/// digits, so two such machines never share a name; `setup` stores the name, so the suffix stays
/// the same.
///
/// Ported from ACNH-Universal (MIT, same owner), `crates/core/src/machine.rs`:
/// https://github.com/iannitram/ACNH-Universal/commit/e76d19556eb4ba8cb2d80aad9a1b8827733a442a
/// and https://github.com/iannitram/ACNH-Universal/commit/f7990e3e50ac5a092692672445c889d162811f56
pub fn machine_name() -> String {
    machine_name_from(
        ["HOSTNAME", "COMPUTERNAME"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty())),
        || {
            if cfg!(target_os = "linux") {
                hostname_from_files(&[
                    Path::new("/proc/sys/kernel/hostname"),
                    Path::new("/etc/hostname"),
                ])
            } else {
                None
            }
        },
        hostname_from_command,
        random_suffix,
    )
}

fn hostname_from_files(paths: &[&Path]) -> Option<String> {
    paths.iter().find_map(|path| {
        let content = std::fs::read_to_string(path).ok()?;
        hostname_from_file_content(&content)
    })
}

fn hostname_from_file_content(content: &str) -> Option<String> {
    content.lines().find_map(|raw| {
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() || line.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }
        let name = short_host_name(line);
        if name.is_empty()
            || name.eq_ignore_ascii_case("(none)")
            || name.eq_ignore_ascii_case("localhost")
        {
            return None;
        }
        Some(name)
    })
}

fn hostname_from_command() -> Option<String> {
    std::process::Command::new("hostname")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
}

fn machine_name_from(
    env: Option<String>,
    file: impl FnOnce() -> Option<String>,
    command: impl FnOnce() -> Option<String>,
    suffix: impl FnOnce() -> String,
) -> String {
    let usable = |name: String| Some(short_host_name(&name)).filter(|name| !name.is_empty());
    env.and_then(usable)
        .or_else(|| file().and_then(usable))
        .or_else(|| command().and_then(usable))
        .unwrap_or_else(|| format!("device-{}", suffix()))
}

/// A host name without its domain: `Name.local` and `name.example.org` give `Name` and `name`.
fn short_host_name(name: &str) -> String {
    let name = name.trim();
    name.split('.').next().unwrap_or(name).trim().to_owned()
}

/// Six hex digits from the standard library's randomly keyed hasher.
fn random_suffix() -> String {
    use std::hash::{BuildHasher, Hasher};
    let value = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("{:06x}", value & 0xff_ffff)
}

#[cfg(test)]
mod tests {
    use super::{PathVars, Platform};
    use std::path::PathBuf;

    #[test]
    fn machine_name_takes_the_variable_without_running_the_command() {
        let name = super::machine_name_from(
            Some("handheld".into()),
            || panic!("file not needed"),
            || panic!("command not needed"),
            || panic!("no suffix"),
        );
        assert_eq!(name, "handheld");
    }

    #[test]
    fn machine_name_reads_hostname_files_without_running_the_command() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(std::env::temp_dir().join(format!(
            "save-relay-hostname-test-{}-{}",
            std::process::id(),
            super::random_suffix()
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        let missing = dir.0.join("missing");
        let sentinel = dir.0.join("proc_hostname");
        let etc_hostname = dir.0.join("etc_hostname");
        std::fs::write(&sentinel, "(none)\n").unwrap();
        std::fs::write(
            &etc_hostname,
            "# system hostname\n\nhandheld.local # primary unit\n",
        )
        .unwrap();

        let name = super::machine_name_from(
            None,
            || super::hostname_from_files(&[&missing, &sentinel, &etc_hostname]),
            || panic!("command not needed"),
            || panic!("no suffix"),
        );
        assert_eq!(name, "handheld");
    }

    #[test]
    fn hostname_file_parser_filters_sentinels_comments_whitespace_and_control_chars() {
        for rejected in [
            "",
            "   \n# comment only\n",
            ".local\n",
            "(none)\n",
            "(NONE)\n",
            "(None).local\n",
            "localhost\n",
            "LOCALHOST\n",
            "localhost.localdomain\n",
            "two words\n",
            "tab\tname\n",
            "bell\x07host\n",
            "nul\x00host\n",
            "esc\x1bhost\n",
        ] {
            assert_eq!(
                super::hostname_from_file_content(rejected),
                None,
                "expected rejection for {rejected:?}"
            );
        }
        assert_eq!(
            super::hostname_from_file_content("handheld.local # inline comment\n"),
            Some("handheld".into())
        );
        assert_eq!(
            super::hostname_from_file_content("(none)\nlocalhost\nbox-1.lan # note\n"),
            Some("box-1".into())
        );
        // When every hostname file is a sentinel, fall back to command / random suffix.
        let fallback = super::machine_name_from(
            None,
            || super::hostname_from_file_content("(none)\nlocalhost.localdomain\n"),
            || None,
            || "123456".into(),
        );
        assert_eq!(fallback, "device-123456");
    }

    #[test]
    fn machine_name_falls_back_to_the_host_name_command() {
        for env in [None, Some("  ".to_string())] {
            let name = super::machine_name_from(
                env,
                || None,
                || {
                    Some(
                        "macbook
"
                        .into(),
                    )
                },
                || panic!("no suffix"),
            );
            assert_eq!(name, "macbook");
        }
    }

    #[test]
    fn machine_name_drops_the_domain() {
        let name = super::machine_name_from(
            Some(
                "Studio-Mac.local
"
                .into(),
            ),
            || None,
            || None,
            || panic!("no suffix"),
        );
        assert_eq!(name, "Studio-Mac");
        let name = super::machine_name_from(
            None,
            || None,
            || Some("box.example.org".into()),
            || panic!("no suffix"),
        );
        assert_eq!(name, "box");
    }

    #[test]
    fn an_unresolvable_machine_name_gets_a_suffix_so_machines_differ() {
        let a = super::machine_name_from(None, || None, || None, || "aaaaaa".into());
        let b = super::machine_name_from(None, || None, || Some(String::new()), || "bbbbbb".into());
        let c =
            super::machine_name_from(Some(".local".into()), || None, || None, || "cccccc".into());
        assert_eq!(a, "device-aaaaaa");
        assert_eq!(c, "device-cccccc");
        assert_ne!(a, b);
    }

    #[test]
    fn random_suffixes_are_six_hex_digits_and_vary() {
        let all: std::collections::HashSet<String> =
            (0..16).map(|_| super::random_suffix()).collect();
        assert!(all.len() > 1);
        assert!(all
            .iter()
            .all(|s| s.len() == 6 && s.chars().all(|c| c.is_ascii_hexdigit())));
    }

    #[test]
    fn windows_documents_uses_known_folder_and_falls_back_to_user_profile() {
        let env = |name: &str| match name {
            "USERPROFILE" => Some(r"C:\Users\Player".to_string()),
            "LOCALAPPDATA" => Some(r"C:\Local".to_string()),
            "APPDATA" => Some(r"C:\Roaming".to_string()),
            _ => None,
        };
        let redirected = PathBuf::from(r"C:\Users\Player\OneDrive\Documents");
        assert_eq!(
            PathVars::from_system_env(Platform::Windows, &env, &|| Some(redirected.clone()))
                .unwrap()
                .documents,
            Some(redirected)
        );
        assert_eq!(
            PathVars::from_system_env(Platform::Windows, &env, &|| None)
                .unwrap()
                .documents,
            Some(PathBuf::from(r"C:\Users\Player").join("Documents"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn current_uses_the_windows_known_documents_folder() {
        let expected = super::known_documents_folder().expect("Windows Documents known folder");
        assert_eq!(PathVars::current().unwrap().documents, Some(expected));
    }
}
