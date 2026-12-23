//! This machine's own files, under `platform::AppDirs`:
//!
//! ```text
//! <config>/save-relay/config.json        Config: service (in `server`), user, root, device;
//!                                        never a password or token
//! <config>/save-relay/mirror.json        MirrorConfig: the second cloud's service and user;
//!                                        never a password or token
//! <config>/save-relay/settings.json      SessionSettings: device-local prompt preferences
//!                                        (`ask_off` for first-start "Not now" and sync-off)
//! <data>/save-relay/last/<game>.json     state::LastSynced: what this machine last synced
//! <data>/save-relay/games/<game>.json    GameRecord: the manifest and saves folder last used
//! <data>/save-relay/session/<game>.json  Session: when this machine's last `pull` ran (M14 playtime)
//! <data>/save-relay/pending/<game>.json  pending::PendingChoice: a choice `wrap` waits on (M12)
//! <data>/save-relay/waiting/<game>       a live `wrap` wait, so a late answer can resolve itself
//! <data>/save-relay/mark-waiting/<game>.json  MarkWaiting: a mark a checkpoint could not write back (#490)
//! <data>/save-relay/ludusavi/            the ludusavi data cache (`ludusavi::Cache`, M13)
//! <data>/save-relay/steam/cloud.json     Steam Cloud answers (`steam::cloud::Cache`, F73)
//! ```
//!
//! Every write goes to a temp file of its own in the same folder first and is renamed over the
//! file, so a crash never leaves half a record and two writes of one file never share a temp file.
//!
//! The 3DS console's SD card (FAT32 through devkitPro/libctru) is different, and
//! [`card_rules_apply`] there: see [`rename_replacing`] and `write_bytes_on_the_card`.

use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::pending::PendingChoice;
use crate::platform::AppDirs;
use crate::state::LastSynced;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The config format this build reads and writes.
pub const FORMAT: u32 = 1;

fn default_format() -> u32 {
    FORMAT
}

/// `<config>/save-relay/settings.json`: device-local session preferences that outlive
/// `config.json` (so "Not now" is remembered before save sync is set up and after "Turn off
/// save sync" removes `config.json`). Every field uses `#[serde(default)]` so older or partial
/// files still load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSettings {
    #[serde(default = "default_format")]
    pub format: u32,
    /// True once the player chose "Not now" on the first-start offer or turned save sync off:
    /// do not ask to set up save sync again on start.
    #[serde(default)]
    pub ask_off: bool,
}

impl Default for SessionSettings {
    fn default() -> Self {
        SessionSettings {
            format: FORMAT,
            ask_off: false,
        }
    }
}

/// Local evidence from one Drive guarded write that observed the exact 409 then 404 sequence.
/// It is scoped to a game path and Drive file identity, and is never synced to another device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveClaimEvidence {
    pub format: u32,
    pub state_path: String,
    pub file_id: String,
    pub version: u64,
    pub claim: String,
}

/// Written by `save-relay setup`. Holds no password or token: those are in the credential
/// store (M6). The chosen service is `service::Service::from_server(&config.server)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub format: u32,
    /// The Nextcloud address as given to setup, e.g. `https://cloud.example.org`; or the
    /// service key `gdrive` or `dropbox` for those services.
    pub server: String,
    /// The Nextcloud user; for Google Drive and Dropbox the account's e-mail address as the
    /// service reports it (the refresh token is filed under `service::token_account`).
    pub user: String,
    /// The folder under the user's files that holds every game (`layout::Layout::new`).
    pub root: String,
    /// This machine's name in history entries (`layout::device_slug` form).
    pub device: String,
}

/// `<config>/mirror.json`: the second cloud. No secret in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorConfig {
    pub format: u32,
    /// The service key `gdrive` or `dropbox` (`service::Service::from_server`).
    pub server: String,
    /// The account's e-mail address as the service reports it (the refresh token is filed under
    /// `service::token_account`).
    pub user: String,
}

/// A game seen on this machine, so later commands can name it by id alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRecord {
    pub manifest: Manifest,
    /// The resolved saves folder last used, including a folder found from ludusavi data.
    pub saves_dir: Option<PathBuf>,
}

/// `session/<game>.json`: when this machine's `pull` ran, so the push can give the card a
/// playtime (`card::playtime`). Written by `pull`, cleared by `push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub format: u32,
    pub game: String,
    /// Seconds since the Unix epoch.
    pub started: u64,
}

/// `game-files.json`: the game-file sign-in kept when save sync is turned off ("Turn off save
/// sync"), so prepared game files still install. Holds no password or token: the secret sits in
/// the credential store under `service::game_files_account`. `client_kind` is `Some("device")`
/// when a Google Drive sign-in used the device client, else `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameFilesSetup {
    pub server: String,
    pub user: String,
    pub client_kind: Option<String>,
}

/// `push-waiting/<game>.json` (#365): a push or checkpoint began and has not yet left the saves
/// in step with the server. Written before the push sends a byte, removed by the next sync that
/// leaves the saves in step, so a push cut short (the process ended, the network went, a
/// conflict) is known at the next start. Its existence is the flag; `since` is for people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushWaiting {
    pub format: u32,
    pub game: String,
    /// Seconds since the Unix epoch: when the push that is waiting began.
    pub since: u64,
}

/// `mark-waiting/<game>.json` (#490): a checkpoint could not write this machine's
/// open-elsewhere mark back (the write failed, or the server was unreachable), so a later
/// `sync::remark` or checkpoint writes it. Its existence is the flag; `since` is for people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkWaiting {
    pub format: u32,
    pub game: String,
    /// Seconds since the Unix epoch: when the mark that is waiting was due.
    pub since: u64,
}

/// The folder under the data folder where the desktop 3DS commands keep one folder per game
/// and, in it, one per SD card.
pub(crate) const CARD_STATE: &str = "3ds";
/// The name of an SD card's own last-synced record in its folder, while another card of the
/// game is the one last synced.
pub(crate) const CARD_RECORD: &str = "last.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalStore {
    dirs: AppDirs,
}

impl LocalStore {
    /// `None` when no confirmed missing-claim failure was observed on this machine.
    pub fn load_drive_claim_evidence(&self, game: &str) -> Result<Option<DriveClaimEvidence>> {
        let evidence: Option<DriveClaimEvidence> = read_json(
            &self
                .dirs
                .data
                .join("drive-claim-evidence")
                .join(format!("{game}.json")),
        )?;
        match evidence {
            Some(evidence) if evidence.format != FORMAT => Err(Error::StateInvalid(format!(
                "Drive claim evidence format {} is not {FORMAT}",
                evidence.format
            ))),
            other => Ok(other),
        }
    }

    /// Record evidence from a verified Drive 409/404 sequence for a later explicit repair.
    pub fn save_drive_claim_evidence(
        &self,
        game: &str,
        evidence: &DriveClaimEvidence,
    ) -> Result<()> {
        write_json(
            &self
                .dirs
                .data
                .join("drive-claim-evidence")
                .join(format!("{game}.json")),
            evidence,
        )
    }

    /// Remove evidence after a successful explicit repair.
    pub fn clear_drive_claim_evidence(&self, game: &str) -> Result<()> {
        match fs::remove_file(
            self.dirs
                .data
                .join("drive-claim-evidence")
                .join(format!("{game}.json")),
        ) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn new(dirs: AppDirs) -> LocalStore {
        LocalStore { dirs }
    }

    /// The directories this machine store reads and writes under.
    pub fn dirs(&self) -> &AppDirs {
        &self.dirs
    }

    /// `forget <game>`: remove this machine's local records for one game, leaving the server,
    /// save files, account-wide config and credentials, caches and other games alone. Returns the
    /// kind name of each record that existed, in a fixed order; missing entries are not an error.
    /// `card-last` stands for the records filed per SD card by the desktop 3DS commands.
    pub fn forget_game(&self, game: &str) -> Result<Vec<String>> {
        let data = &self.dirs.data;
        let files = [
            ("last", data.join("last").join(format!("{game}.json"))),
            ("game", data.join("games").join(format!("{game}.json"))),
            ("session", data.join("session").join(format!("{game}.json"))),
            ("pending", data.join("pending").join(format!("{game}.json"))),
            ("waiting", data.join("waiting").join(game)),
            (
                "push-waiting",
                data.join("push-waiting").join(format!("{game}.json")),
            ),
            (
                "mark-waiting",
                data.join("mark-waiting").join(format!("{game}.json")),
            ),
            (
                "drive-claim-evidence",
                data.join("drive-claim-evidence")
                    .join(format!("{game}.json")),
            ),
            (
                "manifest",
                data.join("ffi").join(format!("{game}.manifest.json")),
            ),
        ];
        let mut removed = Vec::new();
        for (kind, path) in files {
            match fs::remove_file(&path) {
                Ok(()) => removed.push(kind.to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        // The game's id in the second cloud's pending list: left behind, `retry_pending` would
        // reconcile a game this machine has forgotten.
        if self.mirror_pending()?.iter().any(|id| id == game) {
            self.clear_mirror_pending(game)?;
            removed.push("mirror-pending".to_string());
        }
        // The last-synced records the desktop 3DS commands file per SD card
        // (`cli::threeds::CARD_RECORD`): left behind, a card's next sync would take its record
        // out again and not be a first sync. A card's journal stays: it may still have a
        // cut-short apply to undo.
        let mut card_records = false;
        match fs::read_dir(data.join(CARD_STATE).join(game)) {
            Ok(cards) => {
                for card in cards {
                    match fs::remove_file(card?.path().join(CARD_RECORD)) {
                        Ok(()) => card_records = true,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if card_records {
            removed.push("card-last".to_string());
        }
        let safety = data.join("safety").join(game);
        match fs::remove_dir_all(&safety) {
            Ok(()) => removed.push("safety".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(removed)
    }

    /// `uninstall --forget`: remove this machine's state folders (`AppDirs::config` and
    /// `AppDirs::data`: the config, last-synced records, game records, pending choices, and the
    /// Steam and ludusavi caches) and return the paths that existed, each once. Nothing else is
    /// touched: save files live in the games' own folders, never here. With `dry_run` nothing is
    /// removed and the same paths come back.
    pub fn forget_state(&self, dry_run: bool) -> Result<Vec<PathBuf>> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for dir in [&self.dirs.config, &self.dirs.data] {
            if !folders.contains(dir) {
                folders.push(dir.clone());
            }
        }
        let mut removed = Vec::new();
        for dir in folders {
            if !dir.is_dir() {
                continue;
            }
            if !dry_run {
                match fs::remove_dir_all(&dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            removed.push(dir);
        }
        Ok(removed)
    }

    /// `None` when there is no config file yet. Unreadable JSON is `Error::StateInvalid`.
    pub fn load_config(&self) -> Result<Option<Config>> {
        read_json(&self.dirs.config.join("config.json"))
    }

    /// Creates the folder as needed.
    pub fn save_config(&self, config: &Config) -> Result<()> {
        write_json(&self.dirs.config.join("config.json"), config)
    }

    /// Remove configuration after credentials have been deleted. Missing configuration is fine.
    pub fn clear_config(&self) -> Result<()> {
        match fs::remove_file(self.dirs.config.join("config.json")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// `None` when there is no second cloud recorded yet. Unreadable JSON, or a format this
    /// build does not read, is `Error::StateInvalid`.
    pub fn load_mirror(&self) -> Result<Option<MirrorConfig>> {
        let mirror: Option<MirrorConfig> = read_json(&self.dirs.config.join("mirror.json"))?;
        match mirror {
            Some(mirror) if mirror.format != FORMAT => Err(Error::StateInvalid(format!(
                "mirror format {} is not {FORMAT}",
                mirror.format
            ))),
            other => Ok(other),
        }
    }

    /// Creates the folder as needed. Writes only `mirror.json`; `config.json` is not touched.
    pub fn save_mirror(&self, mirror: &MirrorConfig) -> Result<()> {
        write_json(&self.dirs.config.join("mirror.json"), mirror)
    }

    /// Remove the second cloud's record after its credentials have been deleted. Missing is fine.
    pub fn clear_mirror(&self) -> Result<()> {
        match fs::remove_file(self.dirs.config.join("mirror.json")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn session_settings_path(&self) -> PathBuf {
        self.dirs.config.join("settings.json")
    }

    /// Device-local session settings (`<config>/save-relay/settings.json`). A missing file
    /// returns the defaults (`ask_off: false`); unreadable JSON or an unknown format is
    /// `Error::StateInvalid` and the file is left untouched.
    pub fn load_session_settings(&self) -> Result<SessionSettings> {
        let settings: Option<SessionSettings> = read_json(&self.session_settings_path())?;
        match settings {
            Some(settings) if settings.format != FORMAT => Err(Error::StateInvalid(format!(
                "session settings format {} is not {FORMAT}",
                settings.format
            ))),
            Some(settings) => Ok(settings),
            None => Ok(SessionSettings::default()),
        }
    }

    /// Write device-local session settings atomically to `<config>/save-relay/settings.json`.
    pub fn save_session_settings(&self, settings: &SessionSettings) -> Result<()> {
        write_json(&self.session_settings_path(), settings)
    }

    /// Whether the player already opted out of the first-start save-sync offer ("Not now" or
    /// "Turn off save sync"). A missing or unreadable settings file answers `false`.
    pub fn ask_off(&self) -> bool {
        self.load_session_settings()
            .is_ok_and(|settings| settings.ask_off)
    }

    /// Set `ask_off` in `<config>/save-relay/settings.json`. An unreadable file is left as it is
    /// and returns `Error::StateInvalid`.
    pub fn set_ask_off(&self, off: bool) -> Result<()> {
        let mut settings = self.load_session_settings()?;
        settings.ask_off = off;
        self.save_session_settings(&settings)
    }

    /// Remember that the player chose "Not now" (or turned save sync off) so the first-start
    /// offer is not shown again.
    pub fn remember_not_now(&self) -> Result<()> {
        self.set_ask_off(true)
    }

    /// `None` when save sync was never turned off on this machine. A record that does not read
    /// is `Error::StateInvalid`.
    pub fn load_game_files_setup(&self) -> Result<Option<GameFilesSetup>> {
        read_json(&self.dirs.data.join("game-files.json"))
    }

    /// Kept by "turn off save sync": the game-file sign-in that outlives the sync setup.
    pub fn save_game_files_setup(&self, setup: &GameFilesSetup) -> Result<()> {
        write_json(&self.dirs.data.join("game-files.json"), setup)
    }

    /// Remove the game-files record; none there is fine.
    pub fn clear_game_files_setup(&self) -> Result<()> {
        match fs::remove_file(self.dirs.data.join("game-files.json")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Lower every push-waiting flag (`push-waiting/<game>.json`); none there is fine. Turning
    /// sync off drops a push an older setup left waiting, so the next sign-in starts with a pull.
    pub fn clear_all_push_waiting(&self) -> Result<()> {
        clear_folder_files(&self.dirs.data.join("push-waiting"))
    }

    /// Lower every mark-waiting flag (`mark-waiting/<game>.json`); none there is fine. Signing out
    /// or turning sync off drops a mark a checkpoint left waiting (#490).
    pub fn clear_all_mark_waiting(&self) -> Result<()> {
        clear_folder_files(&self.dirs.data.join("mark-waiting"))
    }

    /// Remove every `session/<game>.json`; none there is fine.
    pub fn clear_all_sessions(&self) -> Result<()> {
        clear_folder_files(&self.dirs.data.join("session"))
    }

    /// Remove every `pending/<game>.json`; none there is fine.
    pub fn clear_all_pending(&self) -> Result<()> {
        clear_folder_files(&self.dirs.data.join("pending"))
    }

    /// Remove every `last/<game>.json`; none there is fine. The next sync of each game then
    /// compares its saves with the service as a machine that never synced it. The 3DS console
    /// calls it when it moves to another service, which starts fresh (#398).
    pub fn clear_all_last(&self) -> Result<()> {
        clear_folder_files(&self.dirs.data.join("last"))
    }

    /// `None` when this machine never synced `game`.
    pub fn load_last(&self, game: &str) -> Result<Option<LastSynced>> {
        read_json(&self.dirs.data.join("last").join(format!("{game}.json")))
    }

    /// Saved under `last.game`.
    pub fn save_last(&self, last: &LastSynced) -> Result<()> {
        write_json(
            &self
                .dirs
                .data
                .join("last")
                .join(format!("{}.json", last.game)),
            last,
        )
    }

    /// Forgets `game`'s last-synced record; none is no error.
    pub fn clear_last(&self, game: &str) -> Result<()> {
        let path = self.dirs.data.join("last").join(format!("{game}.json"));
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(Error::Io(format!("{}: {error}", path.display())))
            }
            _ => Ok(()),
        }
    }

    /// `None` when `game` was never seen here.
    pub fn load_game(&self, game: &str) -> Result<Option<GameRecord>> {
        read_json(&self.dirs.data.join("games").join(format!("{game}.json")))
    }

    /// Saved under `record.manifest.id`.
    pub fn save_game(&self, record: &GameRecord) -> Result<()> {
        write_json(
            &self
                .dirs
                .data
                .join("games")
                .join(format!("{}.json", record.manifest.id)),
            record,
        )
    }

    /// `<data>/save-relay/safety/<game>`: the safety copies a pull or restore keeps of the files
    /// it replaces (K6), one folder per command, named by its UTC time (`transfer::Safety`).
    pub fn safety_root(&self, game: &str) -> PathBuf {
        self.dirs.data.join("safety").join(game)
    }

    /// This game's safety copies, newest first. None yet is an empty list.
    pub fn safety_copies(&self, game: &str) -> Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(self.safety_root(game)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut copies: Vec<(u64, u32, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let (stamp, n) = match name.split_once('-') {
                Some((stamp, n)) => (stamp.to_string(), n.parse().unwrap_or(0)),
                None => (name.clone(), 1),
            };
            if let Some(time) = crate::stamp::parse_entry_stamp(&stamp) {
                copies.push((time, n, entry.path()));
            }
        }
        copies.sort_by_key(|(time, n, _)| std::cmp::Reverse((*time, *n)));
        Ok(copies.into_iter().map(|(_, _, path)| path).collect())
    }

    /// Remove all but the newest `keep` safety copies of `game`; best effort.
    pub fn prune_safety(&self, game: &str, keep: usize) {
        if let Ok(copies) = self.safety_copies(game) {
            for old in copies.into_iter().skip(keep) {
                let _ = fs::remove_dir_all(old);
            }
        }
    }

    /// Every game id with a `games/<game>.json`, sorted (`where`, the panel).
    pub fn list_games(&self) -> Result<Vec<String>> {
        let entries = match fs::read_dir(self.dirs.data.join("games")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
                ids.push(id.to_string());
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// `None` when no choice is pending for `game`. Unreadable is `Error::StateInvalid`.
    pub fn load_pending(&self, game: &str) -> Result<Option<PendingChoice>> {
        let path = self.dirs.data.join("pending").join(format!("{game}.json"));
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::StateInvalid(error.to_string())),
        };
        PendingChoice::from_json(&text).map(Some)
    }

    /// Saved under `choice.game`, replacing any earlier one.
    pub fn save_pending(&self, choice: &PendingChoice) -> Result<()> {
        write_json(
            &self
                .dirs
                .data
                .join("pending")
                .join(format!("{}.json", choice.game)),
            choice,
        )
    }

    /// Removes `pending/<game>.json`; none there is fine.
    pub fn clear_pending(&self, game: &str) -> Result<()> {
        match fs::remove_file(self.dirs.data.join("pending").join(format!("{game}.json"))) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Every pending choice on this machine, by game id (the panel's list).
    pub fn list_pending(&self) -> Result<Vec<PendingChoice>> {
        let entries = match fs::read_dir(self.dirs.data.join("pending")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut choices = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let text = fs::read_to_string(path)
                    .map_err(|error| Error::StateInvalid(error.to_string()))?;
                choices.push(PendingChoice::from_json(&text)?);
            }
        }
        choices.sort_by(|a, b| a.game.cmp(&b.game));
        Ok(choices)
    }

    /// Mark that `wrap` is actively waiting for an answer to this game's pending choice.
    pub fn set_waiting(&self, game: &str, waiting: bool) -> Result<()> {
        let path = self.dirs.data.join("waiting").join(game);
        if waiting {
            let parent = path
                .parent()
                .ok_or_else(|| Error::Io("waiting marker has no parent folder".into()))?;
            fs::create_dir_all(parent)?;
            fs::write(path, std::process::id().to_string())?;
            Ok(())
        } else {
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
    }

    /// Whether a live `wrap` is waiting for an answer to this game's pending choice.
    pub fn is_waiting(&self, game: &str) -> Result<bool> {
        let path = self.dirs.data.join("waiting").join(game);
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => {
                let live = metadata
                    .modified()
                    .ok()
                    .and_then(|time| std::time::SystemTime::now().duration_since(time).ok())
                    .is_some_and(|age| age.as_secs() <= 180);
                if !live {
                    self.set_waiting(game, false)?;
                }
                Ok(live)
            }
            Ok(_) => Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// `None` when no `pull` ran since the last push. A session of another format is
    /// `Error::StateInvalid`.
    pub fn load_session(&self, game: &str) -> Result<Option<Session>> {
        let session: Option<Session> =
            read_json(&self.dirs.data.join("session").join(format!("{game}.json")))?;
        match session {
            Some(session) if session.format != FORMAT => Err(Error::StateInvalid(format!(
                "session format {} is not {FORMAT}",
                session.format
            ))),
            other => Ok(other),
        }
    }

    /// Saved under `session.game`.
    pub fn save_session(&self, session: &Session) -> Result<()> {
        write_json(
            &self
                .dirs
                .data
                .join("session")
                .join(format!("{}.json", session.game)),
            session,
        )
    }

    fn push_waiting_path(&self, game: &str) -> std::path::PathBuf {
        self.dirs
            .data
            .join("push-waiting")
            .join(format!("{game}.json"))
    }

    /// Raises the push-waiting flag of `game` (#365), keeping the `since` of one already raised.
    pub fn mark_push_waiting(&self, game: &str, now: u64) -> Result<()> {
        let path = self.push_waiting_path(game);
        if path.exists() {
            return Ok(());
        }
        write_json(
            &path,
            &PushWaiting {
                format: FORMAT,
                game: game.to_string(),
                since: now,
            },
        )
    }

    /// Whether the push-waiting flag of `game` is up. A flag file that does not read still counts.
    pub fn push_waiting(&self, game: &str) -> bool {
        self.push_waiting_path(game).exists()
    }

    /// Lowers the push-waiting flag of `game`; none there is fine.
    pub fn clear_push_waiting(&self, game: &str) -> Result<()> {
        match fs::remove_file(self.push_waiting_path(game)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn mark_waiting_path(&self, game: &str) -> std::path::PathBuf {
        self.dirs
            .data
            .join("mark-waiting")
            .join(format!("{game}.json"))
    }

    /// Raises the mark-waiting flag of `game` (#490), keeping the `since` of one already raised.
    pub fn mark_mark_waiting(&self, game: &str, now: u64) -> Result<()> {
        let path = self.mark_waiting_path(game);
        if path.exists() {
            return Ok(());
        }
        write_json(
            &path,
            &MarkWaiting {
                format: FORMAT,
                game: game.to_string(),
                since: now,
            },
        )
    }

    /// Whether the mark-waiting flag of `game` is up. A flag file that does not read still counts.
    pub fn mark_waiting(&self, game: &str) -> bool {
        self.mark_waiting_path(game).exists()
    }

    /// Lowers the mark-waiting flag of `game`; none there is fine.
    pub fn clear_mark_waiting(&self, game: &str) -> Result<()> {
        match fs::remove_file(self.mark_waiting_path(game)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Removes `session/<game>.json`; none there is fine.
    pub fn clear_session(&self, game: &str) -> Result<()> {
        match fs::remove_file(self.dirs.data.join("session").join(format!("{game}.json"))) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn mirror_pending_path(&self) -> std::path::PathBuf {
        self.dirs.data.join("mirror-pending.json")
    }

    /// `<data>/mirror-pending.json`: the game ids whose second cloud is behind, in the order they
    /// were marked. No file yet is an empty list; unreadable JSON is `Error::StateInvalid`.
    pub fn mirror_pending(&self) -> Result<Vec<String>> {
        Ok(read_json::<Vec<String>>(&self.mirror_pending_path())?.unwrap_or_default())
    }

    /// Add `game` to the pending list, at most once.
    pub fn mark_mirror_pending(&self, game: &str) -> Result<()> {
        let mut pending = self.mirror_pending()?;
        if pending.iter().any(|id| id == game) {
            return Ok(());
        }
        pending.push(game.to_string());
        write_json(&self.mirror_pending_path(), &pending)
    }

    /// Remove `game` from the pending list; one not there is fine.
    pub fn clear_mirror_pending(&self, game: &str) -> Result<()> {
        let mut pending = self.mirror_pending()?;
        let before = pending.len();
        pending.retain(|id| id != game);
        if pending.len() == before {
            return Ok(());
        }
        write_json(&self.mirror_pending_path(), &pending)
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &std::path::Path) -> Result<Option<T>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::from(error)),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| Error::StateInvalid(error.to_string()))
}

/// Remove every file directly in `dir`; a missing folder is fine. Non-files are left alone.
fn clear_folder_files(dir: &std::path::Path) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

// Atomic write: craft-atomic, https://github.com/iannitram/craft-libs at 72ae8f3640bc605f489a5eb46bcc0f4aa9dc649c
// (MIT OR Apache-2.0, same owner as this repo). It replaces this file's own temp-file, sync and rename code.
/// Writes `value` as pretty JSON to `path` through `craft_atomic`: a temp file beside the target,
/// synced, then renamed over it, with a bounded retry of the rename on Windows sharing violations.
pub(crate) fn write_json<T: Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Io("local file has no parent folder".into()))?;
    fs::create_dir_all(parent)?;
    path.file_name()
        .ok_or_else(|| Error::Io("local file has no name".into()))?;
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|error| Error::StateInvalid(error.to_string()))?;
    text.push('\n');
    write_bytes(path, text.as_bytes()).map_err(Error::from)
}

/// How many times a save whose attribute copy lost a race is tried again against the new original
/// before the copy is skipped. Two writers of one file can replace it between the metadata read
/// that starts a save and the access-ACL copy that finishes it; the next attempt reads the new
/// original's metadata (`write_json: give each write its own temp file`, #147, made the writers
/// independent, so they meet in that window).
const ATTRIBUTE_RACE_RETRIES: usize = 5;

/// The temp files this process has made for the attribute-skipping fallback.
static FALLBACK_TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// [`write_json`]'s write: `attempt` is [`craft_atomic::atomic_write`] in production and a fake in
/// the unit tests. A failure to keep the original's attributes because the original was replaced,
/// removed or had its mode changed while they were being copied is retried against the original as
/// it is now; after [`ATTRIBUTE_RACE_RETRIES`] retries the attributes are skipped so a save that
/// keeps losing that race still lands. Any other attribute error, such as a genuinely unreadable
/// attribute on an unchanged original, is returned at once and never weakened.
///
/// On the 3DS console's card `craft_atomic` is not used ([`write_bytes_on_the_card`]).
fn write_bytes(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if card_rules_apply() {
        return write_bytes_on_the_card(path, bytes);
    }
    write_bytes_with(path, bytes, craft_atomic::atomic_write)
}

#[cfg(not(target_os = "horizon"))]
thread_local! {
    static CARD_RULES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For host tests of the 3DS console app: make this thread meet the rules of the console's card
/// ([`card_rules_apply`]), and answer the earlier setting. While it is on, a rename onto a name
/// that exists is refused, and a file lock or a file time is answered as unsupported, as the
/// console's standard library answers them. Nothing outside tests turns it on.
#[cfg(not(target_os = "horizon"))]
#[doc(hidden)]
pub fn simulate_card_rules(on: bool) -> bool {
    CARD_RULES.with(|cell| cell.replace(on))
}

/// Whether the rules of the 3DS console's card apply: always on the console, and on a host only
/// while a test asks for them. The card has no file modes (`chmod` and `fchmod` fail), a folder
/// cannot be opened to flush it, and it may refuse a rename onto a name that exists. The
/// console's standard library has no file locks and no file times either.
#[doc(hidden)]
pub fn card_rules_apply() -> bool {
    #[cfg(target_os = "horizon")]
    {
        true
    }
    #[cfg(not(target_os = "horizon"))]
    {
        CARD_RULES.with(std::cell::Cell::get)
    }
}

/// The name the old file waits under while [`rename_replacing`] puts the new one in place on the
/// console's card: `.<name>.old` beside it. A power loss can leave it behind, so whoever deletes
/// a secret file deletes this name too.
#[doc(hidden)]
pub fn aside_path(target: &std::path::Path) -> Option<PathBuf> {
    let mut name = std::ffi::OsString::from(".");
    name.push(target.file_name()?);
    name.push(".old");
    Some(target.with_file_name(name))
}

/// Move the finished file at `temp` onto `target`. Off the console this is a plain rename, and
/// the file at `target` is never moved or removed first.
///
/// Under the rules of the console's card the old file is moved to [`aside_path`] first, so the
/// rename never meets a name that exists: libctru answers that refusal itself by deleting the
/// old file and renaming again, and loses it when the second rename fails. The old file is
/// removed once the new one is in place (with any left by an earlier power loss), or put back
/// when the rename fails. Between the two renames `target` is absent, and `temp` and the file
/// set aside hold the new and the old content.
#[doc(hidden)]
pub fn rename_replacing(temp: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    if !card_rules_apply() {
        return fs::rename(temp, target);
    }
    replace_on_the_card(temp, target, rename_on_the_card)
}

/// One rename on the card. On a host under [`simulate_card_rules`] a name that exists is
/// refused, with no error kind a caller could count on: the console's is not known.
fn rename_on_the_card(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    #[cfg(not(target_os = "horizon"))]
    if card_rules_apply() && fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::other(
            "rename over an existing file refused",
        ));
    }
    fs::rename(from, to)
}

/// [`rename_replacing`] on the card, with the rename given so a test can make one fail.
fn replace_on_the_card(
    temp: &std::path::Path,
    target: &std::path::Path,
    mut rename: impl FnMut(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let is_file = |path: &std::path::Path| fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    // With nothing to put in place the old file is not touched.
    if !is_file(temp) {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let aside = aside_path(target);
    let moved = match &aside {
        Some(aside) if is_file(target) => {
            let _ = fs::remove_file(aside);
            rename(target, aside)?;
            true
        }
        _ => false,
    };
    let renamed = rename(temp, target);
    if let Some(aside) = &aside {
        if renamed.is_ok() {
            let _ = fs::remove_file(aside);
        } else if moved {
            let _ = rename(aside, target);
        }
    }
    renamed
}

/// [`write_bytes`] on the 3DS console's card: a temp file in the same folder, flushed where the
/// system can, then [`rename_replacing`]. `craft_atomic` is not used there: it copies the
/// replaced file's mode and flushes the folder, neither of which the card can do, and would
/// report a write as failed with the file already in place. The console runs one copy of the
/// app, so the temp file has one name, and one left by a power loss is written over.
fn write_bytes_on_the_card(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "local file has no name")
    })?);
    temp_name.push(".tmp");
    let temp = path.with_file_name(temp_name);
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        match file.sync_all() {
            Err(error) if error.kind() != std::io::ErrorKind::Unsupported => return Err(error),
            _ => {}
        }
        drop(file);
        rename_replacing(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_bytes_with(
    path: &std::path::Path,
    bytes: &[u8],
    mut attempt: impl FnMut(&std::path::Path, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    for _ in 0..=ATTRIBUTE_RACE_RETRIES {
        match attempt(path, bytes) {
            Ok(()) => return Ok(()),
            Err(error) if attribute_copy_raced(&error) => {}
            Err(error) => return Err(error),
        }
    }
    write_bytes_without_attributes(path, bytes)
}

/// Whether `error` is craft-atomic refusing because the original changed while its extended
/// attributes (on Linux, its POSIX access ACL) were being copied. A changed file has to be retried
/// against the new one instead of reported as an unreadable attribute.
fn attribute_copy_raced(error: &std::io::Error) -> bool {
    let message = error.to_string();
    if !message.contains("the original's extended attributes cannot be kept") {
        return false;
    }
    message.contains("was replaced while saving")
        || message.contains("changed while saving")
        || error.kind() == std::io::ErrorKind::NotFound
}

/// The last resort of [`write_bytes`]: write a temp file of our own in the same folder, flush it,
/// and rename it over `path`, without copying the replaced file's attributes. The original is
/// never truncated or removed before the rename, so a failure leaves it as it was. The temp file
/// name is unique per process, and it is removed when the write fails.
fn write_bytes_without_attributes(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "local file has no parent folder",
        )
    })?;
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "local file has no name")
    })?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        FALLBACK_TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = parent.join(temp_name);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        if let Ok(metadata) = fs::symlink_metadata(path) {
            if metadata.is_file() {
                file.set_permissions(metadata.permissions())?;
            }
        }
        file.sync_all()?;
        drop(file);
        craft_atomic::retry_rename(craft_atomic::RenameRetry::platform(), || {
            fs::rename(&temp, path)
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "save-relay-local-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn race_error(path: &Path) -> std::io::Error {
        std::io::Error::other(format!(
            "cannot save {}: the original's extended attributes cannot be kept ({} was replaced while saving); the original file was not changed",
            path.display(),
            path.display()
        ))
    }

    fn missing_error(path: &Path) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "cannot save {}: the original's extended attributes cannot be kept (No such file or directory (os error 2)); the original file was not changed",
                path.display()
            ),
        )
    }

    fn unreadable_error(path: &Path) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "cannot save {}: the original's extended attributes cannot be kept (Permission denied (os error 13)); the original file was not changed",
                path.display()
            ),
        )
    }

    #[test]
    fn an_attribute_race_is_retried_and_then_skipped() {
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        let mut attempts = 0;
        write_bytes_with(&path, b"new", |path, _| {
            attempts += 1;
            Err(race_error(path))
        })
        .unwrap();
        assert_eq!(attempts, ATTRIBUTE_RACE_RETRIES + 1);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let names: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("record.json")]);
    }

    #[test]
    fn a_successful_retry_stops_without_skipping() {
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        let mut attempts = 0;
        write_bytes_with(&path, b"new", |path, bytes| {
            attempts += 1;
            if attempts == 1 {
                Err(race_error(path))
            } else {
                write_bytes_without_attributes(path, bytes)
            }
        })
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn a_removed_original_counts_as_an_attribute_race() {
        assert!(attribute_copy_raced(&missing_error(Path::new(
            "record.json"
        ))));
    }

    #[test]
    fn an_unreadable_attribute_on_an_unchanged_original_is_not_weakened() {
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        let mut attempts = 0;
        let error = write_bytes_with(&path, b"new", |path, _| {
            attempts += 1;
            Err(unreadable_error(path))
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!path.exists());
    }

    /// Turns the console card's rules on for this thread until dropped.
    struct CardRules(bool);

    impl CardRules {
        fn new() -> Self {
            Self(simulate_card_rules(true))
        }
    }

    impl Drop for CardRules {
        fn drop(&mut self) {
            simulate_card_rules(self.0);
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_record_is_replaced_where_the_card_refuses_a_rename_over_a_file() {
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        let _card = CardRules::new();
        for text in [b"first".as_slice(), b"second", b"third"] {
            write_bytes(&path, text).unwrap();
            assert_eq!(fs::read(&path).unwrap(), text);
        }
        assert_eq!(names(&dir.0), ["record.json"]);
    }

    /// What a power loss can leave behind neither stops the next write nor stays.
    #[test]
    fn a_write_on_the_card_clears_what_an_earlier_one_left() {
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        let aside = dir.0.join(".record.json.old");
        let _card = CardRules::new();
        for present in [true, false] {
            if present {
                fs::write(&path, b"first").unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            fs::write(&aside, b"stale").unwrap();
            fs::write(dir.0.join(".record.json.tmp"), b"half").unwrap();
            write_bytes(&path, b"second").unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"second");
            assert_eq!(
                names(&dir.0),
                ["record.json"],
                "old file present: {present}"
            );
        }
    }

    #[test]
    fn a_refused_second_rename_puts_the_old_file_back_on_the_card() {
        let dir = TempDir::new();
        let path = dir.0.join("state.json");
        let temp = dir.0.join("state.json.tmp");
        fs::write(&path, b"old").unwrap();
        fs::write(&temp, b"new").unwrap();
        let mut renames = 0;
        replace_on_the_card(&temp, &path, |from, to| {
            renames += 1;
            if renames == 2 {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            fs::rename(from, to)
        })
        .unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["state.json", "state.json.tmp"]);
    }

    #[test]
    fn a_missing_temp_file_leaves_the_old_file_alone_on_the_card() {
        let dir = TempDir::new();
        let path = dir.0.join("state.json");
        fs::write(&path, b"old").unwrap();
        let _card = CardRules::new();
        rename_replacing(&dir.0.join("state.json.tmp"), &path).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["state.json"]);
    }

    /// Off the console a failed rename is only reported: the file in the way is never moved
    /// aside or removed.
    #[test]
    fn an_existing_file_is_never_touched_first_off_the_console() {
        let dir = TempDir::new();
        let path = dir.0.join("state.json");
        fs::write(&path, b"old").unwrap();
        assert!(!card_rules_apply());
        rename_replacing(&dir.0.join("state.json.tmp"), &path).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(names(&dir.0), ["state.json"]);
    }

    /// The card has no file modes, so a write there must not copy the replaced file's mode,
    /// which `craft_atomic` does.
    #[cfg(unix)]
    #[test]
    fn a_write_under_the_cards_rules_copies_no_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let path = dir.0.join("record.json");
        fs::write(&path, b"first").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let _card = CardRules::new();
        write_bytes(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_ne!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
    }
}
