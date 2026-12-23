//! The launcher contract: the `--json` envelope, each command's `data`, and exit codes.
//! The full shape, with examples, is `docs/code-map.md` § API shape. Field names and codes here
//! are a public contract: add fields, never rename or remove one.
//!
//! ```text
//! {"ok":true,"command":"pull","data":{...}}
//! {"ok":false,"command":"pull","error":{"code":"server_error","message":"..."}}
//! ```

use crate::card::Card;
use crate::error::Error;
use crate::pending::{Answer, ChoiceKind, PendingChoice};
use crate::plan::Decision;
use crate::transfer::Counts;
use serde::{Deserialize, Serialize};

/// One side of a sync: who made the saves and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Side {
    pub device: String,
    /// RFC 3339 UTC. For the local side: the newest save file's modification time.
    pub time: String,
    /// The server revision; `null` for local saves never pushed.
    pub revision: Option<u64>,
}

/// What `pull` or `push` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Already in sync.
    Noop,
    /// Same files on both sides; only the local record was updated.
    Adopted,
    /// The server's saves were downloaded.
    Pulled,
    /// The local saves were uploaded as a new revision.
    Pushed,
    /// `pull` with the server unreachable: start the game with local saves.
    Offline,
    /// `push` with the server unreachable: the saves stay local and go up next time.
    Deferred,
    /// Both sides changed: nothing was touched; ask the player, then call again with `--resolve`.
    Conflict,
    /// `pull`: another machine has the game open (its open-elsewhere mark, M11); nothing was
    /// touched. Ask the player: Wait (poll `status` until `held` is `null`), or Play anyway
    /// (`pull --anyway`). Exit code 6.
    Held,
}

/// Who has a game open, from its open-elsewhere mark (`presence::Mark`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// The other machine.
    pub device: String,
    /// RFC 3339 UTC: when its `pull` ran.
    pub since: String,
}

/// `data` of `pull` and `push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncData {
    pub game: String,
    pub action: Action,
    /// The server revision the local saves now match; `null` when offline, deferred or in conflict.
    pub revision: Option<u64>,
    /// The server's current saves; `null` when unreachable or empty.
    pub server: Option<Side>,
    /// The local saves before the command; `null` when there are none.
    pub local: Option<Side>,
    /// The history entry that keeps the side not chosen in a `--resolve`; `null` otherwise.
    pub backup: Option<String>,
    pub counts: Counts,
    /// One line for a person, e.g. "Pulled revision 7 from steam-deck (2026-10-31T19:51:00Z)."
    pub message: String,
}

/// `data` of `pull` and `push` as the CLI prints it: `SyncData`'s fields, flattened, plus the
/// open-elsewhere mark and the two sides' save cards. These are siblings, not fields of
/// `SyncData` and `Side`, so the struct literals in #9's locked tests stay valid; in JSON they
/// are plain fields of `data` (`"held"`, `"server_card"`, `"local_card"`, each `null` when none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    #[serde(flatten)]
    pub sync: SyncData,
    /// `Action::Held`: who has the game open. `null` otherwise.
    #[serde(default)]
    pub held: Option<Held>,
    /// The card of the server's current entry; `null` when it has none (M14).
    #[serde(default)]
    pub server_card: Option<Card>,
    /// The card the local saves would carry (their place and picture from the sidecar);
    /// `null` when there are no local saves.
    #[serde(default)]
    pub local_card: Option<Card>,
    /// The folder holding the local files this pull replaced, as they were (K6:
    /// `<data>/save-relay/safety/<game>/<UTC stamp>/`); `null` when nothing was replaced.
    #[serde(default)]
    pub safety_copy: Option<String>,
}

/// `data` of `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusData {
    pub game: String,
    /// The service this machine was set up with: "nextcloud", "gdrive", "dropbox" (M6).
    pub service: String,
    pub reachable: bool,
    /// What `pull` would do now.
    pub would: Decision,
    pub server: Option<Side>,
    pub local: Option<Side>,
    /// The revision this machine last synced; `null` when never.
    pub last_synced_revision: Option<u64>,
    /// Local files differ from the last sync (or exist with no sync yet).
    pub local_changed: bool,
    pub message: String,
    /// Another machine's open-elsewhere mark, `null` when none (or this machine's own). A
    /// launcher that chose Wait polls `status` until this is `null` (M11).
    #[serde(default)]
    pub held: Option<Held>,
    /// A choice waiting for an answer on this machine (`wrap`, M12), `null` when none.
    #[serde(default)]
    pub pending: Option<PendingChoice>,
    /// A push or checkpoint on this machine began and has not yet left the saves in step with
    /// the server (the process ended mid-push, the network went, a conflict): the next `pull`
    /// sends them first, or asks (#365).
    #[serde(default)]
    pub push_waiting: bool,
    /// A checkpoint could not write this machine's open-elsewhere mark back (the write failed,
    /// or the server was unreachable), so a later `remark` or checkpoint writes it (#490).
    #[serde(default)]
    pub mark_waiting: bool,
}

/// One game's verdict in `mirror status` (X9): the game id and what `mirror::compare` gives
/// (`empty`, `in_sync`, `seed`, `fast_forward`, `diverged`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorGameVerdict {
    pub game: String,
    pub verdict: String,
}

/// `data` of `mirror status` (X9, `src/cli/mirror.rs`): the two clouds' service keys
/// (`primary`, `secondary`), each game this machine knows and the verdict `mirror::compare`
/// gives, and the games whose second cloud is behind (`pending`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorStatus {
    pub primary: String,
    pub secondary: String,
    pub games: Vec<MirrorGameVerdict>,
    pub pending: Vec<String>,
}

/// What `remark` did with this machine's open-elsewhere mark (#504).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemarkOutcome {
    /// The mark-waiting flag was not set: nothing to do, and no server was touched.
    NothingToDo,
    /// This machine's mark is on the server.
    Kept,
    /// Another machine's mark is there; it was left alone.
    Elsewhere,
    /// Another machine pushed a newer revision; nothing was written.
    MovedOn,
}

/// `data` of `remark`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemarkData {
    pub outcome: RemarkOutcome,
}

/// One row of `history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The entry name, which `restore` takes.
    pub entry: String,
    pub device: String,
    /// RFC 3339 UTC.
    pub time: String,
    /// It holds the server's current revision.
    pub current: bool,
    /// The entry's save card; `null` for entries pushed before cards (M14).
    #[serde(default)]
    pub card: Option<Card>,
}

/// `data` of `history`: newest first, at most `retention::KEEP` plus any conflict backups not
/// yet dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryData {
    pub game: String,
    pub current: Option<String>,
    pub entries: Vec<HistoryEntry>,
}

/// `data` of `repair`: revision claims inspected and any safe releases made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairData {
    pub game: String,
    pub revision: u64,
    pub markers: Vec<RepairMarker>,
    /// Drive state-claim recovery result, when supported by the backend.
    #[serde(default)]
    pub claim_recovery: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairMarker {
    pub revision: u64,
    pub entry: Option<String>,
    /// `releasable` (the named entry is missing or incomplete), `releasable_set_aside` (the named
    /// entry is complete: repair would move it aside first), `released`, `set_aside` (moved aside,
    /// then released), `kept_later` (above the next revision), `unreadable` (its body is not an
    /// entry name), or `skipped_state_moved` (`state.json` changed, so nothing was touched).
    pub status: String,
    /// Where a complete entry was moved to (`set_aside`), else `None`.
    pub set_aside: Option<String>,
}

/// `data` of `restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreData {
    pub game: String,
    /// The entry restored from.
    pub entry: String,
    /// The new server revision, a copy of `entry`.
    pub revision: u64,
    /// The new entry holding that copy.
    pub new_entry: String,
    /// Where unsynced local changes were kept first; `null` when there were none.
    pub backup: Option<String>,
    pub counts: Counts,
    pub message: String,
    /// The folder holding the local files this restore replaced, as they were (K6:
    /// `<data>/save-relay/safety/<game>/<UTC stamp>/`); `null` when nothing was replaced.
    #[serde(default)]
    pub safety_copy: Option<String>,
}

/// `data` of `setup`. Never the password or a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupData {
    /// "nextcloud", "gdrive", "dropbox".
    pub service: String,
    /// The Nextcloud address; for Google Drive and Dropbox the service key again.
    pub server: String,
    /// The Nextcloud user; for Google Drive and Dropbox the account's e-mail address.
    pub user: String,
    pub device: String,
    pub root: String,
    /// `CredentialStore::kind` of the store the password or refresh token went into.
    pub credential_store: String,
}

/// `data` of `setup --no-browser` (Google Drive, Dropbox): the sign-in to finish on any
/// device, then `setup --service <s> --finish`. A launcher shows `url` and `code` (as text or
/// a QR code); nothing is set up yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInPrompt {
    pub service: String,
    /// The page to open.
    pub url: String,
    /// Google: the code to type on that page. Dropbox: `null` (Dropbox shows a code to type
    /// back into `setup --finish` instead).
    pub code: Option<String>,
    /// RFC 3339 UTC; after it, start again.
    pub expires_at: String,
    pub message: String,
}

/// One row of `where`: a game this machine remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhereGame {
    pub game: String,
    /// The machine that has it open (its mark, this machine's own included); `null` when none.
    pub held: Option<Held>,
    /// The server's current saves; `null` when nothing was pushed yet.
    pub server: Option<Side>,
    /// This machine's safety copies of the files pulls and restores replaced (K6), newest first.
    #[serde(default)]
    pub safety_copies: Vec<String>,
}

/// `data` of `where`: every game this machine remembers, by id. Unreachable is an error (exit 5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhereData {
    pub games: Vec<WhereGame>,
}

/// Where a wrapped game's saves folder came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhichSource {
    /// A manifest of the person's own (always wins).
    Manifest,
    /// The ludusavi-manifest data.
    Ludusavi,
}

/// `data` of `which <appid>`. No clear folder is the error `save_location_unclear` (exit 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhichData {
    pub app_id: u32,
    /// `steam-<appid>`.
    pub game: String,
    /// The game's name in the data or the manifest.
    pub name: String,
    pub saves_dir: String,
    /// The files that count as saves, relative to `saves_dir`.
    pub include: Vec<String>,
    pub source: WhichSource,
    pub message: String,
}

/// The Steam Cloud state shown by `steam-games` and reused by the bulk-wrap command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SteamCloud {
    Yes,
    No,
    Unknown,
}

/// Where save-relay can find this installed game's saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SteamSaves {
    Manifest,
    Ludusavi,
    None,
}

/// One installed game in `steam-games`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamGame {
    pub app_id: u32,
    pub name: String,
    pub steam_cloud: SteamCloud,
    pub saves: SteamSaves,
    pub wrapped: bool,
}

/// `data` of `steam-games`. `unknown` counts listed games with unknown store answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamGamesData {
    pub games: Vec<SteamGame>,
    pub unknown: usize,
}

/// `data` of `launch-option`: Steam's launch option before and after applying Save Relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchOptionData {
    pub app_id: u32,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl SteamGamesData {
    /// The install-wrap selection shared with F75: definitely no Steam Cloud and known saves.
    pub fn no_cloud_with_saves(&self) -> impl Iterator<Item = &SteamGame> {
        self.games
            .iter()
            .filter(|game| game.steam_cloud == SteamCloud::No && game.saves != SteamSaves::None)
    }
}

/// One launch option `install-wrap` changed (or would, with `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallWrapApp {
    pub app_id: u32,
    /// The Steam user whose `localconfig.vdf` holds it.
    pub user_id: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Why an installed Steam game was skipped by `install-wrap --no-steam-cloud`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallWrapSkipReason {
    SteamCloudUnknown,
    NoSavesEntry,
    NoLocalConfig,
}

/// One game not selected by `install-wrap --no-steam-cloud`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallWrapSkipped {
    pub app_id: u32,
    pub name: String,
    pub reason: InstallWrapSkipReason,
}

/// `data` of `install-wrap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallWrapData {
    pub dry_run: bool,
    pub changed: Vec<InstallWrapApp>,
    #[serde(default)]
    pub skipped: Vec<InstallWrapSkipped>,
    /// The backup files written (none with `--dry-run`).
    pub backups: Vec<String>,
    pub message: String,
}

/// `data` of `uninstall`: what it took out of Steam's launch options, which of its own backups it
/// pruned, what `--forget` removed from this machine, and what it left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UninstallData {
    pub dry_run: bool,
    /// False when no Steam folder was found: there was no launch option to take out.
    pub steam_found: bool,
    /// The launch options restored to what they were before save-relay (or that would be).
    pub changed: Vec<InstallWrapApp>,
    /// Steam users without a `localconfig.vdf`.
    #[serde(default)]
    pub skipped: Vec<InstallWrapSkipped>,
    /// The backup files this run wrote before rewriting a `localconfig.vdf` (none with `--dry-run`).
    pub backups_written: Vec<String>,
    /// Older save-relay backups deleted (or that would be).
    pub backups_deleted: Vec<String>,
    /// The newest save-relay backups, kept.
    pub backups_kept: Vec<String>,
    /// True when `--forget` ran: the sign-in and the local state folders are gone.
    pub forgot: bool,
    /// What `--forget` removed (or would): the stored sign-in and the state folders.
    pub removed: Vec<String>,
    /// What this command left in place, one line each.
    pub kept: Vec<String>,
    /// How to remove the Decky plugin in Game Mode.
    pub decky: String,
    pub message: String,
}

/// `data` of `forget`: the game whose local records were removed and the kinds removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetData {
    pub game: String,
    pub removed: Vec<String>,
}

/// `data` of `answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerData {
    pub game: String,
    pub kind: ChoiceKind,
    pub answer: Answer,
    pub message: String,
}

/// `data` of `picture <game> <entry> --out <file>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PictureData {
    /// The file written.
    pub path: String,
    pub bytes: u64,
}

/// `data` of `panel`: printed once, when it is listening.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelData {
    /// `http://127.0.0.1:<port>/?token=<token>`.
    pub url: String,
    pub port: u16,
}

/// `data` of `hub find` (#509): the hubs on the home network that serve one app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFindData {
    pub hubs: Vec<HubFound>,
}

/// One hub `hub find` found (`hub::discover::Found`), for the envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFound {
    /// The hub's free-text name.
    pub hub: String,
    /// The address as a string.
    pub addr: String,
    pub port: u64,
    /// The OS tokens the hub serves (`HostOs::token`, e.g. `["linux","android"]`).
    pub targets: Vec<String>,
}

/// `data` of `hub peers` (#516): the paired devices remembered for one app (names only, never a
/// pairing key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPeersData {
    pub peers: Vec<HubPeerEntry>,
}

/// One paired device in `hub peers` (#516): its name only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPeerEntry {
    pub name: String,
}

/// `data` of `hub forget` (#516): the app and the forgotten peer name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubForgetData {
    pub app_id: String,
    pub forgotten: String,
}

/// One device's fleet record, for `hub report` and `hub fleet` (#530).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDeviceRecord {
    /// The device's paired name.
    pub device: String,
    /// Its OS token (`HostOs::token`).
    pub os: String,
    /// The version of the save-relay that reported.
    pub version: String,
    pub build_id: Option<String>,
    /// When it last synced the app's saves (RFC 3339).
    pub last_sync: Option<String>,
    /// Free space on the device in bytes.
    pub free_bytes: Option<u64>,
}

/// `data` of `hub report` (#530): what was sent, and to which hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubReportData {
    pub app_id: String,
    pub hub: String,
    pub address: String,
    #[serde(flatten)]
    pub record: HubDeviceRecord,
}

/// `data` of `hub fleet` (#530): the last report of each device, on the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubFleetData {
    pub devices: Vec<HubDeviceRecord>,
}

/// `data` of `hub pair`'s interactive challenge line (#520): the six comparison digits to check on
/// the hub screen before answering `y` or `n`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairPromptData {
    pub app_id: String,
    pub hub: String,
    pub address: String,
    pub digits: String,
}

/// `data` of `hub pair` once paired and remembered (#520).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairData {
    pub app_id: String,
    pub hub: String,
    pub address: String,
}

/// `data` of `hub paired` (#529): the chosen paired hub (discovered address first, remembered
/// address second) and the paired device names recorded for this app (names only, never a key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPairedData {
    pub app_id: String,
    pub hub_name: String,
    pub hub_address: String,
    pub peers: Vec<String>,
}

/// `data` of `hub pull` (#524): the pulled app, hub name and address, final state (`"complete"` or
/// `"cancelled"`), optional `build_id`, and file/byte counts (never an absolute local path or key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPullData {
    pub app_id: String,
    pub hub: String,
    pub address: String,
    pub state: String,
    pub build_id: Option<String>,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub downloaded_files: u64,
    pub skipped_files: u64,
    pub bytes_fetched: u64,
}

/// `{"ok":true,"command":<command>,"data":<data>}` on one line, no trailing newline.
pub fn success<T: Serialize>(command: &str, data: &T) -> String {
    #[derive(Serialize)]
    struct SuccessEnvelope<'a, T> {
        ok: bool,
        command: &'a str,
        data: &'a T,
    }

    serde_json::to_string(&SuccessEnvelope {
        ok: true,
        command,
        data,
    })
    .expect("serializing API success envelope should not fail")
}

/// `{"ok":false,"command":<command>,"error":{"code":<error.code()>,"message":<error's Display>}}`
/// on one line, no trailing newline.
pub fn failure(command: &str, error: &Error) -> String {
    failure_line(command, error, false)
}

/// `failure` with `error.class` added (`retryable`, `not_yet_uploaded`, `reauth_needed`,
/// `fatal`), for the game-files commands, whose callers decide whether to retry.
pub fn failure_with_class(command: &str, error: &Error) -> String {
    failure_line(command, error, true)
}

fn failure_line(command: &str, error: &Error, with_class: bool) -> String {
    #[derive(Serialize)]
    struct FailureEnvelope<'a> {
        ok: bool,
        command: &'a str,
        error: ErrorDetail,
    }

    #[derive(Serialize)]
    struct ErrorDetail {
        code: &'static str,
        message: String,
        /// Only on the game-files commands (`failure_with_class`): `retryable`,
        /// `not_yet_uploaded`, `reauth_needed` or `fatal` (`Error::class`).
        #[serde(skip_serializing_if = "Option::is_none")]
        class: Option<&'static str>,
    }

    serde_json::to_string(&FailureEnvelope {
        ok: false,
        command,
        error: ErrorDetail {
            code: error.code(),
            message: error.to_string(),
            class: with_class.then(|| error.class().key()),
        },
    })
    .expect("serializing API failure envelope should not fail")
}

/// The exit code of a command that succeeded: 3 for `Action::Conflict`, 6 for `Action::Held`,
/// else 0.
pub fn exit_code_for(action: Action) -> i32 {
    match action {
        Action::Conflict => 3,
        Action::Held => 6,
        _ => 0,
    }
}

/// The exit code of a failed command:
/// 2 `usage`, `manifest_invalid`, `game_unknown`, `no_such_entry`, `save_location_unclear`,
/// `steam_not_found`, `steam_running`, `no_pending_choice`;
/// 4 `not_set_up`, `auth_failed`, `credentials`, `reauth_needed`, `sign_in_failed`,
/// `token_not_stored`;
/// 5 `server_unreachable`, `server_error`, `state_invalid`, `changed_on_server`, `not_found`,
/// `range_unsupported`, `remote_changed`, `not_yet_uploaded`, `download_host_blocked`,
/// `account_full`;
/// 1 anything else (`io`, `integrity_failed`, `destination_conflict`, `storage_full`, `busy`,
/// `incompatible_game_files`, `hub`).
pub fn exit_code(error: &Error) -> i32 {
    match error {
        Error::Usage(_)
        | Error::ManifestInvalid(_)
        | Error::GameUnknown(_)
        | Error::NoSuchEntry(_)
        | Error::SaveLocationUnclear(_)
        | Error::SteamNotFound(_)
        | Error::SteamRunning
        | Error::NoPendingChoice(_) => 2,
        Error::NotSetUp
        | Error::AuthFailed
        | Error::Credentials(_)
        | Error::ReauthNeeded(_)
        | Error::SignInFailed(_)
        | Error::TokenNotStored(_) => 4,
        Error::Unreachable(_)
        | Error::Server(_)
        | Error::TooLarge(_)
        | Error::RateLimited { .. }
        | Error::RangeUnsupported(_)
        | Error::RemoteChanged(_)
        | Error::RemoteRevised(_)
        | Error::NotYetUploaded(_)
        | Error::DownloadHostBlocked(_)
        | Error::StateInvalid(_)
        | Error::Changed
        | Error::ChangedRepair(_)
        | Error::MissingDriveClaim { .. }
        | Error::AccountFull(_)
        | Error::NotFound(_) => 5,
        Error::Io(_)
        | Error::StorageFull(_)
        | Error::IntegrityFailed(_)
        | Error::DestinationConflict(_)
        | Error::IncompatibleGameFiles(_)
        | Error::Busy(_)
        | Error::Cancelled
        | Error::Hub(_)
        | Error::Pairing(_) => 1,
    }
}
