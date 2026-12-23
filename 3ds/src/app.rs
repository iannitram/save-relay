//! Host-testable state machine and pure screen renderer for the 3DS console app (#624, #731).
//!
//! Renders to the console's exact character grids — 50 columns x 30 lines on the 400x240 top
//! screen and 40 columns x 30 lines on the 320x240 bottom screen (8x8 console font) — with zero
//! `ctru` dependencies so every screen, title sync, game library install, two-cloud setting,
//! conflict notice, and cancel/resume path runs in host tests against fake backends.
//!
//! Security and data-safety invariants:
//! - Refresh tokens, access tokens, PKCE verifiers, device codes, the Nextcloud app password,
//!   typed authorization codes and passwords (masked with `*` on screen and wiped on submit or cancel), and raw save or game-file payload
//!   bytes never appear on screen, in logs, or in error messages.
//! - Cancelling a pull (`StepControl::Cancel` / `PadButton::B`) aborts during staging or before
//!   archive commit so `sync::pull_title` / `sync::pull_title_mirrored`'s all-or-nothing staged
//!   rollback never leaves a partial save or leftover staging folder.
//! - Cancelling a game install (`StepControl::Cancel` / `PadButton::B`) stops at a piece boundary
//!   with verified/downloaded pieces kept on the SD card so the next run shows `Resume` with the
//!   bytes already on the card.

use crate::drive_signin::{self, DriveSession, DRIVE_TOKEN_PATH};
use crate::install::{
    self, install_with_chunk, InstallError, InstallTarget, Phase, Plan, Progress, DEFAULT_CHUNK,
};
use crate::nextcloud_signin::{self, NextcloudAccount, NextcloudStore, NEXTCLOUD_TOKEN_PATH};
use crate::seen::SeenSaves;
use crate::signin::{self, SignInSession, TokenStore, DEFAULT_TOKEN_PATH};
use crate::skip;
use crate::sync::{
    self, collect_title_set, finish_interrupted_syncs, pull_title, pull_title_mirrored, push_title,
    push_title_mirrored, retry_title_pending, ArchiveKind, CloudsSettings, Console, ConsoleCloud,
    FileInfo, SaveArchive, TitleArchives, SDMC_CLOUDS_PATH,
};
use save_relay::api::{Action, SyncReport};
use save_relay::clients::{self, Client, GOOGLE_DEVICE};
use save_relay::creds::Secret;
use save_relay::dropbox::Dropbox;
use save_relay::error::Error;
use save_relay::gamefiles::mirror::MirrorSource;
use save_relay::gamefiles::GameSource;
use save_relay::gdrive::Drive;
use save_relay::http::Transport;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::plan::{self, Decision, Intent, ServerView};
use save_relay::platform::AppDirs;
use save_relay::remote::{Precondition, ReadSeek, Remote, RemoteEntry};
use save_relay::scan::{hash_bytes, FileEntry, SaveSet};
use save_relay::stamp::{self, Clock};
use save_relay::state::ServerState;
use save_relay::threeds::layout::{ExtdataId, TitleId};
use save_relay::transfer;
use save_relay::webdav::WebDav;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use zeroize::Zeroize;

/// Top screen width in characters (`400 / 8 = 50`).
pub const TOP_COLS: usize = 50;
/// Bottom screen width in characters (`320 / 8 = 40`).
pub const BOTTOM_COLS: usize = 40;
/// Screen height in lines on both screens (`240 / 8 = 30`).
pub const SCREEN_LINES: usize = 30;

/// The clouds as the Settings tab lists them, top to bottom.
const SETTINGS_ROWS: [ConsoleCloud; 3] = [
    ConsoleCloud::Dropbox,
    ConsoleCloud::GoogleDrive,
    ConsoleCloud::Nextcloud,
];

/// File under the store's data folder that names the services this console's last-synced records
/// came from ([`App::match_records_to_services`]).
const RECORDS_SERVICES_FILE: &str = "3ds-records-services.json";

const MIB: u64 = 1024 * 1024;
const KIB: u64 = 1024;

/// Sentinel I/O message raised internally when the person cancels a sync step before commit.
const CANCEL_SENTINEL: &str = "sr-3ds-sync-cancelled";

/// Rendered lines for one 3DS text console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenText {
    pub lines: Vec<String>,
}

impl ScreenText {
    /// Joins every line with `\n` for inspection.
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// One rendered frame across both 3DS LCD text consoles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screens {
    /// 50 columns x 30 lines maximum.
    pub top: ScreenText,
    /// 40 columns x 30 lines maximum.
    pub bottom: ScreenText,
}

/// Hardware-independent button input driving [`App`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadButton {
    Up,
    Down,
    Left,
    Right,
    A,
    B,
    X,
    Y,
    L,
    R,
    Select,
}

/// Returned by a progress frame observer to keep going or cancel at the next safe boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepControl {
    Continue,
    Cancel,
}

/// Top-level tab in the console app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Titles,
    Library,
    Settings,
}

impl Tab {
    /// Advance clockwise (`Titles -> Library -> Settings -> Titles`) on `R`.
    fn next(self) -> Self {
        match self {
            Tab::Titles => Tab::Library,
            Tab::Library => Tab::Settings,
            Tab::Settings => Tab::Titles,
        }
    }

    /// Step counter-clockwise (`Titles -> Settings -> Library -> Titles`) on `L`.
    fn prev(self) -> Self {
        match self {
            Tab::Titles => Tab::Settings,
            Tab::Library => Tab::Titles,
            Tab::Settings => Tab::Library,
        }
    }
}

/// One title discovered on the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleTitleEntry {
    pub title_id: u64,
    pub name: String,
    pub extdata_ids: Vec<u64>,
}

/// Comparison and availability state for one row in the title list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleStatus {
    /// Listed in [`crate::skip::SKIPPED`]: shown greyed/unavailable with its reason.
    Skipped { reason: &'static str },
    /// No cloud is signed in yet.
    SignedOut,
    /// Could not reach the cloud service(s).
    Offline,
    /// Local archive and cloud current revision match.
    InSync,
    /// Local archive has unsynced changes newer than last sync (or cloud has no revision yet).
    NewerOnConsole,
    /// Cloud has a newer revision than this console's last sync.
    NewerOnService,
    /// Both this console and the cloud changed since last sync.
    BothChanged,
}

impl TitleStatus {
    /// Short status label for the title list and detail panel.
    pub fn label(&self) -> &'static str {
        match self {
            TitleStatus::Skipped { .. } => "unavailable",
            TitleStatus::SignedOut => "not signed in",
            TitleStatus::Offline => "offline",
            TitleStatus::InSync => "in sync",
            TitleStatus::NewerOnConsole => "newer on this console",
            TitleStatus::NewerOnService => "newer on service",
            TitleStatus::BothChanged => "both changed",
        }
    }

    /// True when this title is on the 3DS hardware/anti-rollback skip list and cannot be synced.
    pub fn is_skipped(&self) -> bool {
        matches!(self, TitleStatus::Skipped { .. })
    }
}

/// One rendered title row and its sync metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleRow {
    pub title_id: u64,
    pub name: String,
    pub extdata_ids: Vec<u64>,
    pub status: TitleStatus,
    pub last_pushed: Option<String>,
    pub last_pulled: Option<String>,
    pub device: Option<String>,
}

/// Install status for one published game in the cloud library (#731, X23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryStatus {
    /// Installed version on the SD card is `>=` the published version.
    Installed { version: u16 },
    /// An older version is installed on the SD card and the update fits.
    UpdateAvailable { installed: u16, available: u16 },
    /// Not yet installed on the SD card and fits in free space.
    NotInstalled,
    /// `need_bytes > free_bytes`: shown greyed/disabled with `needs <n> MB free`.
    TooBig { need_mb: u64 },
}

impl LibraryStatus {
    /// Human-readable status badge shown beside a published game in the Library screen.
    pub fn label(&self) -> String {
        match self {
            LibraryStatus::Installed { .. } => "installed".into(),
            LibraryStatus::UpdateAvailable { .. } => "update available".into(),
            LibraryStatus::NotInstalled => "not installed".into(),
            LibraryStatus::TooBig { need_mb } => format!("needs {need_mb} MB free"),
        }
    }

    /// True when installing is disabled because the title is already up to date or exceeds free SD space.
    pub fn is_disabled(&self) -> bool {
        matches!(
            self,
            LibraryStatus::TooBig { .. } | LibraryStatus::Installed { .. }
        )
    }
}

/// One published 3DS game row in the Library screen (#731, X23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryRow {
    pub app_id: String,
    pub title_id: u64,
    pub version: u16,
    pub download_bytes: u64,
    pub install_bytes: u64,
    pub need_bytes: u64,
    pub pieces: usize,
    pub status: LibraryStatus,
    /// Bytes already present in this game's SD staging directory (`.part` + verified pieces).
    pub staged_bytes: u64,
}

impl LibraryRow {
    /// True when `.part` or verified pieces are already staged on the SD card for resuming.
    pub fn can_resume(&self) -> bool {
        self.staged_bytes > 0 && !matches!(self.status, LibraryStatus::Installed { .. })
    }
}

/// Which cloud source to download game pieces from (#731, X23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallSourceChoice {
    /// Primary falling back to secondary via [`MirrorSource`].
    Either,
    /// Dropbox only.
    Dropbox,
    /// Google Drive only.
    GoogleDrive,
}

impl InstallSourceChoice {
    /// Display text for the `Source:` line (`"either"`, `"Dropbox"`, or `"Google Drive"`).
    pub fn label(self) -> &'static str {
        match self {
            InstallSourceChoice::Either => "either",
            InstallSourceChoice::Dropbox => "Dropbox",
            InstallSourceChoice::GoogleDrive => "Google Drive",
        }
    }

    /// Cycle to the next download source choice (`Either -> Dropbox -> GoogleDrive -> Either`).
    pub fn next(self) -> Self {
        match self {
            InstallSourceChoice::Either => InstallSourceChoice::Dropbox,
            InstallSourceChoice::Dropbox => InstallSourceChoice::GoogleDrive,
            InstallSourceChoice::GoogleDrive => InstallSourceChoice::Either,
        }
    }
}

/// Rounds `need_bytes` up to whole MiB (`>= 1`) for `"needs <n> MB free"`.
pub fn need_mb(need_bytes: u64) -> u64 {
    need_bytes.div_ceil(MIB).max(1)
}

/// Human-readable byte count (`B`, `KB`, or `MB`).
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= MIB {
        let tenths = (bytes.saturating_mul(10) + MIB / 2) / MIB;
        format!("{}.{} MB", tenths / 10, tenths % 10)
    } else if bytes >= KIB {
        let tenths = (bytes.saturating_mul(10) + KIB / 2) / KIB;
        format!("{}.{} KB", tenths / 10, tenths % 10)
    } else {
        format!("{bytes} B")
    }
}

/// Clear human-readable message for every [`InstallError`] variant, never echoing raw payload or
/// HTTP error bodies (#731).
pub fn describe_install_error(err: &InstallError) -> String {
    match err {
        InstallError::NotPublished => "Game is not published for 3DS on the cloud.".into(),
        InstallError::NoSpace { need, have } => format!(
            "No room on SD card: needs {} MB free ({} available).",
            need_mb(*need),
            format_bytes(*have)
        ),
        InstallError::AlreadyInstalled { version } => {
            format!("Already installed (version {version} or newer).")
        }
        InstallError::Corrupt { piece } => {
            format!("Corrupt piece ({piece}): failed SHA-256 check.")
        }
        InstallError::Cancelled => "Install cancelled. Downloaded pieces kept on SD card.".into(),
        InstallError::Source(_) => {
            "Cloud offline or unreachable. Pieces kept on card to resume.".into()
        }
        InstallError::Target(_) => {
            "Install service failed on console. Verified pieces kept.".into()
        }
    }
}

/// File paths on the SD card (or inside a scratch directory in host tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub dropbox_token: PathBuf,
    pub drive_token: PathBuf,
    pub nextcloud_token: PathBuf,
    pub clouds_json: PathBuf,
    pub store_config: PathBuf,
    pub store_data: PathBuf,
    pub sync_staging: PathBuf,
    pub install_staging: PathBuf,
}

impl AppPaths {
    /// Default `sdmc:/3ds/save-relay/...` layout on the console's FAT32 SD card.
    pub fn sdmc() -> Self {
        Self {
            dropbox_token: PathBuf::from(DEFAULT_TOKEN_PATH),
            drive_token: PathBuf::from(DRIVE_TOKEN_PATH),
            nextcloud_token: PathBuf::from(NEXTCLOUD_TOKEN_PATH),
            clouds_json: PathBuf::from(SDMC_CLOUDS_PATH),
            store_config: PathBuf::from("sdmc:/3ds/save-relay/config"),
            store_data: PathBuf::from("sdmc:/3ds/save-relay/data"),
            sync_staging: PathBuf::from("sdmc:/3ds/save-relay/staging/saves"),
            install_staging: PathBuf::from("sdmc:/3ds/save-relay/staging/install"),
        }
    }

    /// All files rooted under `root` (for host integration tests).
    pub fn under(root: &Path) -> Self {
        Self {
            dropbox_token: root.join("dropbox.token"),
            drive_token: root.join("gdrive.token"),
            nextcloud_token: root.join("nextcloud.token"),
            clouds_json: root.join("clouds.json"),
            store_config: root.join("config"),
            store_data: root.join("data"),
            sync_staging: root.join("staging").join("saves"),
            install_staging: root.join("staging").join("install"),
        }
    }
}

/// Non-secret configuration for [`App`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    /// Device slug written in history entries and presence marks (e.g. `"new-3ds-xl"`).
    pub device: String,
    /// Remote folder root (`"save-relay"`).
    pub layout_root: String,
    /// Dropbox OAuth client registration (`clients::DROPBOX` in production).
    pub dropbox_client: Client,
    /// Range download chunk size for [`install_with_chunk`] (`DEFAULT_CHUNK` in production).
    pub install_chunk: u64,
}

impl Default for AppConfig {
    /// Production defaults (`new-3ds-xl`, root `"save-relay"`, production Dropbox client, `DEFAULT_CHUNK`).
    fn default() -> Self {
        Self {
            device: "new-3ds-xl".into(),
            layout_root: "save-relay".into(),
            dropbox_client: clients::DROPBOX,
            install_chunk: DEFAULT_CHUNK,
        }
    }
}

/// Seam between [`App`] and the console hardware (or fake host test harness).
pub trait ConsoleBackend {
    /// Clock function (`stamp::now` on console, deterministic clock in tests).
    fn clock(&self) -> Clock;
    /// Current Unix time in seconds.
    fn now(&self) -> u64 {
        (self.clock())()
    }
    /// Sleep `secs` seconds (used by device-code polling; no-op in host tests).
    fn sleep(&self, secs: u64);
    /// HTTP transport for `cloud` (`CurlTransport` on console, fake service in tests).
    fn transport_for(&self, cloud: ConsoleCloud) -> save_relay::Result<Arc<dyn Transport>>;
    /// Titles present on this console.
    fn list_titles(&self) -> Vec<ConsoleTitleEntry>;
    /// Save/extdata archive opener (`CtrConsole` on console, in-memory archives in tests).
    fn console(&self) -> &dyn Console;
    /// Console title install target (`CtrTarget` on console, in-memory target in tests).
    fn install_target(&mut self) -> save_relay::Result<&mut dyn InstallTarget>;
}

/// Direction of an interactive 3DS title save sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncKind {
    Push,
    Pull,
}

impl SyncKind {
    /// Present-participle heading prefix (`"Pushing"` or `"Pulling"`) for the sync progress screen.
    fn verb(self) -> &'static str {
        match self {
            SyncKind::Push => "Pushing",
            SyncKind::Pull => "Pulling",
        }
    }
}

/// Wipes a typed authorization code whenever dropped or cleared.
#[derive(Default)]
struct ZeroizingCode(String);

impl ZeroizingCode {
    /// Zeroize any previous authorization code bytes and store `text`.
    fn set(&mut self, text: &str) {
        self.0.zeroize();
        self.0.push_str(text);
    }

    /// Zeroize and empty the in-memory authorization code buffer.
    fn clear(&mut self) {
        self.0.zeroize();
    }

    /// Borrow the current authorization code slice for the token exchange.
    fn as_str(&self) -> &str {
        &self.0
    }

    /// Count Unicode scalar values so the UI can render a matching `*` mask without exposing characters.
    fn char_len(&self) -> usize {
        self.0.chars().count()
    }
}

impl Drop for ZeroizingCode {
    /// Wipe the authorization code buffer when the sign-in modal closes or drops.
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// One field of the Nextcloud sign-in screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextcloudField {
    Server,
    User,
    Password,
}

impl NextcloudField {
    /// The field above this one, or itself at the top.
    fn up(self) -> Self {
        match self {
            NextcloudField::Server | NextcloudField::User => NextcloudField::Server,
            NextcloudField::Password => NextcloudField::User,
        }
    }

    /// The field below this one, or itself at the bottom.
    fn down(self) -> Self {
        match self {
            NextcloudField::Server => NextcloudField::User,
            NextcloudField::User | NextcloudField::Password => NextcloudField::Password,
        }
    }
}

/// Active modal/overlay view when a sign-in or sync/install progress screen is open.
enum Modal {
    None,
    DropboxSignIn {
        session: SignInSession,
        typed_code: ZeroizingCode,
    },
    DriveSignIn {
        session: DriveSession,
    },
    NextcloudSignIn {
        server: String,
        user: String,
        password: ZeroizingCode,
        field: NextcloudField,
    },
    SyncProgress {
        title_name: String,
        kind: SyncKind,
        step: String,
    },
    InstallProgress {
        app_id: String,
        source_label: &'static str,
        progress: Progress,
    },
}

/// Non-secret per-title timestamps persisted under `<store_data>/3ds-title-times.json`.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct TitleTimes {
    #[serde(default)]
    last_pushed: Option<String>,
    #[serde(default)]
    last_pulled: Option<String>,
    #[serde(default)]
    device: Option<String>,
}

/// `CredentialStore` adapter routing `"dropbox"` and `"gdrive"` token rotations to their SD token files.
struct TokenStoreCreds {
    dropbox: TokenStore,
    drive: TokenStore,
}

impl save_relay::creds::CredentialStore for TokenStoreCreds {
    /// Identifier for the 3DS SD-card token-file store.
    fn kind(&self) -> &'static str {
        "3ds-sdmc"
    }

    /// Load the refresh token for `"dropbox"` or `"gdrive"` from its dedicated SD token file.
    fn get(&self, account: &str) -> save_relay::Result<Option<save_relay::creds::Secret>> {
        match account {
            "dropbox" => self.dropbox.load(),
            "gdrive" => self.drive.load(),
            _ => Ok(None),
        }
    }

    /// Atomically persist a new or rotated refresh token for `"dropbox"` or `"gdrive"`.
    fn set(&self, account: &str, secret: &save_relay::creds::Secret) -> save_relay::Result<()> {
        match account {
            "dropbox" => self.dropbox.save(secret),
            "gdrive" => self.drive.save(secret),
            _ => Err(Error::Credentials("unknown 3DS token account".into())),
        }
    }

    /// Delete the SD token file for `"dropbox"` or `"gdrive"`.
    fn delete(&self, account: &str) -> save_relay::Result<()> {
        match account {
            "dropbox" => self.dropbox.remove(),
            "gdrive" => self.drive.remove(),
            _ => Ok(()),
        }
    }
}

/// Connected clients: Dropbox and/or Google Drive with their `TokenSource` rotation guards, or
/// Nextcloud alone.
struct OpenClouds {
    dropbox: Option<Dropbox>,
    dropbox_tokens: Option<TokenSource>,
    drive: Option<Drive>,
    drive_tokens: Option<TokenSource>,
    nextcloud: Option<WebDav>,
    creds: TokenStoreCreds,
}

impl OpenClouds {
    /// Construct an `OpenClouds` with no active cloud clients.
    fn empty(dropbox_store: TokenStore, drive_store: TokenStore) -> Self {
        Self {
            dropbox: None,
            dropbox_tokens: None,
            drive: None,
            drive_tokens: None,
            nextcloud: None,
            creds: TokenStoreCreds {
                dropbox: dropbox_store,
                drive: drive_store,
            },
        }
    }

    /// True when at least one cloud client is open.
    fn any(&self) -> bool {
        self.dropbox.is_some() || self.drive.is_some() || self.nextcloud.is_some()
    }

    /// The one open cloud, when Dropbox and Google Drive are not both open.
    fn single(&self) -> Option<&dyn Remote> {
        match (&self.dropbox, &self.drive, &self.nextcloud) {
            (Some(dbx), None, _) => Some(dbx),
            (None, Some(drv), _) => Some(drv),
            (None, None, Some(dav)) => Some(dav),
            _ => None,
        }
    }

    /// Return both cloud clients when Dropbox and Google Drive are simultaneously signed in.
    fn both(&self) -> Option<(&Dropbox, &Drive)> {
        self.dropbox.as_ref().zip(self.drive.as_ref())
    }

    /// Run `work` with `TokenSource::storing_rotation_in` active on every open cloud so rotated
    /// refresh tokens are persisted atomically to `dropbox.token` / `gdrive.token` the moment they
    /// are issued (K8).
    fn with_rotation<R>(&self, work: impl FnOnce() -> R) -> R {
        match (&self.dropbox_tokens, &self.drive_tokens) {
            (Some(dbx), Some(drv)) => dbx.storing_rotation_in(&self.creds, "dropbox", || {
                drv.storing_rotation_in(&self.creds, "gdrive", work)
            }),
            (Some(dbx), None) => dbx.storing_rotation_in(&self.creds, "dropbox", work),
            (None, Some(drv)) => drv.storing_rotation_in(&self.creds, "gdrive", work),
            (None, None) => work(),
        }
    }

    /// Persist any rotated refresh tokens buffered on `dropbox_tokens` or `drive_tokens` to the SD card.
    fn flush_rotated(&self) -> save_relay::Result<()> {
        if let Some(tokens) = &self.dropbox_tokens {
            if let Some(next) = tokens.rotated() {
                self.creds.dropbox.save(&next)?;
            }
        }
        if let Some(tokens) = &self.drive_tokens {
            if let Some(next) = tokens.rotated() {
                self.creds.drive.save(&next)?;
            }
        }
        Ok(())
    }
}

impl Drop for OpenClouds {
    /// Best-effort flush of any rotated refresh tokens before dropping the cloud clients.
    fn drop(&mut self) {
        let _ = self.flush_rotated();
    }
}

/// Probe `InstallTarget` reporting unbounded space and no installed version so `install::plan`
/// parses and validates `manifest.json` + `install.json` even when the real SD card is full or
/// already has the game installed.
struct ProbeTarget;

impl InstallTarget for ProbeTarget {
    /// Report unbounded space (`u64::MAX`) so library discovery never fails `install::plan`'s space check.
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(u64::MAX)
    }

    /// Report `None` so library discovery plans every published title even if already installed.
    fn installed_version(&self, _title_id: u64) -> io::Result<Option<u16>> {
        Ok(None)
    }

    /// No-op CIA stream start (never called during `install::plan`).
    fn begin(&mut self, _title_id: u64) -> io::Result<()> {
        Ok(())
    }

    /// No-op CIA stream write (never called during `install::plan`).
    fn write(&mut self, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// No-op CIA stream commit (never called during `install::plan`).
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// No-op CIA stream abort (never called during `install::plan`).
    fn cancel(&mut self) {}
}

/// What [`App::match_records_to_services`] does with the last-synced records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordsChoice {
    /// They belong to the signed-in services, or nothing is signed in.
    Keep,
    /// They belong to one of the signed-in services: keep them and note the services now.
    KeepAndNote,
    /// They belong to another service or account: drop them.
    StartFresh,
    /// [`RECORDS_SERVICES_FILE`] is there and the card would not read it, so nobody knows whose
    /// they are: drop nothing, and sync nothing until it can be read.
    Unknown,
}

impl RecordsChoice {
    /// Why nothing may sync while this choice is not settled.
    fn refusal(self) -> Option<Error> {
        match self {
            Self::Keep | Self::KeepAndNote => None,
            Self::StartFresh => Some(Error::Io(
                "the sync records of the service used before could not be cleared".into(),
            )),
            Self::Unknown => Some(Error::Usage(format!(
                "Cannot read data/{RECORDS_SERVICES_FILE} on the SD card. Nothing was synced."
            ))),
        }
    }
}

/// The console app's state machine.
pub struct App {
    paths: AppPaths,
    config: AppConfig,
    store: LocalStore,
    tab: Tab,
    titles: Vec<TitleRow>,
    selected_title: usize,
    library: Vec<LibraryRow>,
    selected_game: usize,
    sd_free_bytes: u64,
    install_source: InstallSourceChoice,
    settings_row: usize,
    dropbox_signed_in: bool,
    drive_signed_in: bool,
    nextcloud_signed_in: bool,
    /// The Nextcloud file is on the card and cannot be read: X on its row deletes it.
    nextcloud_file_unreadable: bool,
    /// `nextcloud:` and a hash of the signed-in server address and user name.
    nextcloud_service: Option<String>,
    /// Whose the last-synced records are. While they are another service's and not dropped yet,
    /// or it is not known, nothing syncs ([`RecordsChoice::refusal`]).
    records: RecordsChoice,
    clouds: CloudsSettings,
    notice: Option<String>,
    modal: Modal,
}

impl App {
    /// Construct the app state and load current tokens, `clouds.json`, and title list.
    pub fn new(paths: AppPaths, config: AppConfig, backend: &mut dyn ConsoleBackend) -> Self {
        let store = LocalStore::new(AppDirs {
            config: paths.store_config.clone(),
            data: paths.store_data.clone(),
        });
        let mut app = Self {
            paths,
            config,
            store,
            tab: Tab::Titles,
            titles: Vec::new(),
            selected_title: 0,
            library: Vec::new(),
            selected_game: 0,
            sd_free_bytes: 0,
            install_source: InstallSourceChoice::Either,
            settings_row: 0,
            dropbox_signed_in: false,
            drive_signed_in: false,
            nextcloud_signed_in: false,
            nextcloud_file_unreadable: false,
            nextcloud_service: None,
            records: RecordsChoice::Keep,
            clouds: CloudsSettings::default(),
            notice: None,
            modal: Modal::None,
        };
        app.reload_auth_status();
        app.refresh_titles(backend);
        app
    }

    /// Currently active top-level tab (`Titles`, `Library`, or `Settings`).
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// Switch to `tab` when no modal is open and refresh that tab's data from `backend`.
    pub fn select_tab(&mut self, tab: Tab, backend: &mut dyn ConsoleBackend) {
        if !matches!(self.modal, Modal::None) {
            return;
        }
        self.tab = tab;
        match tab {
            Tab::Titles => self.refresh_titles(backend),
            Tab::Library => self.refresh_library(backend),
            Tab::Settings => self.reload_auth_status(),
        }
    }

    /// Current list of console titles and their cloud sync comparison states.
    pub fn titles(&self) -> &[TitleRow] {
        &self.titles
    }

    /// Zero-based cursor index in `titles()`.
    pub fn selected_title_index(&self) -> usize {
        self.selected_title
    }

    /// Currently highlighted row in the Titles tab, or `None` when the title list is empty.
    pub fn selected_title(&self) -> Option<&TitleRow> {
        self.titles.get(self.selected_title)
    }

    /// Current list of published 3DS games discovered across connected clouds.
    pub fn library(&self) -> &[LibraryRow] {
        &self.library
    }

    /// Zero-based cursor index in `library()`.
    pub fn selected_game_index(&self) -> usize {
        self.selected_game
    }

    /// Currently highlighted published game in the Library tab, or `None` when empty.
    pub fn selected_game(&self) -> Option<&LibraryRow> {
        self.library.get(self.selected_game)
    }

    /// Free space on the console's SD card in bytes as of the last Library refresh.
    pub fn sd_free_bytes(&self) -> u64 {
        self.sd_free_bytes
    }

    /// Selected cloud download source (`Either`, `Dropbox`, or `GoogleDrive`) for Library installs.
    pub fn install_source(&self) -> InstallSourceChoice {
        self.install_source
    }

    /// Explicitly set the cloud download source for Library installs.
    pub fn set_install_source(&mut self, choice: InstallSourceChoice) {
        self.install_source = choice;
    }

    /// Advance `install_source` to the next `InstallSourceChoice` option.
    pub fn cycle_install_source(&mut self) {
        self.install_source = self.install_source.next();
    }

    /// True when a readable Dropbox refresh token is present on the SD card.
    pub fn is_dropbox_signed_in(&self) -> bool {
        self.dropbox_signed_in
    }

    /// True when a readable Google Drive refresh token is present on the SD card.
    pub fn is_drive_signed_in(&self) -> bool {
        self.drive_signed_in
    }

    /// True when a readable Nextcloud account file is present on the SD card.
    pub fn is_nextcloud_signed_in(&self) -> bool {
        self.nextcloud_signed_in
    }

    /// True while the Nextcloud sign-in screen is open.
    pub fn is_nextcloud_signin_open(&self) -> bool {
        matches!(self.modal, Modal::NextcloudSignIn { .. })
    }

    /// The field the Nextcloud sign-in screen is on, or `None` when that screen is closed.
    pub fn nextcloud_field(&self) -> Option<NextcloudField> {
        match &self.modal {
            Modal::NextcloudSignIn { field, .. } => Some(*field),
            _ => None,
        }
    }

    /// Current non-secret `clouds.json` settings (primary cloud and enabled cloud flags).
    pub fn clouds_settings(&self) -> &CloudsSettings {
        &self.clouds
    }

    /// True while the Dropbox PKCE QR/code-entry sign-in modal is active.
    pub fn is_dropbox_signin_open(&self) -> bool {
        matches!(self.modal, Modal::DropboxSignIn { .. })
    }

    /// True while the Google Drive device-code sign-in modal is active.
    pub fn is_drive_signin_open(&self) -> bool {
        matches!(self.modal, Modal::DriveSignIn { .. })
    }

    /// Exact QR payload bytes when a Dropbox or Google Drive sign-in screen is open.
    pub fn active_qr_payload(&self) -> Option<&[u8]> {
        match &self.modal {
            Modal::DropboxSignIn { session, .. } => Some(session.qr_payload()),
            Modal::DriveSignIn { session } => Some(session.qr_payload()),
            _ => None,
        }
    }

    /// Latest notice or error message shown on screen (always sanitized; never holds secrets).
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// One-line mirror status shown in Settings when both clouds are signed in (`#731`):
    /// `"Dropbox + Google Drive: in sync"`, `"Google Drive behind (<n>)"`, or
    /// `"Dropbox behind (<n>)"`.
    pub fn mirror_status_line(&self) -> Option<String> {
        if !(self.dropbox_signed_in && self.drive_signed_in) {
            return None;
        }
        let pending_count = self.store.mirror_pending().map(|v| v.len()).unwrap_or(0);
        if pending_count == 0 {
            Some("Dropbox + Google Drive: in sync".into())
        } else {
            Some(format!("{} behind ({pending_count})", self.behind_label()))
        }
    }

    /// Build a `TokenStore` pointing at `paths.dropbox_token`.
    fn dropbox_store(&self) -> TokenStore {
        TokenStore::new(&self.paths.dropbox_token)
    }

    /// Build a `TokenStore` pointing at `paths.drive_token`.
    fn drive_store(&self) -> TokenStore {
        TokenStore::new(&self.paths.drive_token)
    }

    /// The name of the cloud a mirror leaves behind: the secondary one.
    fn behind_label(&self) -> &'static str {
        self.clouds
            .secondary()
            .or_else(|| self.clouds.primary.other())
            .unwrap_or(ConsoleCloud::GoogleDrive)
            .label()
    }

    /// Build a `NextcloudStore` pointing at `paths.nextcloud_token`.
    fn nextcloud_store(&self) -> NextcloudStore {
        NextcloudStore::new(&self.paths.nextcloud_token)
    }

    /// Nextcloud and another cloud are both signed in (files copied onto the card): nothing
    /// syncs until one is signed out.
    fn mixed_clouds(&self) -> bool {
        self.nextcloud_signed_in && (self.dropbox_signed_in || self.drive_signed_in)
    }

    /// Re-check `dropbox.token` and `gdrive.token`, reconcile `clouds.json` flags, and keep `install_source` valid.
    fn reload_auth_status(&mut self) {
        self.dropbox_signed_in = match self.dropbox_store().load() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => {
                self.notice = Some(unreadable_token_notice("Dropbox"));
                false
            }
        };
        self.drive_signed_in = match self.drive_store().load() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => {
                self.notice = Some(unreadable_token_notice("Google Drive"));
                false
            }
        };

        let was_unreadable = self.nextcloud_file_unreadable;
        let account = self.nextcloud_store().load();
        self.nextcloud_file_unreadable = account.is_err();
        // Said once, when it is found: a later sync keeps its own result on screen.
        if self.nextcloud_file_unreadable && !was_unreadable {
            self.notice = Some(
                "Nextcloud file on SD card is unreadable. Press X on Nextcloud in Settings to \
                 delete it."
                    .into(),
            );
        }
        self.nextcloud_service = account.ok().flatten().map(|account| {
            let text = format!("{}\n{}", account.server(), account.user());
            format!("nextcloud:{}", hash_bytes(text.as_bytes()))
        });
        self.nextcloud_signed_in = self.nextcloud_service.is_some();
        self.records = self.records_choice();

        let loaded = CloudsSettings::load(&self.paths.clouds_json).unwrap_or_default();
        self.clouds = reconcile_clouds_with_tokens(
            loaded.primary,
            self.dropbox_signed_in,
            self.drive_signed_in,
            self.nextcloud_signed_in,
        );

        // Keep default source choice sensible when clouds change.
        if self.dropbox_signed_in && self.drive_signed_in {
            // Preserve user's explicit choice (`Either`, `Dropbox`, or `GoogleDrive`).
        } else if self.dropbox_signed_in && self.install_source == InstallSourceChoice::GoogleDrive
        {
            self.install_source = InstallSourceChoice::Dropbox;
        } else if self.drive_signed_in && self.install_source == InstallSourceChoice::Dropbox {
            self.install_source = InstallSourceChoice::GoogleDrive;
        }
    }

    /// Path to `<store_data>/3ds-records-services.json`.
    fn records_services_path(&self) -> PathBuf {
        self.paths.store_data.join(RECORDS_SERVICES_FILE)
    }

    /// The signed-in services, as [`RECORDS_SERVICES_FILE`] names them: `dropbox`, `gdrive`, or
    /// `nextcloud:` and a hash of the server address and user name. Dropbox and Google Drive
    /// carry no account: the console holds only their refresh tokens.
    fn signed_in_services(&self) -> BTreeSet<String> {
        let mut services = BTreeSet::new();
        if self.dropbox_signed_in {
            services.insert(ConsoleCloud::Dropbox.key().to_string());
        }
        if self.drive_signed_in {
            services.insert(ConsoleCloud::GoogleDrive.key().to_string());
        }
        services.extend(self.nextcloud_service.clone());
        services
    }

    /// Whether the last-synced records belong to the services signed in now. Reads one small
    /// file and changes nothing.
    fn records_choice(&self) -> RecordsChoice {
        let now = self.signed_in_services();
        if now.is_empty() || self.mixed_clouds() {
            return RecordsChoice::Keep;
        }
        let known: Option<BTreeSet<String>> = match fs::read(self.records_services_path()) {
            // A damaged file names no service, and would stay damaged: starting fresh writes a
            // new one, and costs no save (a different one goes to the service's history).
            Ok(bytes) => Some(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            // A read the card refused may work the next time.
            Err(_) => return RecordsChoice::Unknown,
        };
        match known {
            Some(known) if known == now => RecordsChoice::Keep,
            Some(known) if known.is_disjoint(&now) => RecordsChoice::StartFresh,
            Some(_) => RecordsChoice::KeepAndNote,
            // Records from before this file was kept can only be from Dropbox or Google Drive.
            None if self.nextcloud_signed_in => RecordsChoice::StartFresh,
            None => RecordsChoice::KeepAndNote,
        }
    }

    /// Switching services starts fresh: when none of the signed-in services is one the
    /// last-synced records came from, drop the records (and what else was kept about the old
    /// service's entries), so the first sync of each title compares the console's save with the
    /// new service as a console that never synced it. Equal saves are adopted; different ones
    /// are a conflict, settled as on any first sync: the service's copy is taken, and the
    /// console's save goes to the service's history and is named on screen. With the records
    /// left in place, an older save on the new service with a higher revision number would be
    /// taken for a newer one and pulled over the console's save without a word or a copy there.
    ///
    /// A second cloud signed in beside the first, or one of two signed out, keeps the records:
    /// the mirror holds the same entries on both. Call it only after
    /// [`finish_interrupted_syncs`], which may put records back.
    fn match_records_to_services(&mut self) {
        let choice = self.records_choice();
        self.records = choice;
        if matches!(choice, RecordsChoice::Keep | RecordsChoice::Unknown) {
            return;
        }
        let res = if choice == RecordsChoice::StartFresh {
            self.drop_sync_records()
        } else {
            Ok(())
        }
        .and_then(|()| {
            let json = serde_json::to_vec(&self.signed_in_services())
                .map_err(|e| Error::Io(e.to_string()))?;
            // The file goes last: a power loss before it leaves the old one, or none, and the
            // records are dropped again at the next start. Not a plain rename: the console's
            // card may refuse one over the old file.
            crate::sync::replace_flushed(&self.records_services_path(), &json)?;
            Ok(())
        });
        match res {
            Ok(()) => {
                self.records = RecordsChoice::Keep;
                if choice == RecordsChoice::StartFresh {
                    log::info!("3ds sync records dropped: the service changed");
                }
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Remove what this console recorded about the old service's entries, for every title.
    fn drop_sync_records(&self) -> save_relay::Result<()> {
        self.store.clear_all_last()?;
        self.store.clear_all_sessions()?;
        self.store.clear_all_push_waiting()?;
        self.store.clear_all_mark_waiting()?;
        self.store.clear_all_pending()?;
        for game_id in self.store.mirror_pending()? {
            self.store.clear_mirror_pending(&game_id)?;
        }
        Ok(())
    }

    /// Reconcile `clouds` with current sign-in flags and write `clouds.json` (surfacing any I/O error as a safe notice).
    fn persist_clouds_settings(&mut self) {
        self.clouds = reconcile_clouds_with_tokens(
            self.clouds.primary,
            self.dropbox_signed_in,
            self.drive_signed_in,
            self.nextcloud_signed_in,
        );
        if let Err(err) = self.clouds.save(&self.paths.clouds_json) {
            self.notice = Some(safe_error_message(&err));
        }
    }

    /// Open a client for every currently signed-in cloud.
    fn open_clouds(&self, backend: &dyn ConsoleBackend) -> save_relay::Result<OpenClouds> {
        if self.mixed_clouds() {
            return Err(Error::Usage(
                "Nextcloud syncs alone: sign out of it or of the other clouds.".into(),
            ));
        }
        if let Some(refusal) = self.records.refusal() {
            return Err(refusal);
        }
        let nextcloud = if self.nextcloud_signed_in {
            match self.nextcloud_store().load()? {
                Some(account) => {
                    Some(account.open(backend.transport_for(ConsoleCloud::Nextcloud)?)?)
                }
                None => None,
            }
        } else {
            None
        };
        let dropbox_store = self.dropbox_store();
        let drive_store = self.drive_store();

        let (dropbox, dropbox_tokens) = if self.dropbox_signed_in {
            if let Some(refresh) = dropbox_store.load()? {
                let transport = backend.transport_for(ConsoleCloud::Dropbox)?;
                let tokens = TokenSource::new(
                    &DROPBOX,
                    self.config.dropbox_client,
                    refresh,
                    transport.clone(),
                    backend.clock(),
                );
                let client = Dropbox::with_sleep(tokens.clone(), transport, |_| {});
                (Some(client), Some(tokens))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let (drive, drive_tokens) = if self.drive_signed_in {
            if let Some(refresh) = drive_store.load()? {
                let transport = backend.transport_for(ConsoleCloud::GoogleDrive)?;
                let tokens = TokenSource::new(
                    &GOOGLE,
                    GOOGLE_DEVICE,
                    refresh,
                    transport.clone(),
                    backend.clock(),
                );
                let client = Drive::new(tokens.clone(), transport, backend.clock())
                    .with_wait(Arc::new(|_| {}));
                (Some(client), Some(tokens))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        Ok(OpenClouds {
            dropbox,
            dropbox_tokens,
            drive,
            drive_tokens,
            nextcloud,
            creds: TokenStoreCreds {
                dropbox: dropbox_store,
                drive: drive_store,
            },
        })
    }

    /// True when any cloud is signed in.
    fn any_signed_in(&self) -> bool {
        self.dropbox_signed_in || self.drive_signed_in || self.nextcloud_signed_in
    }

    /// Re-scan titles from `backend` and update their sync comparison against the connected
    /// cloud(s).
    pub fn refresh_titles(&mut self, backend: &mut dyn ConsoleBackend) {
        self.reload_auth_status();
        let ledger = self.load_title_ledger();
        let entries = backend.list_titles();
        let any_signed_in = self.any_signed_in();

        // A sync cut short by a power loss may have left records of a save the console never
        // got: settle each against what the console holds now, before any title is compared.
        let console_save = |game_id: &str| {
            let title_id = TitleId::from_game_id(game_id).ok()?.value();
            let entry = entries.iter().find(|entry| entry.title_id == title_id)?;
            local_save_set(backend.console(), title_id, &entry.extdata_ids).ok()
        };
        match finish_interrupted_syncs(&self.store, &console_save) {
            // Only then, so that no record of the service used before is put back afterwards.
            Ok(_) => self.match_records_to_services(),
            Err(err) => self.notice = Some(safe_error_message(&err)),
        }

        let open = if any_signed_in {
            match self.open_clouds(backend) {
                Ok(c) => c,
                Err(err) => {
                    self.notice = Some(safe_error_message(&err));
                    OpenClouds::empty(self.dropbox_store(), self.drive_store())
                }
            }
        } else {
            OpenClouds::empty(self.dropbox_store(), self.drive_store())
        };
        let layout = Layout::new(&self.config.layout_root)
            .unwrap_or_else(|_| Layout::new("save-relay").expect("valid default layout"));

        let seen_path = self.seen_saves_path();
        let mut seen = SeenSaves::load(&seen_path);
        let now = backend.now();

        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(sk) = skip::skipped(entry.title_id) {
                rows.push(TitleRow {
                    title_id: entry.title_id,
                    name: entry.name,
                    extdata_ids: entry.extdata_ids,
                    status: TitleStatus::Skipped { reason: sk.reason },
                    last_pushed: None,
                    last_pulled: None,
                    device: None,
                });
                continue;
            }

            let Ok(tid) = TitleId::new(entry.title_id) else {
                continue;
            };
            let game_id = tid.game_id();
            let times = ledger.get(&game_id).cloned().unwrap_or_default();

            if !any_signed_in {
                rows.push(TitleRow {
                    title_id: entry.title_id,
                    name: entry.name,
                    extdata_ids: entry.extdata_ids,
                    status: TitleStatus::SignedOut,
                    last_pushed: times.last_pushed,
                    last_pulled: times.last_pulled,
                    device: times.device,
                });
                continue;
            }

            let local_set =
                match local_save_set(backend.console(), entry.title_id, &entry.extdata_ids) {
                    Ok(set) => set,
                    Err(_) => {
                        rows.push(TitleRow {
                            title_id: entry.title_id,
                            name: entry.name,
                            extdata_ids: entry.extdata_ids,
                            status: TitleStatus::Offline,
                            last_pushed: times.last_pushed,
                            last_pulled: times.last_pulled,
                            device: times.device,
                        });
                        continue;
                    }
                };

            // Note what each save holds now, so a later change can be dated.
            seen.observe(&game_id, &content_hash(&local_set), now);

            let last = self.store.load_last(&game_id).ok().flatten();
            let (view, server_device) = open.with_rotation(|| {
                read_clouds_server_view(&open, self.clouds.primary, &layout, &game_id)
            });
            let status = match plan::decide(Intent::Launch, &local_set, last.as_ref(), &view) {
                Decision::Noop | Decision::Adopt => TitleStatus::InSync,
                Decision::Push => TitleStatus::NewerOnConsole,
                Decision::Pull => TitleStatus::NewerOnService,
                Decision::Conflict => TitleStatus::BothChanged,
                Decision::Offline => TitleStatus::Offline,
                Decision::Held => TitleStatus::NewerOnService,
            };
            rows.push(TitleRow {
                title_id: entry.title_id,
                name: entry.name,
                extdata_ids: entry.extdata_ids,
                status,
                last_pushed: times.last_pushed,
                last_pulled: times.last_pulled,
                device: server_device.or(times.device),
            });
        }

        if any_signed_in {
            seen.save(&seen_path);
        }

        let prev_title = self.selected_title().map(|r| r.title_id);
        self.titles = rows;
        if let Some(tid) = prev_title {
            if let Some(pos) = self.titles.iter().position(|r| r.title_id == tid) {
                self.selected_title = pos;
            }
        }
        if self.selected_title >= self.titles.len() {
            self.selected_title = self.titles.len().saturating_sub(1);
        }
    }

    /// Refresh the published 3DS game library across the connected cloud(s) (#731, X23).
    ///
    /// When two clouds are connected and one cloud is unreachable, the library list still loads
    /// cleanly from the reachable cloud.
    pub fn refresh_library(&mut self, backend: &mut dyn ConsoleBackend) {
        self.reload_auth_status();
        self.sd_free_bytes = backend
            .install_target()
            .and_then(|t| t.free_bytes().map_err(|e| Error::Io(e.to_string())))
            .unwrap_or(0);

        // Game installs come from Dropbox or Google Drive only.
        if !(self.dropbox_signed_in || self.drive_signed_in) {
            self.library.clear();
            self.selected_game = 0;
            return;
        }

        let open = match self.open_clouds(backend) {
            Ok(c) if c.any() => c,
            Ok(_) => {
                self.library.clear();
                self.selected_game = 0;
                return;
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                self.library.clear();
                self.selected_game = 0;
                return;
            }
        };

        let mut app_ids = BTreeSet::new();
        let mut any_reachable = false;
        let mut remotes: Vec<&dyn Remote> = Vec::new();
        match (open.dropbox.as_ref(), open.drive.as_ref()) {
            (Some(dbx), Some(drv)) => {
                if let Some(pair) = self.clouds.primary.pair(dbx, drv) {
                    remotes.push(pair.primary);
                    remotes.push(pair.secondary);
                }
            }
            (Some(dbx), None) => remotes.push(dbx),
            (None, Some(drv)) => remotes.push(drv),
            (None, None) => {}
        }

        for remote in remotes {
            match open.with_rotation(|| remote.list("game-files")) {
                Ok(entries) => {
                    any_reachable = true;
                    for entry in entries {
                        if entry.is_dir {
                            app_ids.insert(entry.name);
                        }
                    }
                }
                Err(Error::NotFound(_)) => {
                    any_reachable = true;
                }
                Err(_) => {}
            }
        }

        if !any_reachable {
            self.library.clear();
            self.selected_game = 0;
            self.notice = Some("Offline: could not reach cloud to load game library.".into());
            return;
        }

        let mut rows = Vec::new();
        for app_id in app_ids {
            let plan_res = open.with_rotation(|| self.plan_for_library(&open, &app_id));
            let Ok(plan) = plan_res else {
                continue;
            };
            let installed_ver = backend
                .install_target()
                .ok()
                .and_then(|t| t.installed_version(plan.title_id).ok().flatten());
            let staged_bytes = staged_bytes_on_card(&self.paths.install_staging.join(&app_id))
                .min(plan.download_bytes);

            let status = if let Some(inst) = installed_ver {
                if inst >= plan.version {
                    LibraryStatus::Installed { version: inst }
                } else if plan.need_bytes > self.sd_free_bytes {
                    LibraryStatus::TooBig {
                        need_mb: need_mb(plan.need_bytes),
                    }
                } else {
                    LibraryStatus::UpdateAvailable {
                        installed: inst,
                        available: plan.version,
                    }
                }
            } else if plan.need_bytes > self.sd_free_bytes {
                LibraryStatus::TooBig {
                    need_mb: need_mb(plan.need_bytes),
                }
            } else {
                LibraryStatus::NotInstalled
            };

            rows.push(LibraryRow {
                app_id,
                title_id: plan.title_id,
                version: plan.version,
                download_bytes: plan.download_bytes,
                install_bytes: plan.install_bytes,
                need_bytes: plan.need_bytes,
                pieces: plan.pieces,
                status,
                staged_bytes,
            });
        }

        let prev_app = self.selected_game().map(|r| r.app_id.clone());
        self.library = rows;
        if let Some(app_id) = prev_app {
            if let Some(pos) = self.library.iter().position(|r| r.app_id == app_id) {
                self.selected_game = pos;
            }
        }
        if self.selected_game >= self.library.len() {
            self.selected_game = self.library.len().saturating_sub(1);
        }
    }

    /// Plan `app_id` against `ProbeTarget` across connected cloud(s) (falling back from primary to secondary via `MirrorSource`).
    fn plan_for_library(&self, open: &OpenClouds, app_id: &str) -> Result<Plan, InstallError> {
        match (open.dropbox.as_ref(), open.drive.as_ref()) {
            (Some(dbx), Some(drv)) => {
                let (primary, secondary): (&dyn GameSource, &dyn GameSource) =
                    match self.clouds.primary {
                        ConsoleCloud::GoogleDrive => (drv, dbx),
                        ConsoleCloud::Dropbox | ConsoleCloud::Nextcloud => (dbx, drv),
                    };
                let mirror = MirrorSource::new(primary, secondary);
                install::plan(&mirror, app_id, &ProbeTarget)
            }
            (Some(dbx), None) => install::plan(dbx, app_id, &ProbeTarget),
            (None, Some(drv)) => install::plan(drv, app_id, &ProbeTarget),
            (None, None) => Err(InstallError::NotPublished),
        }
    }

    /// Handle one button press with a default non-cancelling progress observer.
    pub fn handle_button(&mut self, button: PadButton, backend: &mut dyn ConsoleBackend) {
        self.handle_button_with(button, backend, &mut |_| StepControl::Continue);
    }

    /// Handle one button press, streaming intermediate progress screens to `observer`.
    pub fn handle_button_with(
        &mut self,
        button: PadButton,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        if matches!(self.modal, Modal::DropboxSignIn { .. }) {
            match button {
                PadButton::A => self.finish_dropbox_signin(backend),
                PadButton::B => self.cancel_signin(),
                PadButton::X => self.clear_auth_code(),
                _ => {}
            }
            return;
        }
        if matches!(self.modal, Modal::DriveSignIn { .. }) {
            match button {
                PadButton::A => self.finish_drive_signin(backend),
                PadButton::B => self.cancel_signin(),
                _ => {}
            }
            return;
        }

        if matches!(self.modal, Modal::NextcloudSignIn { .. }) {
            match button {
                PadButton::A => self.finish_nextcloud_signin(backend),
                PadButton::B => self.cancel_signin(),
                PadButton::X => self.set_nextcloud_field(""),
                PadButton::Up | PadButton::Down => {
                    if let Modal::NextcloudSignIn { field, .. } = &mut self.modal {
                        *field = if button == PadButton::Up {
                            field.up()
                        } else {
                            field.down()
                        };
                    }
                }
                _ => {}
            }
            return;
        }

        match button {
            PadButton::L => self.select_tab(self.tab.prev(), backend),
            PadButton::R => self.select_tab(self.tab.next(), backend),
            _ => match self.tab {
                Tab::Titles => self.handle_titles_button(button, backend, observer),
                Tab::Library => self.handle_library_button(button, backend, observer),
                Tab::Settings => self.handle_settings_button(button, backend),
            },
        }
    }

    /// Dispatch D-pad navigation, push (`A`/`X`), pull (`Y`), and refresh (`SELECT`) in the Titles tab.
    fn handle_titles_button(
        &mut self,
        button: PadButton,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        match button {
            PadButton::Up if self.selected_title > 0 => {
                self.selected_title -= 1;
            }
            PadButton::Down if self.selected_title + 1 < self.titles.len() => {
                self.selected_title += 1;
            }
            PadButton::A | PadButton::X => {
                self.push_selected_with(backend, observer);
            }
            PadButton::Y => {
                self.pull_selected_with(backend, observer);
            }
            PadButton::Select => {
                self.refresh_titles(backend);
                self.notice = Some("Refreshed title list.".into());
            }
            _ => {}
        }
    }

    /// Dispatch D-pad navigation, source cycling (`X`/Left/Right), install/resume (`A`), and refresh (`SELECT`) in the Library tab.
    fn handle_library_button(
        &mut self,
        button: PadButton,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        match button {
            PadButton::Up if self.selected_game > 0 => {
                self.selected_game -= 1;
            }
            PadButton::Down if self.selected_game + 1 < self.library.len() => {
                self.selected_game += 1;
            }
            PadButton::X | PadButton::Left | PadButton::Right => {
                self.cycle_install_source();
            }
            PadButton::A => {
                self.install_selected_with(backend, observer);
            }
            PadButton::Select => {
                self.refresh_library(backend);
                self.notice = Some("Refreshed game library.".into());
            }
            _ => {}
        }
    }

    /// Dispatch cloud selection, sign-in (`A`), sign-out (`X`), primary swap (`Y`), and mirror catch-up (`SELECT`) in Settings.
    fn handle_settings_button(&mut self, button: PadButton, backend: &mut dyn ConsoleBackend) {
        let selected_cloud = self.settings_cloud();
        match button {
            PadButton::Up => self.settings_row = self.settings_row.saturating_sub(1),
            PadButton::Down => {
                self.settings_row = (self.settings_row + 1).min(SETTINGS_ROWS.len() - 1);
            }
            PadButton::A if !self.is_signed_in(selected_cloud) => match selected_cloud {
                ConsoleCloud::Dropbox => self.start_dropbox_signin(backend),
                ConsoleCloud::GoogleDrive => self.start_drive_signin(backend),
                ConsoleCloud::Nextcloud => self.start_nextcloud_signin(),
            },
            // Also when signed out with a file left that cannot be read, so none stays for good.
            PadButton::X => {
                let present = match selected_cloud {
                    ConsoleCloud::Dropbox => self.dropbox_store().has_any_copy(),
                    ConsoleCloud::GoogleDrive => self.drive_store().has_any_copy(),
                    ConsoleCloud::Nextcloud => self.nextcloud_store().has_any_copy(),
                };
                if present {
                    self.sign_out_cloud(selected_cloud);
                }
            }
            PadButton::Y if self.dropbox_signed_in && self.drive_signed_in => {
                if let Some(other) = self.clouds.primary.other() {
                    self.clouds.primary = other;
                    self.persist_clouds_settings();
                    self.notice = Some(format!("Primary cloud set to {}.", other.label()));
                }
            }
            PadButton::Select if self.dropbox_signed_in && self.drive_signed_in => {
                self.retry_mirror_catchup(backend);
            }
            _ => {}
        }
    }

    /// The cloud on the Settings cursor's row.
    fn settings_cloud(&self) -> ConsoleCloud {
        SETTINGS_ROWS[self.settings_row.min(SETTINGS_ROWS.len() - 1)]
    }

    /// Whether `cloud` is signed in.
    fn is_signed_in(&self, cloud: ConsoleCloud) -> bool {
        match cloud {
            ConsoleCloud::Dropbox => self.dropbox_signed_in,
            ConsoleCloud::GoogleDrive => self.drive_signed_in,
            ConsoleCloud::Nextcloud => self.nextcloud_signed_in,
        }
    }

    /// Whether the screen says that `cloud`'s file is on the card and cannot be read. Only
    /// Nextcloud's is tracked: signing in again would replace it, but is refused beside another
    /// cloud. `X` deletes such a file for every cloud.
    fn is_file_unreadable(&self, cloud: ConsoleCloud) -> bool {
        cloud == ConsoleCloud::Nextcloud && self.nextcloud_file_unreadable
    }

    /// Say why `cloud` cannot be added now, when Nextcloud would end up beside another cloud.
    fn refuse_beside_nextcloud(&mut self, cloud: ConsoleCloud) -> bool {
        let notice = if cloud == ConsoleCloud::Nextcloud {
            (self.dropbox_signed_in || self.drive_signed_in)
                .then_some("Nextcloud syncs alone: sign out of the other clouds first.")
        } else {
            self.nextcloud_signed_in
                .then_some("Nextcloud syncs alone: sign out of Nextcloud first.")
        };
        if let Some(notice) = notice {
            self.notice = Some(notice.into());
        }
        notice.is_some()
    }

    /// Open the Nextcloud sign-in screen (server address, user name and app password).
    pub fn start_nextcloud_signin(&mut self) {
        if self.refuse_beside_nextcloud(ConsoleCloud::Nextcloud) {
            return;
        }
        self.modal = Modal::NextcloudSignIn {
            server: String::new(),
            user: String::new(),
            password: ZeroizingCode::default(),
            field: NextcloudField::Server,
        };
        self.notice = Some("Make an app password in Nextcloud first.".into());
    }

    /// Replace the text of the Nextcloud field the cursor is on (from the console keyboard), and
    /// move to the next one when it is not empty. The password is masked on screen.
    pub fn set_nextcloud_field(&mut self, text: &str) {
        if let Modal::NextcloudSignIn {
            server,
            user,
            password,
            field,
        } = &mut self.modal
        {
            match field {
                NextcloudField::Server => *server = text.trim().to_string(),
                NextcloudField::User => *user = text.trim().to_string(),
                NextcloudField::Password => password.set(text),
            }
            if !text.is_empty() {
                *field = field.down();
            }
        }
    }

    /// Check the typed account against the server and, only when it answers, store it. The
    /// password is wiped either way; on a failure the screen stays open with the address and
    /// user name kept.
    pub fn finish_nextcloud_signin(&mut self, backend: &mut dyn ConsoleBackend) {
        let Modal::NextcloudSignIn {
            server,
            user,
            password,
            field,
        } = &mut self.modal
        else {
            return;
        };
        let account = NextcloudAccount::new(server, user, Secret::new(password.as_str()));
        password.clear();
        *field = NextcloudField::Password;
        let store = self.nextcloud_store();
        let res = account.and_then(|account| {
            let transport = backend.transport_for(ConsoleCloud::Nextcloud)?;
            nextcloud_signin::sign_in(&account, transport, &store)
        });
        match res {
            Ok(()) => {
                self.modal = Modal::None;
                self.nextcloud_signed_in = true;
                self.persist_clouds_settings();
                self.notice = Some("Signed in to Nextcloud.".into());
                self.refresh_titles(backend);
            }
            Err(err) => {
                self.notice = Some(nextcloud_signin_message(&err));
            }
        }
    }

    /// Begin Dropbox PKCE no-browser sign-in (`signin::start_with_client`).
    pub fn start_dropbox_signin(&mut self, backend: &dyn ConsoleBackend) {
        if self.refuse_beside_nextcloud(ConsoleCloud::Dropbox) {
            return;
        }
        match signin::start_with_client(self.config.dropbox_client, backend.now()) {
            Ok(session) => {
                self.modal = Modal::DropboxSignIn {
                    session,
                    typed_code: ZeroizingCode::default(),
                };
                self.notice = Some("Open link or scan QR on phone, then enter code.".into());
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Begin Google Drive device-code no-browser sign-in (`drive_signin::start`, #731).
    pub fn start_drive_signin(&mut self, backend: &dyn ConsoleBackend) {
        if self.refuse_beside_nextcloud(ConsoleCloud::GoogleDrive) {
            return;
        }
        let transport = match backend.transport_for(ConsoleCloud::GoogleDrive) {
            Ok(t) => t,
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };
        match drive_signin::start(transport.as_ref(), backend.now()) {
            Ok(session) => {
                self.modal = Modal::DriveSignIn { session };
                self.notice = Some("Open google.com/device on phone and enter code.".into());
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Replace the in-memory authorization code typed on the console keyboard (masked with `*` on
    /// screen, wiped when sign-in finishes or cancels).
    pub fn set_auth_code(&mut self, code: &str) {
        if let Modal::DropboxSignIn { typed_code, .. } = &mut self.modal {
            typed_code.set(code.trim());
        }
    }

    /// Clear any typed authorization code characters, zeroizing the buffer.
    pub fn clear_auth_code(&mut self) {
        if let Modal::DropboxSignIn { typed_code, .. } = &mut self.modal {
            typed_code.clear();
        }
    }

    /// Cancel an active sign-in screen, zeroizing any typed code.
    pub fn cancel_signin(&mut self) {
        self.modal = Modal::None;
        self.notice = Some("Sign-in cancelled.".into());
    }

    /// Exchange the typed Dropbox authorization code and store only the refresh token atomically.
    pub fn finish_dropbox_signin(&mut self, backend: &mut dyn ConsoleBackend) {
        let (session, mut code) = match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::DropboxSignIn {
                session,
                typed_code,
            } => (session, typed_code),
            other => {
                self.modal = other;
                return;
            }
        };

        if code.as_str().trim().is_empty() {
            self.modal = Modal::DropboxSignIn {
                session,
                typed_code: code,
            };
            self.notice = Some("Enter the authorization code from Dropbox first.".into());
            return;
        }

        let transport = match backend.transport_for(ConsoleCloud::Dropbox) {
            Ok(t) => t,
            Err(err) => {
                code.clear();
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };

        let store = self.dropbox_store();
        let res = session.finish(code.as_str(), transport.as_ref(), &store, backend.clock());
        code.clear();

        match res {
            Ok(_) => {
                self.dropbox_signed_in = true;
                if !self.drive_signed_in {
                    self.clouds = CloudsSettings::single(ConsoleCloud::Dropbox);
                    self.install_source = InstallSourceChoice::Dropbox;
                } else {
                    self.install_source = InstallSourceChoice::Either;
                }
                self.persist_clouds_settings();
                self.notice = Some("Signed in to Dropbox.".into());
                self.refresh_titles(backend);
            }
            Err(err) => {
                self.dropbox_signed_in = false;
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Poll Google Drive's token endpoint and store only the refresh token in `gdrive.token`.
    pub fn finish_drive_signin(&mut self, backend: &mut dyn ConsoleBackend) {
        let session = match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::DriveSignIn { session } => session,
            other => {
                self.modal = other;
                return;
            }
        };

        let transport = match backend.transport_for(ConsoleCloud::GoogleDrive) {
            Ok(t) => t,
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };

        let store = self.drive_store();
        let res = drive_signin::finish(
            &session,
            transport.as_ref(),
            backend.clock(),
            &|secs| backend.sleep(secs),
            &store,
        );

        match res {
            Ok(()) => {
                self.drive_signed_in = true;
                if !self.dropbox_signed_in {
                    self.clouds = CloudsSettings::single(ConsoleCloud::GoogleDrive);
                    self.install_source = InstallSourceChoice::GoogleDrive;
                } else {
                    self.install_source = InstallSourceChoice::Either;
                }
                self.persist_clouds_settings();
                self.notice = Some("Signed in to Google Drive.".into());
                self.refresh_titles(backend);
            }
            Err(err) => {
                self.drive_signed_in = false;
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Sign out of Dropbox by deleting `dropbox.token` and updating `clouds.json`.
    pub fn sign_out_dropbox(&mut self) {
        self.sign_out_cloud(ConsoleCloud::Dropbox);
    }

    /// Sign out of Google Drive by deleting `gdrive.token` and updating `clouds.json`.
    pub fn sign_out_drive(&mut self) {
        self.sign_out_cloud(ConsoleCloud::GoogleDrive);
    }

    /// Sign out of `cloud`, removing its token file and updating `clouds.json`.
    pub fn sign_out_cloud(&mut self, cloud: ConsoleCloud) {
        let removed = match cloud {
            ConsoleCloud::Dropbox => self.dropbox_store().remove(),
            ConsoleCloud::GoogleDrive => self.drive_store().remove(),
            ConsoleCloud::Nextcloud => self.nextcloud_store().remove(),
        };
        match removed {
            Ok(()) => {
                match cloud {
                    ConsoleCloud::Dropbox => self.dropbox_signed_in = false,
                    ConsoleCloud::GoogleDrive => self.drive_signed_in = false,
                    ConsoleCloud::Nextcloud => {
                        self.nextcloud_signed_in = false;
                        self.nextcloud_service = None;
                        self.nextcloud_file_unreadable = false;
                    }
                }
                self.persist_clouds_settings();
                if self.dropbox_signed_in && !self.drive_signed_in {
                    self.install_source = InstallSourceChoice::Dropbox;
                } else if self.drive_signed_in && !self.dropbox_signed_in {
                    self.install_source = InstallSourceChoice::GoogleDrive;
                } else if !self.dropbox_signed_in && !self.drive_signed_in {
                    if !self.nextcloud_signed_in {
                        for row in &mut self.titles {
                            if !row.status.is_skipped() {
                                row.status = TitleStatus::SignedOut;
                            }
                        }
                    }
                    self.library.clear();
                }
                self.notice = Some(if cloud == ConsoleCloud::Nextcloud {
                    "Nextcloud file deleted. Revoke the app password in Nextcloud.".into()
                } else {
                    format!("Signed out of {}; token file deleted.", cloud.label())
                });
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Catch up any pending mirror entries when both Dropbox and Google Drive are reachable.
    pub fn retry_mirror_catchup(&mut self, backend: &mut dyn ConsoleBackend) {
        self.reload_auth_status();
        if !(self.dropbox_signed_in && self.drive_signed_in) {
            return;
        }
        let open = match self.open_clouds(backend) {
            Ok(c) => c,
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };
        let Some((dbx, drv)) = open.both() else {
            return;
        };
        let Ok(layout) = Layout::new(&self.config.layout_root) else {
            return;
        };
        let Some(pair) = self.clouds.primary.pair(dbx, drv) else {
            return;
        };
        let scratch = self.paths.sync_staging.join("mirror-retry");
        match open.with_rotation(|| {
            retry_title_pending(
                &pair,
                &layout,
                &self.config.device,
                backend.now(),
                &self.store,
                &scratch,
            )
        }) {
            Ok(retried) => {
                let remaining = self.store.mirror_pending().map(|v| v.len()).unwrap_or(0);
                if let Some((_, first)) = retried.failed.first() {
                    // Name every title that failed; the others were caught up (#861).
                    let games: Vec<&str> = retried.failed.iter().map(|f| f.0.as_str()).collect();
                    self.notice = Some(format!(
                        "Could not catch up {}: {}",
                        games.join(", "),
                        safe_error_message(first)
                    ));
                } else if remaining == 0 {
                    self.notice = Some(format!(
                        "Dropbox + Google Drive: in sync ({} caught up).",
                        retried.done.len()
                    ));
                } else {
                    self.notice = Some(format!("{} behind ({remaining}).", self.behind_label()));
                }
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
            }
        }
    }

    /// Install (or resume installing) the currently selected game in the Library (#731, X23).
    pub fn install_selected(&mut self, backend: &mut dyn ConsoleBackend) {
        self.install_selected_with(backend, &mut |_| StepControl::Continue);
    }

    /// Install (or resume) the selected game in the Library, streaming progress frames to
    /// `observer`. Pressing `B` (`StepControl::Cancel`) stops at the next piece boundary while
    /// keeping verified/downloaded pieces on the SD card.
    pub fn install_selected_with(
        &mut self,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        let Some(row) = self.library.get(self.selected_game).cloned() else {
            self.notice = Some("No game selected in library.".into());
            return;
        };

        self.reload_auth_status();
        let open = match self.open_clouds(backend) {
            Ok(c) if c.any() => c,
            Ok(_) => {
                self.notice = Some("Sign in under Settings first.".into());
                return;
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };

        // Resolve requested source choice against connected clouds.
        let choice = self.install_source;
        match choice {
            InstallSourceChoice::Dropbox if open.dropbox.is_none() => {
                self.notice = Some("Dropbox is not signed in. Change source or sign in.".into());
                return;
            }
            InstallSourceChoice::GoogleDrive if open.drive.is_none() => {
                self.notice =
                    Some("Google Drive is not signed in. Change source or sign in.".into());
                return;
            }
            _ => {}
        }

        let staging = self.paths.install_staging.join(&row.app_id);
        let chunk = self.config.install_chunk;
        let source_label = choice.label();
        let stop = AtomicBool::new(false);

        let install_res = open.with_rotation(|| -> Result<Plan, InstallError> {
            let mirror_holder;
            let source: &dyn GameSource = match choice {
                InstallSourceChoice::Dropbox => {
                    open.dropbox.as_ref().expect("checked dropbox is signed in")
                }
                InstallSourceChoice::GoogleDrive => {
                    open.drive.as_ref().expect("checked drive is signed in")
                }
                InstallSourceChoice::Either => match (open.dropbox.as_ref(), open.drive.as_ref()) {
                    (Some(dbx), Some(drv)) => {
                        let (primary, secondary): (&dyn GameSource, &dyn GameSource) =
                            match self.clouds.primary {
                                ConsoleCloud::GoogleDrive => (drv, dbx),
                                ConsoleCloud::Dropbox | ConsoleCloud::Nextcloud => (dbx, drv),
                            };
                        mirror_holder = MirrorSource::new(primary, secondary);
                        &mirror_holder
                    }
                    (Some(dbx), None) => dbx,
                    (None, Some(drv)) => drv,
                    (None, None) => return Err(InstallError::NotPublished),
                },
            };

            let app_id = row.app_id.clone();
            let mut on_progress = |p: &Progress| {
                self.modal = Modal::InstallProgress {
                    app_id: app_id.clone(),
                    source_label,
                    progress: p.clone(),
                };
                let screens = self.render();
                if observer(&screens) == StepControl::Cancel {
                    stop.store(true, Ordering::Relaxed);
                }
            };

            let target = backend
                .install_target()
                .map_err(|_| InstallError::Target("install target unavailable".into()))?;
            install_with_chunk(
                source,
                &row.app_id,
                &staging,
                chunk,
                target,
                &stop,
                &mut on_progress,
            )
        });

        self.modal = Modal::None;
        match install_res {
            Ok(plan) => {
                self.notice = Some(format!(
                    "Installed {} (v{}, {}).",
                    row.app_id,
                    plan.version,
                    format_bytes(plan.download_bytes)
                ));
            }
            Err(err) => {
                self.notice = Some(describe_install_error(&err));
            }
        }
        self.refresh_library(backend);
    }

    /// Push the currently selected title.
    pub fn push_selected(&mut self, backend: &mut dyn ConsoleBackend) {
        self.push_selected_with(backend, &mut |_| StepControl::Continue);
    }

    /// Push the currently selected title with progress frames reported to `observer`.
    pub fn push_selected_with(
        &mut self,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        self.run_title_sync(SyncKind::Push, backend, observer);
    }

    /// Pull the currently selected title.
    pub fn pull_selected(&mut self, backend: &mut dyn ConsoleBackend) {
        self.pull_selected_with(backend, &mut |_| StepControl::Continue);
    }

    /// Pull the currently selected title with progress frames reported to `observer`.
    pub fn pull_selected_with(
        &mut self,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        self.run_title_sync(SyncKind::Pull, backend, observer);
    }

    /// Execute a staged, `B`-cancellable push or pull for the selected title across one or both connected clouds.
    fn run_title_sync(
        &mut self,
        kind: SyncKind,
        backend: &mut dyn ConsoleBackend,
        observer: &mut dyn FnMut(&Screens) -> StepControl,
    ) {
        let Some(row) = self.titles.get(self.selected_title).cloned() else {
            self.notice = Some("No title selected.".into());
            return;
        };

        if let TitleStatus::Skipped { reason } = row.status {
            self.notice = Some(format!("Unavailable: {reason}"));
            return;
        }

        self.reload_auth_status();
        if !self.any_signed_in() {
            self.notice = Some("Sign in under Settings first.".into());
            return;
        }

        let open = match self.open_clouds(backend) {
            Ok(c) if c.any() => c,
            Ok(_) => {
                self.notice = Some("Sign in under Settings first.".into());
                return;
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };

        let Ok(title_id) = TitleId::new(row.title_id) else {
            self.notice = Some("Title ID is not a syncable 3DS application.".into());
            return;
        };
        let game_id = title_id.game_id();
        let staging = self.paths.sync_staging.join(&game_id);
        let layout = match Layout::new(&self.config.layout_root) {
            Ok(l) => l,
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                return;
            }
        };

        let stop = AtomicBool::new(false);
        self.modal = Modal::SyncProgress {
            title_name: row.name.clone(),
            kind,
            step: "Preparing archives...".into(),
        };
        if observer(&self.render()) == StepControl::Cancel {
            stop.store(true, Ordering::Relaxed);
        }
        if stop.load(Ordering::Relaxed) {
            self.modal = Modal::None;
            self.notice = Some(cancelled_sync_message(kind));
            return;
        }

        let save_box = match backend.console().open(ArchiveKind::SaveData {
            title_id: row.title_id,
        }) {
            Ok(a) => a,
            Err(_) => {
                self.modal = Modal::None;
                self.notice = Some("Could not open title save archive.".into());
                return;
            }
        };
        let mut ext_boxes: Vec<(ExtdataId, Box<dyn SaveArchive>)> =
            Vec::with_capacity(row.extdata_ids.len());
        for &raw_ext in &row.extdata_ids {
            let Ok(ext_id) = ExtdataId::new(raw_ext) else {
                self.modal = Modal::None;
                self.notice = Some("Title extdata ID is outside the 3DS contract.".into());
                return;
            };
            match backend.console().open(ArchiveKind::ExtData {
                extdata_id: raw_ext,
            }) {
                Ok(a) => ext_boxes.push((ext_id, a)),
                Err(_) => {
                    self.modal = Modal::None;
                    self.notice = Some("Could not open title extdata archive.".into());
                    return;
                }
            }
        }

        let target_label = if open.both().is_some() {
            "Dropbox + Google Drive"
        } else if open.dropbox.is_some() {
            "Dropbox"
        } else if open.drive.is_some() {
            "Google Drive"
        } else {
            "Nextcloud"
        };
        self.modal = Modal::SyncProgress {
            title_name: row.name.clone(),
            kind,
            step: format!("Transferring with {target_label}..."),
        };
        let step_screens = self.render();

        let guarded_save = PreCommitCancelArchive {
            inner: save_box.as_ref(),
            stop: &stop,
        };
        let guarded_ext: Vec<(ExtdataId, PreCommitCancelArchive<'_>)> = ext_boxes
            .iter()
            .map(|(id, a)| {
                (
                    *id,
                    PreCommitCancelArchive {
                        inner: a.as_ref(),
                        stop: &stop,
                    },
                )
            })
            .collect();
        let title_archives = TitleArchives {
            title: title_id,
            name: row.name.clone(),
            save: &guarded_save,
            extdata: guarded_ext
                .iter()
                .map(|(id, a)| (*id, a as &dyn SaveArchive))
                .collect(),
        };

        let shared_obs = std::cell::RefCell::new(observer);
        let now = backend.now();
        // A save that cannot be read has no time; the sync itself reports the failure.
        let saved_at = match local_save_set(backend.console(), row.title_id, &row.extdata_ids) {
            Ok(set) => {
                let path = self.seen_saves_path();
                let mut seen = SeenSaves::load(&path);
                let at = seen.observe(&game_id, &content_hash(&set), now);
                seen.save(&path);
                at
            }
            Err(_) => 0,
        };

        let result: save_relay::Result<SyncReport> =
            open.with_rotation(|| match (open.dropbox.as_ref(), open.drive.as_ref()) {
                (Some(dbx), Some(drv)) => {
                    let c_dbx = CancellableRemote {
                        inner: dbx,
                        stop: &stop,
                        screens: &step_screens,
                        observer: &shared_obs,
                    };
                    let c_drv = CancellableRemote {
                        inner: drv,
                        stop: &stop,
                        screens: &step_screens,
                        observer: &shared_obs,
                    };
                    let Some(pair) = self.clouds.primary.pair(&c_dbx, &c_drv) else {
                        return Err(Error::NotSetUp);
                    };
                    if kind == SyncKind::Push {
                        push_title_mirrored(
                            &pair,
                            &layout,
                            &self.config.device,
                            now,
                            &self.store,
                            &title_archives,
                            &staging,
                            saved_at,
                        )
                        .map(|m| m.report)
                    } else {
                        pull_title_mirrored(
                            &pair,
                            &layout,
                            &self.config.device,
                            now,
                            &self.store,
                            &title_archives,
                            &staging,
                            saved_at,
                            false,
                        )
                        .map(|m| m.report)
                    }
                }
                _ => {
                    let Some(remote) = open.single() else {
                        return Err(Error::NotSetUp);
                    };
                    let cancellable = CancellableRemote {
                        inner: remote,
                        stop: &stop,
                        screens: &step_screens,
                        observer: &shared_obs,
                    };
                    let session = save_relay::sync::Session {
                        remote: &cancellable,
                        layout,
                        device: self.config.device.clone(),
                        now,
                    };
                    if kind == SyncKind::Push {
                        push_title(&session, &self.store, &title_archives, &staging, saved_at)
                    } else {
                        pull_title(
                            &session,
                            &self.store,
                            &title_archives,
                            &staging,
                            saved_at,
                            false,
                        )
                    }
                }
            });

        self.modal = Modal::None;

        if stop.load(Ordering::Relaxed) || is_cancelled_error(&result) {
            self.notice = Some(cancelled_sync_message(kind));
            self.refresh_titles(backend);
            return;
        }

        match result {
            Ok(report) => {
                self.apply_sync_report(kind, &game_id, &row.name, &report, now);
                self.refresh_titles(backend);
            }
            Err(err) => {
                self.notice = Some(safe_error_message(&err));
                self.refresh_titles(backend);
            }
        }
    }

    /// Record per-title push/pull timestamps and update `self.notice` from a completed `SyncReport`.
    fn apply_sync_report(
        &mut self,
        kind: SyncKind,
        game_id: &str,
        title_name: &str,
        report: &SyncReport,
        now: u64,
    ) {
        let now_rfc = stamp::rfc3339(now);
        let server_dev = report.sync.server.as_ref().map(|s| s.device.clone());

        match report.sync.action {
            Action::Pushed => {
                self.record_title_times(
                    game_id,
                    Some(now_rfc),
                    None,
                    Some(self.config.device.clone()),
                );
            }
            Action::Pulled | Action::Adopted => {
                self.record_title_times(game_id, None, Some(now_rfc), server_dev);
            }
            Action::Noop => {
                if let Some(dev) = server_dev {
                    self.record_title_times(game_id, None, None, Some(dev));
                }
            }
            _ => {}
        }

        if let Some(backup) = report.sync.backup.as_deref() {
            self.notice = Some(format!(
                "Both sides changed: kept the other copy, restore it from {backup}"
            ));
            return;
        }

        self.notice = Some(match report.sync.action {
            Action::Pushed => format!("Pushed {title_name}."),
            Action::Pulled => format!("Pulled {title_name}."),
            Action::Noop | Action::Adopted => format!("{title_name} is already in sync."),
            Action::Offline | Action::Deferred => {
                "Offline: could not reach cloud. Local save unchanged.".into()
            }
            Action::Held => match report.held.as_ref() {
                Some(h) => format!("Open on {}; push there first.", h.device),
                None => "Title is open on another device.".into(),
            },
            Action::Conflict => "Both sides changed; sync stopped without overwriting.".into(),
        });
        let _ = kind;
    }

    /// Path to `<store_data>/3ds-save-seen.json`, the saves last seen ([`SeenSaves`]).
    fn seen_saves_path(&self) -> PathBuf {
        self.paths.store_data.join("3ds-save-seen.json")
    }

    /// Path to `<store_data>/3ds-title-times.json` storing non-secret last-pushed/pulled timestamps.
    fn title_ledger_path(&self) -> PathBuf {
        self.paths.store_data.join("3ds-title-times.json")
    }

    /// Load the per-title timestamp ledger from disk, returning an empty map if absent or corrupt.
    fn load_title_ledger(&self) -> BTreeMap<String, TitleTimes> {
        let Ok(text) = fs::read_to_string(self.title_ledger_path()) else {
            return BTreeMap::new();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// Atomically update `game_id`'s `last_pushed`, `last_pulled`, and `device` fields in `3ds-title-times.json`.
    fn record_title_times(
        &self,
        game_id: &str,
        pushed: Option<String>,
        pulled: Option<String>,
        device: Option<String>,
    ) {
        let mut ledger = self.load_title_ledger();
        let entry = ledger.entry(game_id.to_string()).or_default();
        if let Some(t) = pushed {
            entry.last_pushed = Some(t);
        }
        if let Some(t) = pulled {
            entry.last_pulled = Some(t);
        }
        if let Some(d) = device {
            entry.device = Some(d);
        }
        if let Ok(json) = serde_json::to_string_pretty(&ledger) {
            let path = self.title_ledger_path();
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let tmp = path.with_extension("json.tmp");
            // Not a plain rename: the console's card may refuse one over the old file.
            if fs::write(&tmp, format!("{json}\n")).is_err()
                || crate::sync::rename_atomic(&tmp, &path).is_err()
            {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    /// Render the current state to the 50x30 top and 40x30 bottom console grids.
    pub fn render(&self) -> Screens {
        let mut top = Builder::new(TOP_COLS, SCREEN_LINES);
        let mut bottom = Builder::new(BOTTOM_COLS, SCREEN_LINES);

        match &self.modal {
            Modal::DropboxSignIn {
                session,
                typed_code,
            } => {
                self.render_dropbox_signin(&mut top, &mut bottom, session, typed_code.char_len());
            }
            Modal::DriveSignIn { session } => {
                self.render_drive_signin(&mut top, &mut bottom, session);
            }
            Modal::NextcloudSignIn {
                server,
                user,
                password,
                field,
            } => {
                self.render_nextcloud_signin(
                    &mut top,
                    &mut bottom,
                    [server.as_str(), user.as_str()],
                    password.char_len(),
                    *field,
                );
            }
            Modal::SyncProgress {
                title_name,
                kind,
                step,
            } => {
                self.render_sync_progress(&mut top, &mut bottom, title_name, *kind, step);
            }
            Modal::InstallProgress {
                app_id,
                source_label,
                progress,
            } => {
                self.render_install_progress(&mut top, &mut bottom, app_id, source_label, progress);
            }
            Modal::None => match self.tab {
                Tab::Titles => self.render_titles(&mut top, &mut bottom),
                Tab::Library => self.render_library(&mut top, &mut bottom),
                Tab::Settings => self.render_settings(&mut top, &mut bottom),
            },
        }

        Screens {
            top: top.finish(),
            bottom: bottom.finish(),
        }
    }

    /// Render the two-line top-screen tab bar and cloud connection summary.
    fn render_header(&self, top: &mut Builder) {
        let tabs = match self.tab {
            Tab::Titles => "[Titles] Library Settings",
            Tab::Library => " Titles [Library] Settings",
            Tab::Settings => " Titles Library [Settings]",
        };
        let conn = match (self.dropbox_signed_in, self.drive_signed_in) {
            _ if self.mixed_clouds() => "Sign one out",
            (true, true) => "2 clouds",
            (true, false) => "Dropbox",
            (false, true) => "Drive",
            (false, false) if self.nextcloud_signed_in => "Nextcloud",
            (false, false) => "Signed out",
        };
        top.push(&format!("save-relay {tabs} | {conn}"));
        top.push(&"=".repeat(TOP_COLS));
    }

    /// Render the Titles list and selected title details on the top screen plus button hints on the bottom screen.
    fn render_titles(&self, top: &mut Builder, bottom: &mut Builder) {
        self.render_header(top);

        if self.titles.is_empty() {
            top.push("No readable 3DS save archives found.");
        } else {
            let max_rows = 14usize;
            let start = self
                .selected_title
                .saturating_sub(max_rows / 2)
                .min(self.titles.len().saturating_sub(max_rows));
            let end = (start + max_rows).min(self.titles.len());

            for (idx, row) in self.titles[start..end].iter().enumerate() {
                let real_idx = start + idx;
                let cursor = if real_idx == self.selected_title {
                    ">"
                } else {
                    " "
                };
                if row.status.is_skipped() {
                    top.push(&format!("{cursor} [skip] {} (unavailable)", row.name));
                } else {
                    top.push(&format!("{cursor} {} [{}]", row.name, row.status.label()));
                }
            }

            top.push(&"-".repeat(TOP_COLS));
            if let Some(sel) = self.selected_title() {
                top.push(&format!("Title: {} ({:016x})", sel.name, sel.title_id));
                match &sel.status {
                    TitleStatus::Skipped { reason } => {
                        top.push("Status: unavailable (never synced)");
                        top.push_wrapped(&format!("Why: {reason}"));
                    }
                    other => {
                        let dev = sel.device.as_deref().unwrap_or("-");
                        top.push(&format!("State: {} | Device: {dev}", other.label()));
                        let pushed = short_stamp(sel.last_pushed.as_deref());
                        let pulled = short_stamp(sel.last_pulled.as_deref());
                        top.push(&format!("Pushed: {pushed} | Pulled: {pulled}"));
                    }
                }
            }
        }

        bottom.push("Title Sync (Wi-Fi only)");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        if let Some(sel) = self.selected_title() {
            if let TitleStatus::Skipped { reason } = &sel.status {
                bottom.push("Push / Pull disabled for this title:");
                bottom.push_wrapped(reason);
            } else {
                bottom.push("A / X : Push selected title");
                bottom.push("Y     : Pull selected title");
                bottom.push("SELECT: Refresh status");
            }
        } else {
            bottom.push("SELECT: Refresh titles");
        }
        bottom.push("Up/Dn : Select title");
        bottom.push("L / R : Library / Settings");
        bottom.push("START : Exit");
        self.render_notice_box(top, bottom);
    }

    /// Render published 3DS games, SD free space, and resume status on the top screen plus Library controls on the bottom screen.
    fn render_library(&self, top: &mut Builder, bottom: &mut Builder) {
        self.render_header(top);
        top.push(&format!(
            "Game Library | SD free: {}",
            format_bytes(self.sd_free_bytes)
        ));
        top.push(&"-".repeat(TOP_COLS));

        if !(self.dropbox_signed_in || self.drive_signed_in) && self.nextcloud_signed_in {
            top.push("Game installs need Dropbox or Google Drive.");
        } else if !(self.dropbox_signed_in || self.drive_signed_in) {
            top.push("Sign in under Settings to browse published games.");
        } else if self.library.is_empty() {
            top.push("No published 3DS games found on connected cloud.");
        } else {
            let max_rows = 12usize;
            let start = self
                .selected_game
                .saturating_sub(max_rows / 2)
                .min(self.library.len().saturating_sub(max_rows));
            let end = (start + max_rows).min(self.library.len());

            for (idx, row) in self.library[start..end].iter().enumerate() {
                let real_idx = start + idx;
                let cursor = if real_idx == self.selected_game {
                    ">"
                } else {
                    " "
                };
                let size_str = format_bytes(row.download_bytes);
                let tag = match &row.status {
                    LibraryStatus::TooBig { need_mb } => {
                        format!("[disabled] needs {need_mb} MB free")
                    }
                    other if row.can_resume() => {
                        format!("[{}; Resume]", other.label())
                    }
                    other => format!("[{}]", other.label()),
                };
                top.push(&format!("{cursor} {}  {size_str}  {tag}", row.app_id));
            }

            top.push(&"-".repeat(TOP_COLS));
            if let Some(sel) = self.selected_game() {
                top.push(&format!(
                    "Game: {} v{} ({})",
                    sel.app_id,
                    sel.version,
                    format_bytes(sel.download_bytes)
                ));
                top.push(&format!("Status: {}", sel.status.label()));
                top.push(&format!("Source: {}", self.install_source.label()));
                if sel.can_resume() {
                    top.push(&format!(
                        "Resume: {} already on card",
                        format_bytes(sel.staged_bytes)
                    ));
                }
            }
        }

        bottom.push("Library Actions");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        if let Some(sel) = self.selected_game() {
            match &sel.status {
                LibraryStatus::TooBig { need_mb } => {
                    bottom.push(&format!("Disabled: needs {need_mb} MB free"));
                }
                LibraryStatus::Installed { version } => {
                    bottom.push(&format!("Installed (v{version})"));
                }
                LibraryStatus::UpdateAvailable { .. } | LibraryStatus::NotInstalled => {
                    if sel.can_resume() {
                        bottom.push(&format!(
                            "A : Resume ({} on card)",
                            format_bytes(sel.staged_bytes)
                        ));
                    } else if matches!(sel.status, LibraryStatus::UpdateAvailable { .. }) {
                        bottom.push("A     : Install update");
                    } else {
                        bottom.push("A     : Install game");
                    }
                }
            }
            bottom.push(&format!("X     : Source ({})", self.install_source.label()));
            bottom.push("SELECT: Refresh library");
            bottom.push("Up/Dn : Select game");
        } else {
            bottom.push("SELECT: Refresh library");
        }
        bottom.push("L / R : Titles / Settings");
        bottom.push("START : Exit");
        self.render_notice_box(top, bottom);
    }

    /// Render Dropbox and Google Drive sign-in status, primary badge, and mirror status in the Settings tab.
    fn render_settings(&self, top: &mut Builder, bottom: &mut Builder) {
        self.render_header(top);
        top.push("Cloud Settings (Wi-Fi only, no background sync)");
        top.push("");

        for (row, cloud) in SETTINGS_ROWS.into_iter().enumerate() {
            let cursor = if self.settings_row == row { ">" } else { " " };
            let signed_in = self.is_signed_in(cloud);
            let state = if signed_in {
                "Signed in"
            } else if self.is_file_unreadable(cloud) {
                "File unreadable"
            } else {
                "Signed out"
            };
            let primary =
                if signed_in && cloud != ConsoleCloud::Nextcloud && self.clouds.primary == cloud {
                    " [primary]"
                } else {
                    ""
                };
            top.push(&format!("{cursor} {}: {state}{primary}", cloud.label()));
        }
        top.push("");

        if self.mixed_clouds() {
            top.push_wrapped("Nextcloud syncs alone: sign out of it or of the other clouds.");
        } else if self.nextcloud_signed_in {
            top.push("Connected: Nextcloud (syncs alone)");
        } else if let Some(mirror_line) = self.mirror_status_line() {
            top.push(&mirror_line);
        } else if self.dropbox_signed_in {
            top.push("Connected: Dropbox (sign in to Google Drive below)");
        } else if self.drive_signed_in {
            top.push("Connected: Google Drive (sign in to Dropbox above)");
        } else {
            top.push("Not connected: sign in to a cloud service.");
        }

        top.push("");
        top.push("Tokens live in separate SD files; never in clouds.json.");

        let sel_signed_in = self.is_signed_in(self.settings_cloud());
        let sel_label = self.settings_cloud().label();

        bottom.push("Settings Actions");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push("Up/Dn : Choose cloud service");
        if sel_signed_in {
            bottom.push(&format!("X     : Sign out of {sel_label}"));
        } else {
            bottom.push(&format!("A     : Sign in to {sel_label}"));
            if self.is_file_unreadable(self.settings_cloud()) {
                bottom.push(&format!("X     : Delete {sel_label} file"));
            }
        }
        if self.dropbox_signed_in && self.drive_signed_in {
            bottom.push("Y     : Switch primary cloud");
            bottom.push("SELECT: Sync behind cloud");
        }
        bottom.push("L / R : Library / Titles");
        bottom.push("START : Exit");
        self.render_notice_box(top, bottom);
    }

    /// Render the Dropbox PKCE QR payload status, short link, and `*`-masked code length modal.
    fn render_dropbox_signin(
        &self,
        top: &mut Builder,
        bottom: &mut Builder,
        session: &SignInSession,
        code_len: usize,
    ) {
        top.push("Dropbox Sign-In (PKCE, no browser)");
        top.push(&"=".repeat(TOP_COLS));
        top.push(&format!(
            "QR payload ready ({} bytes)",
            session.qr_payload().len()
        ));
        top.push("Open this link on your phone:");
        top.push_wrapped(session.short_link());
        top.push(&"-".repeat(TOP_COLS));
        let masked = if code_len == 0 {
            "(empty)".to_string()
        } else {
            "*".repeat(code_len.min(32))
        };
        top.push(&format!("Typed code: {masked}"));

        bottom.push("Dropbox Code Entry");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push("Y : Open keyboard to enter code");
        bottom.push("A : Finish sign-in");
        bottom.push("X : Clear typed code");
        bottom.push("B : Cancel sign-in");
        self.render_notice_box(top, bottom);
    }

    /// Render the Google Drive device-code URL, user code, and `drive.file` scope modal.
    fn render_drive_signin(&self, top: &mut Builder, bottom: &mut Builder, session: &DriveSession) {
        top.push("Google Drive Sign-In (device code)");
        top.push(&"=".repeat(TOP_COLS));
        top.push(&format!(
            "QR payload ready ({} bytes)",
            session.qr_payload().len()
        ));
        top.push("1. Open on your phone:");
        top.push_wrapped(session.url());
        top.push("");
        top.push(&format!("2. Enter code: {}", session.user_code()));
        top.push("");
        top.push("Scope: drive.file (save-relay files only)");

        bottom.push("Google Drive Approval");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push("A : Approved on phone (finish)");
        bottom.push("B : Cancel sign-in");
        self.render_notice_box(top, bottom);
    }

    /// Render the Nextcloud sign-in screen: the address and user name as typed, the password as
    /// `*`.
    fn render_nextcloud_signin(
        &self,
        top: &mut Builder,
        bottom: &mut Builder,
        [server, user]: [&str; 2],
        password_len: usize,
        field: NextcloudField,
    ) {
        top.push("Nextcloud Sign-In (app password)");
        top.push(&"=".repeat(TOP_COLS));
        let mark = |this| if field == this { ">" } else { " " };
        let shown = |text: &str| {
            if text.is_empty() {
                "(empty)".to_string()
            } else {
                text.to_string()
            }
        };
        top.push(&format!("{} Server:", mark(NextcloudField::Server)));
        top.push_wrapped(&shown(server));
        top.push(&format!("{} User:", mark(NextcloudField::User)));
        top.push_wrapped(&shown(user));
        top.push(&format!("{} App password:", mark(NextcloudField::Password)));
        top.push(&shown(&"*".repeat(password_len.min(32))));
        top.push("");
        top.push_wrapped(
            "Kept on the SD card, where anything on this console can read it. Revoke it in \
             Nextcloud to end access.",
        );

        bottom.push("Nextcloud Account");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push("Up/Dn : Choose field");
        bottom.push("Y : Open keyboard for this field");
        bottom.push("X : Clear this field");
        bottom.push("A : Check and save");
        bottom.push("B : Cancel sign-in");
        self.render_notice_box(top, bottom);
    }

    /// Render the in-flight save push/pull progress modal with `B : Cancel` hint.
    fn render_sync_progress(
        &self,
        top: &mut Builder,
        bottom: &mut Builder,
        title_name: &str,
        kind: SyncKind,
        step: &str,
    ) {
        top.push(&format!("{} Save", kind.verb()));
        top.push(&"=".repeat(TOP_COLS));
        top.push(&format!("Title: {title_name}"));
        top.push_wrapped(step);
        top.push("");
        top.push("Staged transfer: archive updates commit once.");

        bottom.push("Sync in Progress");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push("B : Cancel (leaves save untouched)");
    }

    /// Render the piece and byte progress modal during a Library download or CIA install.
    fn render_install_progress(
        &self,
        top: &mut Builder,
        bottom: &mut Builder,
        app_id: &str,
        source_label: &str,
        progress: &Progress,
    ) {
        let phase_str = match progress.phase {
            Phase::Downloading => "Downloading",
            Phase::Installing => "Installing",
        };
        top.push(&format!("{phase_str} Game"));
        top.push(&"=".repeat(TOP_COLS));
        top.push(&format!("Game: {app_id}"));
        top.push(&format!("Source: {source_label}"));
        top.push(&format!("Phase: {phase_str}"));
        top.push(&format!(
            "Progress: piece {} of {}",
            progress.piece, progress.pieces
        ));
        top.push(&format!(
            "Bytes: {} / {} ({} / {})",
            progress.bytes_done,
            progress.bytes_total,
            format_bytes(progress.bytes_done),
            format_bytes(progress.bytes_total)
        ));

        bottom.push("Install in Progress");
        bottom.push(&"=".repeat(BOTTOM_COLS));
        bottom.push(&format!("Phase: {phase_str}"));
        bottom.push(&format!("piece {} of {}", progress.piece, progress.pieces));
        bottom.push("B : Cancel (verified pieces kept)");
    }

    /// Append the latest sanitized notice or error message to whichever screens still have at least 3 rows free.
    fn render_notice_box(&self, top: &mut Builder, bottom: &mut Builder) {
        if let Some(msg) = &self.notice {
            if top.remaining() >= 3 {
                top.push(&"-".repeat(TOP_COLS));
                top.push_wrapped(msg);
            }
            if bottom.remaining() >= 3 {
                bottom.push(&"-".repeat(BOTTOM_COLS));
                bottom.push_wrapped(msg);
            }
        }
    }
}

/// What the screen says when the token file of `cloud`, or a copy beside it, cannot be read.
fn unreadable_token_notice(cloud: &str) -> String {
    format!(
        "{cloud} token file on SD card is unreadable. Sign in again, \
         or press X in Settings to delete it."
    )
}

/// Recompute `CloudsSettings` enabled flags and primary cloud from which SD token files actually
/// exist. Nextcloud is recorded only when it is the only one ([`App::mixed_clouds`]).
fn reconcile_clouds_with_tokens(
    preferred_primary: ConsoleCloud,
    dropbox_on: bool,
    drive_on: bool,
    nextcloud_on: bool,
) -> CloudsSettings {
    match (dropbox_on, drive_on) {
        (true, true) if preferred_primary == ConsoleCloud::GoogleDrive => {
            CloudsSettings::both(ConsoleCloud::GoogleDrive)
        }
        (true, true) => CloudsSettings::both(ConsoleCloud::Dropbox),
        (true, false) => CloudsSettings::single(ConsoleCloud::Dropbox),
        (false, true) => CloudsSettings::single(ConsoleCloud::GoogleDrive),
        (false, false) if nextcloud_on => CloudsSettings::single(ConsoleCloud::Nextcloud),
        (false, false) => CloudsSettings {
            format: sync::CLOUDS_FORMAT,
            primary: ConsoleCloud::Dropbox,
            dropbox: false,
            gdrive: false,
            nextcloud: false,
        },
    }
}

/// Sum plain-file byte lengths inside `dir` to report already-staged `.part` and piece bytes for Resume.
fn staged_bytes_on_card(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Fixed-grid screen text accumulator enforcing `max_cols` width and `max_lines` height.
struct Builder {
    max_cols: usize,
    max_lines: usize,
    lines: Vec<String>,
}

impl Builder {
    /// Create an empty screen builder bounded to `max_cols` columns by `max_lines` rows.
    fn new(max_cols: usize, max_lines: usize) -> Self {
        Self {
            max_cols,
            max_lines,
            lines: Vec::with_capacity(max_lines),
        }
    }

    /// Number of unused rows still available on this screen.
    fn remaining(&self) -> usize {
        self.max_lines.saturating_sub(self.lines.len())
    }

    /// Append one sanitized line truncated with `..` at `max_cols`, ignoring extra lines once full.
    fn push(&mut self, text: &str) {
        if self.lines.len() >= self.max_lines {
            return;
        }
        self.lines.push(fit_line(text, self.max_cols));
    }

    /// Word-wrap `text` to `max_cols` and append as many wrapped rows as still fit on screen.
    fn push_wrapped(&mut self, text: &str) {
        for line in wrap_text(text, self.max_cols) {
            if self.lines.len() >= self.max_lines {
                break;
            }
            self.lines.push(line);
        }
    }

    /// Finalize the accumulated lines into a bounds-checked `ScreenText`.
    fn finish(mut self) -> ScreenText {
        self.lines.truncate(self.max_lines);
        for line in &mut self.lines {
            if line.chars().count() > self.max_cols {
                *line = fit_line(line, self.max_cols);
            }
        }
        ScreenText { lines: self.lines }
    }
}

/// Replace ASCII/Unicode control characters with spaces so raw strings cannot inject terminal escapes.
fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Sanitize `text` to a single line and truncate with a trailing `..` if wider than `max_cols`.
fn fit_line(text: &str, max_cols: usize) -> String {
    let clean = sanitize_single_line(text);
    let count = clean.chars().count();
    if count <= max_cols {
        return clean;
    }
    if max_cols <= 2 {
        return clean.chars().take(max_cols).collect();
    }
    let mut out: String = clean.chars().take(max_cols - 2).collect();
    out.push_str("..");
    out
}

/// Sanitize and word-wrap `text` into lines of at most `max_cols` characters, splitting oversized tokens.
fn wrap_text(text: &str, max_cols: usize) -> Vec<String> {
    let clean = sanitize_single_line(text);
    if clean.is_empty() || max_cols == 0 {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut current = String::new();

    for word in clean.split_whitespace() {
        let word_len = word.chars().count();
        let cur_len = current.chars().count();

        if cur_len == 0 {
            if word_len <= max_cols {
                current.push_str(word);
            } else {
                chunk_long_word(word, max_cols, &mut out, &mut current);
            }
        } else if cur_len + 1 + word_len <= max_cols {
            current.push(' ');
            current.push_str(word);
        } else {
            out.push(std::mem::take(&mut current));
            if word_len <= max_cols {
                current.push_str(word);
            } else {
                chunk_long_word(word, max_cols, &mut out, &mut current);
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Slice a single whitespace-free token longer than `max_cols` into full-width rows plus any trailing remainder in `current`.
fn chunk_long_word(word: &str, max_cols: usize, out: &mut Vec<String>, current: &mut String) {
    let mut buf = String::new();
    for ch in word.chars() {
        buf.push(ch);
        if buf.chars().count() == max_cols {
            out.push(std::mem::take(&mut buf));
        }
    }
    *current = buf;
}

/// Format an optional RFC 3339 timestamp as `YYYY-MM-DD HH:MM` (or `"never"` when `None`).
fn short_stamp(rfc3339: Option<&str>) -> String {
    match rfc3339 {
        Some(s) if s.len() >= 16 => s[..16].replace('T', " "),
        Some(s) => s.to_string(),
        None => "never".into(),
    }
}

/// One hash over a save set's paths and file hashes.
fn content_hash(set: &SaveSet) -> String {
    let mut text = String::new();
    for file in &set.files {
        text.push_str(&file.path);
        text.push('\0');
        text.push_str(&file.sha256);
        text.push('\n');
    }
    hash_bytes(text.as_bytes())
}

/// Read and SHA-256 hash a title's save and extdata archives into a `SaveSet`. It carries no file
/// times: only the contents are compared.
fn local_save_set(
    console: &dyn Console,
    title_id: u64,
    extdata_ids: &[u64],
) -> Result<SaveSet, sync::SyncError> {
    let set_files = collect_title_set(console, title_id, extdata_ids)?;
    let files = set_files
        .into_iter()
        .map(|f| FileEntry {
            path: f.path,
            size: f.data.len() as u64,
            mtime: 0,
            sha256: hash_bytes(&f.data),
        })
        .collect();
    Ok(SaveSet { files })
}

/// Read `game_id`'s remote `ServerView` from `primary`, falling back to the secondary cloud if `primary` is unreachable.
fn read_clouds_server_view(
    open: &OpenClouds,
    primary: ConsoleCloud,
    layout: &Layout,
    game_id: &str,
) -> (ServerView, Option<String>) {
    if let Some(pair) = open.both().and_then(|(dbx, drv)| primary.pair(dbx, drv)) {
        let first = read_server_view(pair.primary, layout, game_id);
        if first.0 != ServerView::Unreachable {
            return first;
        }
        return read_server_view(pair.secondary, layout, game_id);
    }
    match open.single() {
        Some(remote) => read_server_view(remote, layout, game_id),
        None => (ServerView::Unreachable, None),
    }
}

/// Fetch and parse `<root>/<game_id>/state.json` from `remote` into a `ServerView` and last-writer device name.
fn read_server_view(
    remote: &dyn Remote,
    layout: &Layout,
    game_id: &str,
) -> (ServerView, Option<String>) {
    let path = layout.state_path(game_id);
    match remote.get(&path) {
        Ok((bytes, _)) => match std::str::from_utf8(&bytes)
            .ok()
            .and_then(|t| ServerState::from_json(t).ok())
        {
            Some(state) => {
                let device = state.device.clone();
                let files = transfer::without_reserved(&state.save_set());
                (
                    ServerView::At {
                        revision: state.revision,
                        entry: state.entry,
                        files,
                    },
                    Some(device),
                )
            }
            None => (ServerView::Unreachable, None),
        },
        Err(Error::NotFound(_)) => (ServerView::Empty, None),
        Err(_) => (ServerView::Unreachable, None),
    }
}

/// User-facing notice shown after pressing `B` to cancel an in-flight push or pull.
fn cancelled_sync_message(kind: SyncKind) -> String {
    match kind {
        SyncKind::Push => "Push cancelled.".into(),
        SyncKind::Pull => "Pull cancelled. Console save unchanged.".into(),
    }
}

/// True when `res` failed with the internal `CANCEL_SENTINEL` raised by `CancellableRemote` or `PreCommitCancelArchive`.
fn is_cancelled_error<T>(res: &save_relay::Result<T>) -> bool {
    match res {
        Err(Error::Io(msg)) => msg.contains(CANCEL_SENTINEL),
        _ => false,
    }
}

/// [`safe_error_message`] for the Nextcloud sign-in, where the address can be wrong too.
fn nextcloud_signin_message(err: &Error) -> String {
    match err {
        Error::AuthFailed => "Nextcloud refused the user name or app password.".into(),
        Error::NotFound(_) => "No files found there: check the address and user name.".into(),
        Error::Server(_) => "That address did not answer as Nextcloud does.".into(),
        Error::Unreachable(_) if crate::http::is_tls_refusal(err) => {
            "Certificate refused: the server's identity cannot be verified.".into()
        }
        other => safe_error_message(other),
    }
}

/// Maps `save_relay::Error` to fixed user-facing text so raw HTTP error bodies, tokens, codes, or
/// save bytes are never echoed onto the screen or error notice.
fn safe_error_message(err: &Error) -> String {
    match err {
        Error::NotSetUp => "Not signed in yet. Open Settings to sign in.".into(),
        Error::AuthFailed => "Sign-in was rejected. Open Settings to sign in again.".into(),
        Error::ReauthNeeded(svc) => {
            format!("Sign-in expired for {svc}. Open Settings to sign in again.")
        }
        Error::SignInFailed(_) => "Sign-in failed or expired. Start sign-in again.".into(),
        Error::Credentials(_) | Error::TokenNotStored(_) => {
            "Could not read or write the token file on the SD card.".into()
        }
        Error::Unreachable(_) => "Offline: could not reach cloud (check Wi-Fi).".into(),
        Error::RateLimited { .. } => "Cloud service is busy. Try again shortly.".into(),
        Error::AccountFull(svc) => format!("{svc} storage is full."),
        Error::Changed | Error::ChangedRepair(_) | Error::MissingDriveClaim { .. } => {
            "Cloud save changed while syncing. Try again.".into()
        }
        Error::StateInvalid(_) | Error::ManifestInvalid(_) => {
            "Sync metadata is invalid or unreadable.".into()
        }
        Error::TooLarge(_) => "Save archive exceeds the transfer size limit.".into(),
        Error::StorageFull(_) => "Not enough free space on the SD card.".into(),
        Error::Busy(_) => "Another sync is already using this title.".into(),
        Error::Usage(msg) => fit_line(msg, 96),
        Error::Io(_) => "SD card or save archive error; nothing was committed.".into(),
        Error::Server(_) => "Cloud service returned an error. Try again later.".into(),
        _ => "Operation could not complete. Try again.".into(),
    }
}

type ProgressObserver<'b> = &'b mut dyn FnMut(&Screens) -> StepControl;

/// Wraps a [`Remote`] so pressing `B` (`StepControl::Cancel`) aborts between remote calls during
/// staging, before any console save archive is touched.
struct CancellableRemote<'a, 'b> {
    inner: &'a dyn Remote,
    stop: &'a AtomicBool,
    screens: &'a Screens,
    observer: &'a std::cell::RefCell<ProgressObserver<'b>>,
}

impl CancellableRemote<'_, '_> {
    /// Poll the UI progress observer and abort with `CANCEL_SENTINEL` if `B` was pressed.
    fn check(&self) -> save_relay::Result<()> {
        if !self.stop.load(Ordering::Relaxed) {
            let mut obs = self.observer.borrow_mut();
            if (**obs)(self.screens) == StepControl::Cancel {
                self.stop.store(true, Ordering::Relaxed);
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            return Err(Error::Io(CANCEL_SENTINEL.into()));
        }
        Ok(())
    }
}

impl Remote for CancellableRemote<'_, '_> {
    /// Check for `B` cancellation, then list remote directory `dir`.
    fn list(&self, dir: &str) -> save_relay::Result<Vec<RemoteEntry>> {
        self.check()?;
        self.inner.list(dir)
    }

    /// Check for `B` cancellation, then fetch `path` into memory.
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        self.check()?;
        self.inner.get(path)
    }

    /// Check for `B` cancellation, then stream `path` into `out` (up to `max` bytes).
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> save_relay::Result<String> {
        self.check()?;
        self.inner.get_to(path, out, max)
    }

    /// Check for `B` cancellation, then upload `bytes` to `path` under precondition `pre`.
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        self.check()?;
        self.inner.put(path, bytes, pre)
    }

    /// Check for `B` cancellation, then stream `len` bytes from `source` to `path` under `pre`.
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> save_relay::Result<String> {
        self.check()?;
        self.inner.put_file(path, source, len, pre)
    }

    /// Check for `B` cancellation, then create remote folder `dir`.
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.check()?;
        self.inner.mkcol(dir)
    }

    /// Check for `B` cancellation, then copy `from` to `to` on the remote service.
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.check()?;
        self.inner.copy(from, to)
    }

    /// Check for `B` cancellation, then move `from` to `to` on the remote service.
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.check()?;
        self.inner.move_to(from, to)
    }

    /// Check for `B` cancellation, then delete `path` on the remote service.
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.check()?;
        self.inner.delete(path)
    }

    /// Forward `needs_rev_marker` to the wrapped `Remote`.
    fn needs_rev_marker(&self) -> bool {
        self.inner.needs_rev_marker()
    }
}

/// Wraps a [`SaveArchive`] so if `stop` was set right after the network transfer finished, any
/// archive write/delete refuses before `commit()`, triggering `sync.rs`'s full snapshot rollback.
struct PreCommitCancelArchive<'a> {
    inner: &'a dyn SaveArchive,
    stop: &'a AtomicBool,
}

impl SaveArchive for PreCommitCancelArchive<'_> {
    /// Forward file enumeration to the underlying console archive.
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        self.inner.list_files()
    }

    /// Forward file reads (used for pre-pull snapshot backup) to the underlying console archive.
    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        self.inner.read_file(rel)
    }

    /// Refuse archive writes with `CANCEL_SENTINEL` once `stop` is set so `sync.rs` rolls back cleanly before commit.
    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCEL_SENTINEL));
        }
        self.inner.write_file(rel, data)
    }

    /// Refuse archive deletions with `CANCEL_SENTINEL` once `stop` is set so `sync.rs` rolls back cleanly before commit.
    fn delete_file(&self, rel: &str) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCEL_SENTINEL));
        }
        self.inner.delete_file(rel)
    }

    /// Commit staged archive mutations through FSUSER `ControlArchive` once all writes succeed.
    fn commit(&self) -> io::Result<()> {
        self.inner.commit()
    }
}
