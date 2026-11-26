//! Resumable per-game file downloads (docs/assets.md, #305, #309): a thin mobile app asks for
//! the rest of its game, and this module fetches it from the owner's own service folder in
//! bounded byte ranges, so a dead battery, a killed app or a dropped network costs at most one
//! chunk. Dropbox is the first `GameSource` (`dropbox::Dropbox`); the engine knows nothing
//! provider-specific.
//!
//! - `manifest`: the strict v1 manifest (relative path, size, SHA-256) and its path rules.
//! - `engine`: plan, run (checkpointed `.part` files, resume, verify, no-replace publish),
//!   cancel and cleanup.
//!
//! The layout on the service is `game-files/<app-id>/manifest.json` and the payload under
//! `game-files/<app-id>/files/`, apart from the save folders. `Layout` selects the two other
//! shapes: a host-trusted legacy mapping (ACNH) and the compatibility shape behind
//! `save_relay_download_game_files` (`game_files`).

pub mod engine;
pub mod manifest;

use crate::error::Result;
use serde::Serialize;

/// The state folder name the compatibility wrappers keep inside the game folder
/// (`Layout::Inline`). Manifest paths may not use it (`manifest` rejects `.save-relay*`).
pub const INLINE_STATE_DIR: &str = ".save-relay-game-files";

/// Where an app's manifest and payload live, and how the manifest is trusted. The layout is
/// chosen by the host's code, never by a remote manifest (docs/assets.md).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Layout {
    /// `game-files/<app-id>/manifest.json`, payload under `game-files/<app-id>/files/`.
    #[default]
    Standard,
    /// An explicitly configured legacy app (ACNH, `acnh-universal-game/android`): the manifest
    /// is `<root>/manifest.json`, may omit `app_id`, and the payload sits directly under
    /// `root`. The player's `user/`, `config.ini` and logs are refused as manifest paths.
    Legacy { root: String },
    /// Compatibility shape of the two functions released with #324: the caller supplies the
    /// manifest bytes (no remote manifest is read), the payload sits directly under `prefix`,
    /// and the state folder is `<dest>/.save-relay-game-files`.
    Inline { manifest: Vec<u8>, prefix: String },
}

/// The operating system a host runs on, as the allowlisted legacy layout names it. The value
/// comes from the host's own code (`HostOs::current`, or a token its code validated), never
/// from a remote manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Android,
    Ios,
    Linux,
    Macos,
    Windows,
}

impl HostOs {
    /// The OS this build runs on (Android is its own target, not Linux).
    pub fn current() -> Option<HostOs> {
        if cfg!(target_os = "android") {
            Some(HostOs::Android)
        } else if cfg!(target_os = "ios") {
            Some(HostOs::Ios)
        } else if cfg!(target_os = "linux") {
            Some(HostOs::Linux)
        } else if cfg!(target_os = "macos") {
            Some(HostOs::Macos)
        } else if cfg!(target_os = "windows") {
            Some(HostOs::Windows)
        } else {
            None
        }
    }

    /// The folder token: exactly `android`, `ios`, `linux`, `macos` or `windows`.
    pub fn token(self) -> &'static str {
        match self {
            HostOs::Android => "android",
            HostOs::Ios => "ios",
            HostOs::Linux => "linux",
            HostOs::Macos => "macos",
            HostOs::Windows => "windows",
        }
    }

    /// Validate a token (case-sensitive, exact) from a host's own configuration.
    pub fn from_token(token: &str) -> Option<HostOs> {
        [
            HostOs::Android,
            HostOs::Ios,
            HostOs::Linux,
            HostOs::Macos,
            HostOs::Windows,
        ]
        .into_iter()
        .find(|os| os.token() == token)
    }
}

impl Layout {
    /// The legacy layout of a "Universal" port, `<app>-universal-game/<os>` (ACNH:
    /// `acnh-universal-game/android`). `app` is the short port name (`acnh`: lowercase
    /// letters and digits joined by single hyphens) and `os` the host's, so a remote
    /// manifest can never pick either part.
    pub fn legacy_universal(app: &str, os: HostOs) -> Result<Layout> {
        let ok = !app.is_empty()
            && app.len() <= 64
            && app.split('-').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            });
        if !ok {
            return Err(crate::error::Error::Usage(
                "a legacy app name is lowercase letters and digits, joined by single hyphens"
                    .into(),
            ));
        }
        Ok(Layout::Legacy {
            root: format!("{app}-universal-game/{}", os.token()),
        })
    }

    /// The `Remote` path of the manifest, or `None` when the caller supplied it.
    pub fn manifest_path(&self, app_id: &str) -> Option<String> {
        match self {
            Layout::Standard => Some(remote_manifest_path(app_id)),
            Layout::Legacy { root } => Some(format!("{root}/manifest.json")),
            Layout::Inline { .. } => None,
        }
    }

    /// The `Remote` path of one payload file. `rel` must already be validated.
    pub fn file_path(&self, app_id: &str, rel: &str) -> String {
        match self {
            Layout::Standard => remote_file_path(app_id, rel),
            Layout::Legacy { root } => format!("{root}/{rel}"),
            Layout::Inline { prefix, .. } => format!("{prefix}/{rel}"),
        }
    }

    /// Parse the manifest bytes under this layout's trust rules.
    pub fn parse(&self, bytes: &[u8], app_id: &str) -> Result<manifest::Manifest> {
        match self {
            Layout::Standard | Layout::Inline { .. } => manifest::parse(bytes, app_id),
            Layout::Legacy { root } => {
                manifest::parse_with(bytes, app_id, manifest::Mode::Legacy { root })
            }
        }
    }

    /// Check the layout's own fields (the legacy root, the inline prefix).
    pub fn validate(&self) -> Result<()> {
        match self {
            Layout::Standard => Ok(()),
            Layout::Legacy { root } => manifest::check_remote_root(root),
            Layout::Inline { prefix, .. } => manifest::check_remote_root(prefix),
        }
    }

    /// A short key stored in the session, so staging made under one layout never resumes under
    /// another.
    pub(crate) fn key(&self) -> String {
        match self {
            Layout::Standard => "standard".into(),
            Layout::Legacy { root } => format!("legacy:{root}"),
            Layout::Inline { prefix, .. } => format!("inline:{prefix}"),
        }
    }

    /// Whether the state folder lives inside the game folder (see `INLINE_STATE_DIR`).
    pub(crate) fn nested_state(&self) -> bool {
        matches!(self, Layout::Inline { .. })
    }
}

/// Where an app's manifest lives, as a `Remote` path.
pub fn remote_manifest_path(app_id: &str) -> String {
    format!("game-files/{app_id}/manifest.json")
}

/// Where one payload file lives, as a `Remote` path. `rel` must already be validated.
pub fn remote_file_path(app_id: &str, rel: &str) -> String {
    format!("game-files/{app_id}/files/{rel}")
}

/// What a finished run did, beyond its final `Progress`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub progress: Progress,
    /// Files fetched and published by this run.
    pub downloaded_files: u64,
    /// Files already in the destination and verified.
    pub skipped_files: u64,
    /// Payload bytes received by this run (a resumed prefix is not counted).
    pub bytes_fetched: u64,
}

/// The longest manifest read (docs/assets.md: 4 MiB before parsing).
pub const MANIFEST_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The request size of a chunk unless the caller picks another.
pub const DEFAULT_CHUNK: u64 = 4 * 1024 * 1024;
/// The largest chunk a caller may ask for; it bounds the memory one request holds.
pub const MAX_CHUNK: u64 = 32 * 1024 * 1024;

/// What a service answered to one ranged read, unjudged: the engine checks every field
/// (`engine::validate`) so all services meet the same contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeAnswer {
    pub status: u16,
    pub content_range: Option<String>,
    pub content_encoding: Option<String>,
    pub content_type: Option<String>,
    /// The service's identity for this version of the file (Dropbox: the `rev`), when it
    /// gives one. A change between chunks stops the download.
    pub identity: Option<String>,
    pub body: Vec<u8>,
}

/// The seam between the engine and a service. Blocking, one request per call; the app's network
/// callback sits below it.
pub trait GameSource {
    /// A short stable key naming the service (`"dropbox"`); a saved session from another
    /// service never resumes.
    fn service(&self) -> &'static str;
    /// A whole small file (the manifest), failing if it is longer than `max` bytes.
    /// A missing file is `Error::NotFound`.
    fn read_bounded(&self, path: &str, max: usize) -> Result<Vec<u8>>;
    /// Bytes `start..start + len` of the file at `path` (`Range: bytes=start-end`), with
    /// reading bounded to `len` bytes even when the service ignores the range.
    /// A missing file is `Error::NotFound`.
    fn fetch(&self, path: &str, start: u64, len: u64) -> Result<RangeAnswer>;
}

/// Where a run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    Running,
    /// Stopped on request after a durable checkpoint; run again to continue.
    Cancelled,
    Complete,
    Error,
}

/// Progress of a run (`save_relay_game_files_progress`, and the observer's argument).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub app_id: String,
    pub state: State,
    pub files_done: u64,
    pub files_total: u64,
    /// Bytes of verified files plus the durable bytes of the file in flight.
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// The relative path in flight, or `null`.
    pub current: Option<String>,
}

impl Progress {
    pub fn new(app_id: &str) -> Progress {
        Progress {
            app_id: app_id.to_string(),
            state: State::Ready,
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            current: None,
        }
    }
}

/// What a run would do (`engine::plan`), from file sizes alone: nothing is hashed or written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub app_id: String,
    pub files_total: u64,
    pub bytes_total: u64,
    /// Present with the manifest's size; the run still rehashes each before trusting it.
    pub files_present: u64,
    pub bytes_present: u64,
    /// With a resumable partial copy.
    pub files_partial: u64,
    pub bytes_partial: u64,
    pub files_missing: u64,
    /// Bytes a run would still fetch.
    pub bytes_to_fetch: u64,
    /// Files in the way that a run would refuse to overwrite (at most 100 listed).
    pub conflicts: Vec<String>,
    pub conflict_count: u64,
}
