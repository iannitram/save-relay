//! The one error type. Every variant has a stable `code()`, which is the `error.code` of the
//! `--json` envelope (docs/code-map.md, API shape). The `Result` alias below returns it.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The command line was wrong.
    Usage(String),
    /// A manifest failed to parse or validate.
    ManifestInvalid(String),
    /// A game id with no `--manifest` and no remembered manifest on this machine.
    GameUnknown(String),
    /// `save-relay setup` has not been run on this machine.
    NotSetUp,
    /// The Nextcloud server refused the user name or app password (HTTP 401/403).
    AuthFailed,
    /// The server could not be reached (DNS, connect, TLS, timeout).
    Unreachable(String),
    /// The server answered, but not as its API should (unexpected status or body).
    Server(String),
    /// An answer (or a file to send whole) is longer than the bound save-relay sets for it
    /// (K5): a backend read past its size limit, or a body too large to hold in memory. The
    /// string names what and the limit, never a response body. Code `server_error`, class
    /// `fatal`: running again meets the same size.
    TooLarge(String),
    /// The service is busy (HTTP 429, or any 5xx that names a wait): retry later. Carries the
    /// seconds its `Retry-After` header asked for, when it sent one, so a caller that waits
    /// can wait at least that long. Code `server_error`, class `retryable`.
    RateLimited {
        message: String,
        retry_after_secs: Option<u64>,
    },
    /// A state file (the server's `state.json` or a last-synced record) is unreadable.
    StateInvalid(String),
    /// The server's state changed between read and write (HTTP 412): another machine pushed.
    Changed,
    /// A refused write is associated with a stranded Nextcloud revision claim.
    ChangedRepair(String),
    /// Drive refused creation of the state-named claim (409), then confirmed it was absent (404).
    /// This is evidence for an explicit, local-only recovery flow; it is still a failed CAS.
    MissingDriveClaim {
        path: String,
        file_id: String,
        version: u64,
        claim: String,
    },
    /// `restore` named a history entry that does not exist.
    NoSuchEntry(String),
    /// A remote path does not exist.
    NotFound(String),
    /// The system credential store failed or holds no password for this server.
    Credentials(String),
    /// Google Drive or Dropbox refused the stored sign-in (the refresh token expired or was
    /// withdrawn): sign in again with `save-relay setup`. The string is the service's label.
    ReauthNeeded(String),
    /// Google Drive or Dropbox issued a new refresh token (rotation) and the credential store
    /// could not keep it. The command stops before the new token is used any further, so it is
    /// never silently lost; the string says why the store refused (never the token). Code
    /// `token_not_stored`, exit 4, class `fatal`: fix the credential store and run the command
    /// again; if the service has already withdrawn the old token, sign in again.
    TokenNotStored(String),
    /// A sign-in in the browser during `setup` did not finish: refused, timed out, or the
    /// answer did not match the request.
    SignInFailed(String),
    /// A wrapped game has no clear saves folder (M13): no entry for its Steam app id in the
    /// ludusavi data, an entry with no save paths for this OS, or more than one folder that
    /// could be it. Never guessed. The string says which, and what was looked at.
    SaveLocationUnclear(String),
    /// No Steam installation was found (`steam`); the string names the folders looked at.
    SteamNotFound(String),
    /// `install-wrap` found Steam running: Steam rewrites `localconfig.vdf` when it quits, so
    /// the change would be lost. save-relay never closes Steam itself.
    SteamRunning,
    /// `answer` named a game with no pending choice on this machine (`pending`).
    NoPendingChoice(String),
    /// The app's prompt screen is gone (`session::Prompt::gone`), so the launch ended with
    /// nothing synced. Only the C interface raises it. Code `cancelled`, class `retryable`.
    Cancelled,
    /// A local file operation failed.
    Io(String),
    /// Game files (docs/assets.md): the service ignored or mangled a byte range, so the file
    /// cannot be fetched in resumable chunks.
    RangeUnsupported(String),
    /// Game files: the finished file's size on the service differs from the manifest's, so it
    /// is not the file the manifest describes. Class `fatal`: running again reads the same
    /// answer. (A changed revision is `RemoteRevised`, same code, class `retryable`.)
    RemoteChanged(String),
    /// Game files: another revision answered between chunks. The partial copy is already
    /// discarded, so a plain retry restarts that file and succeeds: class `retryable`. Same
    /// code as `RemoteChanged`; a host that retries keys on the class, not the code.
    RemoteRevised(String),
    /// Game files: the finished file's size or SHA-256 differs from the manifest. Never installed.
    IntegrityFailed(String),
    /// Game files: a file in the destination is not ours or is not what the manifest says;
    /// it is never overwritten.
    DestinationConflict(String),
    /// Game files: the device has too little free space for what is still to fetch (checked
    /// before a file is fetched), or a write failed because the volume is full. The checkpoint
    /// stays. Class `fatal`: running again fails the same way until space is freed.
    StorageFull(String),
    /// The account on the service is full, and the service said so on an upload (Dropbox
    /// `insufficient_space`, Drive `storageQuotaExceeded`). The string is the service's label.
    /// Nothing was written; class `fatal` until space is freed there. A WebDAV 507 has the
    /// same code and text, but stays the `Server("PUT <path>: 507")` its locked tests pin
    /// (`webdav_full`).
    AccountFull(String),
    /// Game files or save sync: another download holds this destination, or another sync holds
    /// this game.
    Busy(String),
    /// Game files: the manifest or a file it lists is not on the service (yet). The owner may
    /// still be uploading it.
    NotYetUploaded(String),
    /// Game files: the manifest is for another build or runtime ABI than the host accepts, so
    /// the game could not run here. Raised right after the manifest is read, before any range
    /// request. The message names the expected values and the manifest's own, never the remote
    /// URL or credentials. Class `fatal`: the same files stay incompatible until another build
    /// is uploaded.
    IncompatibleGameFiles(String),
    /// Game files: the service's content host failed three requests in a row while the same
    /// service's API host answered, so the network blocks that one host (a school or work
    /// Wi-Fi). Carries the host name only, never a URL. Class `fatal`: retrying on this network
    /// fails the same way; the player needs another network.
    DownloadHostBlocked(String),
    /// The home-network hub (#433, feature `hub`): a peer outside the home network, or a hub
    /// protocol failure. The string never carries a key or a file's bytes. Code `hub`, exit 1,
    /// class `fatal`.
    Hub(String),
    /// The home-network hub's pairing ended without a paired device, for a reason a screen
    /// names (`PairFailure`). Nothing was recorded on either side. Code `hub`, exit 1; class
    /// `retryable` when the hub was busy with another device, else `fatal`.
    Pairing(PairFailure),
}

/// Why a hub pairing attempt ended without a peer, so a screen can pick its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairFailure {
    /// The codes on the two screens differed, a person pressed Not mine, or the exchange was
    /// tampered with.
    Mismatch,
    /// Both Accepts did not come within the wait (two minutes).
    TimedOut,
    /// The hub already shows another device's digits.
    Busy,
    /// Pairing is not open on the hub: turned off, used up or expired.
    Closed,
    /// The other side speaks another version of the exchange.
    Update,
    /// This side stopped the attempt (Back) before it finished.
    Cancelled,
}

impl PairFailure {
    /// The sentence a screen can show.
    pub fn message(self) -> &'static str {
        match self {
            PairFailure::Mismatch => "the codes did not match, or pairing was turned down",
            PairFailure::TimedOut => "pairing timed out: start pairing again",
            PairFailure::Busy => "the hub is pairing another device: try again in a moment",
            PairFailure::Closed => "pairing is not open on the hub: turn the hub on again",
            PairFailure::Update => {
                "Update this device to pair: the hub and this device use different pairing versions"
            }
            PairFailure::Cancelled => "pairing was cancelled",
        }
    }
}

/// What a caller should do about a failure (the `class` of a game-files error):
/// try again later, wait for the owner's upload, sign in again, or stop and show the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Retryable,
    NotYetUploaded,
    ReauthNeeded,
    Fatal,
}

impl Class {
    pub fn key(self) -> &'static str {
        match self {
            Class::Retryable => "retryable",
            Class::NotYetUploaded => "not_yet_uploaded",
            Class::ReauthNeeded => "reauth_needed",
            Class::Fatal => "fatal",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// The stable code for `--json` output. Launchers match on these; never rename one.
    pub fn code(&self) -> &'static str {
        match self {
            Error::Usage(_) => "usage",
            Error::ManifestInvalid(_) => "manifest_invalid",
            Error::GameUnknown(_) => "game_unknown",
            Error::NotSetUp => "not_set_up",
            Error::AuthFailed => "auth_failed",
            Error::Unreachable(_) => "server_unreachable",
            Error::Server(message) if webdav_full(message) => "account_full",
            Error::Server(_) | Error::RateLimited { .. } | Error::TooLarge(_) => "server_error",
            Error::StateInvalid(_) => "state_invalid",
            Error::Changed | Error::ChangedRepair(_) | Error::MissingDriveClaim { .. } => {
                "changed_on_server"
            }
            Error::NoSuchEntry(_) => "no_such_entry",
            Error::NotFound(_) => "not_found",
            Error::Credentials(_) => "credentials",
            Error::ReauthNeeded(_) => "reauth_needed",
            Error::TokenNotStored(_) => "token_not_stored",
            Error::SignInFailed(_) => "sign_in_failed",
            Error::SaveLocationUnclear(_) => "save_location_unclear",
            Error::SteamNotFound(_) => "steam_not_found",
            Error::SteamRunning => "steam_running",
            Error::NoPendingChoice(_) => "no_pending_choice",
            Error::Cancelled => "cancelled",
            Error::Io(_) => "io",
            Error::RangeUnsupported(_) => "range_unsupported",
            Error::RemoteChanged(_) => "remote_changed",
            Error::RemoteRevised(_) => "remote_changed",
            Error::IntegrityFailed(_) => "integrity_failed",
            Error::DestinationConflict(_) => "destination_conflict",
            Error::StorageFull(_) => "storage_full",
            Error::AccountFull(_) => "account_full",
            Error::Busy(_) => "busy",
            Error::NotYetUploaded(_) => "not_yet_uploaded",
            Error::IncompatibleGameFiles(_) => "incompatible_game_files",
            Error::DownloadHostBlocked(_) => "download_host_blocked",
            Error::Hub(_) | Error::Pairing(_) => "hub",
        }
    }

    /// How a caller should treat this failure. A dropped connection, a busy service
    /// (429 or 5xx) and a held destination are `Retryable`; any other service
    /// answer (a 4xx the service will repeat) is `Fatal`.
    pub fn class(&self) -> Class {
        match self {
            Error::Unreachable(_)
            | Error::Busy(_)
            | Error::Cancelled
            | Error::RemoteRevised(_)
            | Error::RateLimited { .. }
            | Error::Pairing(PairFailure::Busy) => Class::Retryable,
            Error::Server(message) if retryable_status(message) => Class::Retryable,
            Error::NotYetUploaded(_) => Class::NotYetUploaded,
            Error::ReauthNeeded(_) | Error::AuthFailed | Error::NotSetUp => Class::ReauthNeeded,
            _ => Class::Fatal,
        }
    }
}

/// The prefixes a `Server` message puts its HTTP status after (`"dropbox 503"`,
/// `"dropbox-link 503"`, `"drive: HTTP 429 (rate limited)"`, `"webdav 500"`,
/// `"token endpoint: 502"`). Only a status right after one of these counts: digits elsewhere
/// (a path or a name such as `track500.pak`) never make an error retryable.
const STATUS_PREFIXES: [&str; 7] = [
    "dropbox ",
    "dropbox-link ",
    "drive: HTTP ",
    "webdav ",
    "token endpoint: ",
    "device endpoint: ",
    "answer ",
];

/// The status a message carries right after a known prefix: the leading run of ASCII digits
/// after the prefix, which counts only when that run is exactly three digits and parses.
pub fn http_status(message: &str) -> Option<u16> {
    STATUS_PREFIXES
        .iter()
        .find_map(|prefix| message.strip_prefix(prefix))
        .and_then(|rest| {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            (digits == 3)
                .then(|| rest[..3].parse::<u16>().ok())
                .flatten()
        })
}

/// The status at the very end of a `"<METHOD> <path>: <status>"` message, the shape `WebDav`
/// reports an unexpected status in. Nothing follows the status, so digits in the path never count.
fn webdav_status(message: &str) -> Option<u16> {
    const METHODS: [&str; 7] = ["PROPFIND", "GET", "PUT", "MKCOL", "COPY", "MOVE", "DELETE"];
    let (method, _) = message.split_once(' ')?;
    let (_, status) = message.rsplit_once(": ")?;
    (METHODS.contains(&method) && status.len() == 3 && status.bytes().all(|b| b.is_ascii_digit()))
        .then(|| status.parse().ok())
        .flatten()
}

/// `Server("dropbox 503")`- and `Server("PROPFIND <path>: 503")`-style messages: true for 429
/// and 5xx, except a full WebDAV account, which stays full until space is freed.
fn retryable_status(message: &str) -> bool {
    !webdav_full(message)
        && http_status(message)
            .or_else(|| webdav_status(message))
            .is_some_and(|status| status == 429 || (500..=599).contains(&status))
}

/// A WebDAV write the server refused with 507 Insufficient Storage: the account's quota (or
/// the server's disk) is full. `WebDav` reports every unexpected status of a write as
/// `Server("<METHOD> <path>: <status>")`, and its tests lock that shape, so the full account is
/// recognised here, by the method at the start and the status at the very end (a path can
/// hold anything in between, but nothing follows the status).
fn webdav_full(message: &str) -> bool {
    ["PUT ", "MKCOL ", "COPY ", "MOVE "]
        .iter()
        .any(|method| message.starts_with(method))
        && message.ends_with(": 507")
}

fn account_full_text(service: &str) -> String {
    format!(
        "the {service} account is full: free some space there (or get more), then run this again"
    )
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage(m) => write!(f, "{m}"),
            Error::ManifestInvalid(m) => write!(f, "manifest: {m}"),
            Error::GameUnknown(g) => write!(
                f,
                "no manifest known for game '{g}' on this machine: pass --manifest <file>"
            ),
            Error::NotSetUp => write!(f, "this machine is not set up: run `save-relay setup`"),
            Error::AuthFailed => write!(f, "the server refused the user name or app password"),
            Error::Unreachable(m) => write!(f, "the server is unreachable: {m}"),
            Error::Server(m) if webdav_full(m) => write!(f, "{}", account_full_text("Nextcloud")),
            Error::Server(m) | Error::RateLimited { message: m, .. } => {
                write!(f, "server error: {m}")
            }
            Error::TooLarge(m) => write!(f, "too large: {m}"),
            Error::StateInvalid(m) => write!(f, "state file: {m}"),
            Error::ChangedRepair(message) => write!(f, "{message}"),
            Error::MissingDriveClaim { path, .. } => write!(
                f,
                "Google Drive refused a state write because its named claim is missing ({path}); no state was written. Stop sync on every other device, then inspect with `save-relay repair`."
            ),
            Error::Changed => write!(
                f,
                "another machine changed the saves on the server meanwhile"
            ),
            Error::NoSuchEntry(e) => write!(f, "no history entry '{e}'"),
            Error::NotFound(p) => write!(f, "not found on the server: {p}"),
            Error::Credentials(m) => write!(f, "credential store: {m}"),
            Error::ReauthNeeded(s) => write!(
                f,
                "the sign-in to {s} has expired or was withdrawn: run `save-relay setup` again"
            ),
            Error::TokenNotStored(m) => write!(
                f,
                "the service issued a new sign-in token, but the credential store could not keep it ({m}): fix the credential store and try again; if it still fails, run `save-relay setup` again"
            ),
            Error::SignInFailed(m) => write!(f, "sign-in failed: {m}"),
            Error::SaveLocationUnclear(m) => write!(
                f,
                "no clear saves folder: {m}; write a manifest for this game and pass --manifest"
            ),
            Error::SteamNotFound(m) => write!(
                f,
                "Steam was not found ({m}): set SAVE_RELAY_STEAM_DIR to its folder"
            ),
            Error::SteamRunning => write!(
                f,
                "Steam is running: quit Steam, then run install-wrap again"
            ),
            Error::NoPendingChoice(g) => write!(f, "no choice is waiting for game '{g}'"),
            Error::Cancelled => write!(f, "the launch was cancelled: nothing was synced"),
            Error::Io(m) => write!(f, "{m}"),
            Error::RangeUnsupported(m) => write!(f, "the service does not serve byte ranges: {m}"),
            Error::RemoteChanged(m) => write!(f, "the file changed on the server meanwhile: {m}"),
            Error::RemoteRevised(m) => {
                write!(f, "the file was replaced on the server meanwhile: {m}")
            }
            Error::IntegrityFailed(m) => {
                write!(f, "the downloaded file is not what the manifest lists: {m}")
            }
            Error::DestinationConflict(m) => write!(f, "{m}"),
            Error::StorageFull(m) => write!(f, "{m}"),
            Error::AccountFull(s) => write!(f, "{}", account_full_text(s)),
            Error::Busy(m) => write!(f, "{m}"),
            Error::NotYetUploaded(m) => write!(f, "not on the server yet: {m}"),
            Error::IncompatibleGameFiles(m) => write!(f, "{m}"),
            Error::DownloadHostBlocked(host) => write!(
                f,
                "this network blocks the download host, though the service itself answers (try another network): {host}"
            ),
            Error::Hub(m) => write!(f, "{m}"),
            Error::Pairing(failure) => write!(f, "{}", failure.message()),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e.to_string())
    }
}

#[cfg(test)]
mod class_tests {
    use super::*;

    #[test]
    fn an_incompatible_game_files_error_is_fatal() {
        let error = Error::IncompatibleGameFiles("another build".into());
        assert_eq!(error.code(), "incompatible_game_files");
        assert_eq!(error.class(), Class::Fatal);
    }

    #[test]
    fn only_a_status_after_a_known_prefix_is_retryable() {
        for message in [
            "dropbox 429",
            "dropbox 503: busy",
            "dropbox-link 429",
            "dropbox-link 503",
            "drive: HTTP 500",
            "drive: HTTP 429 (rate limited)",
            "webdav 502",
            "token endpoint: 503",
            "answer 500 to a byte range",
            "PROPFIND game-files: 429",
            "PROPFIND game-files: 503",
            "GET save-relay/a: 404/state.json: 502",
        ] {
            assert_eq!(
                Error::Server(message.into()).class(),
                Class::Retryable,
                "{message}"
            );
        }
        // A full WebDAV account is fatal, and has its own code and text.
        let full = Error::Server("PUT save-relay/game/state.json: 507".into());
        assert_eq!((full.code(), full.class()), ("account_full", Class::Fatal));
        assert!(full.to_string().contains("Nextcloud account is full"));
        for message in [
            "PUT disc: 507/state.json: 404",
            "GET save-relay/x: 507",
            "PUT f: 5070",
            "webdav 507",
        ] {
            assert_eq!(
                Error::Server(message.into()).code(),
                "server_error",
                "{message}"
            );
        }
        for message in [
            "drive: more than one item is named '500.bin' on the way to game-files/x/files/500.bin; remove or rename the extra one",
            "drive: no version for game-files/x500/files/disc 503.bin",
            "drive: HTTP 403 for track 429/a.bin",
            "webdav 404 for game-files/x/files/500.bin",
            "dropbox 409: path/500",
            "GET game-files/x/503.bin: 404",
            "PROPFIND game-files/a: 503/android: 200",
            "PROPFIND game-files: 5030",
            "PUT f: no ETag after PROPFIND",
            "OTHER game-files: 503",
            "dropbox 5000",
            "link redirect refused",
        ] {
            assert_eq!(
                Error::Server(message.into()).class(),
                Class::Fatal,
                "{message}"
            );
        }
    }
}
