//! The `save-relay` command line (SPEC.md M8). Human text by default; `--json` prints exactly
//! one envelope line (`api`) for launchers.
//!
//! ```text
//! save-relay pull    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local] [--json]
//! save-relay push    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local] [--json]
//! save-relay push    <game> --checkpoint [...]   (the game goes on: keep the open-elsewhere mark)
//! save-relay status  <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--json]
//! save-relay remark  <game> [--slot <n>] [--json]   (retry a mark a checkpoint could not write)
//! save-relay forget <game> [--json]                  (remove this machine's local records for one game)
//! save-relay history <game> [--slot <n>] [--json]
//! save-relay restore <game> <entry> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--json]
//! save-relay pull    <game> --anyway [...]       (play past another machine's open-elsewhere mark)
//! save-relay wrap    [--game <id>] [--manifest <file>] [--saves-dir <dir>] [--slot <n>] -- <command>...
//!                    (Steam launch option `save-relay wrap -- %command%`: pull, run, push)
//! save-relay which   <appid> [--json]
//! save-relay install-wrap (<appid>... | --all-known) [--remove] [--dry-run] [--json]
//! save-relay install-wrap --no-steam-cloud [--dry-run] [--json]
//! save-relay answer  <game> keep-server|keep-local|play-anyway|wait [--slot <n>] [--json]
//! save-relay where   [--json]
//! save-relay picture <game> <entry> --out <file> [--slot <n>] [--json]
//! save-relay panel   [--port <n>] [--no-open] [--json]
//! save-relay mirror  status [--json]
//! save-relay mirror  sync [<game>] [--json]
//! save-relay mirror  verify [--root <folder>] [--json]
//! save-relay mirror  copy [--from primary|secondary] [--root <folder>] [--dry-run] [--json]
//! save-relay setup   [--service nextcloud] --server <url> --user <name> [--device <name>] [--root <folder>] [--json]
//!                    (reads the app password from the first line of standard input)
//! save-relay setup   --service gdrive|dropbox [--no-browser | --finish] [--device <name>] [--root <folder>] [--json]
//!                    (signs in through the browser; --finish reads Dropbox's code from standard input)
//! save-relay setup   [--device <name>] [--root <folder>]
//!                    (no --service, --server or --user: asks which service on standard input)
//! save-relay game-files plan     <app-id> --dest <dir> --state <dir> [--legacy-root <root>] [--json]
//! save-relay game-files download <app-id> --dest <dir> --state <dir> [--chunk <bytes>] [--retries <n>] [--legacy-root <root>] [--json]
//! save-relay game-files installed <app-id> --dest <dir> --state <dir> [--verify] [--json]
//! save-relay game-files cleanup  --state <dir> [--json]
//! save-relay game-files manifest <app-id> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>] [--json]
//! save-relay game-files publish  <app-id> <os> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>] [--json]
//! save-relay 3ds pack <file.cia> --title-id <16 hex> --version <n> --out <dir> [--piece-mib <n>] [--install-bytes <n>] [--json]
//!                    (cut a CIA into pieces for the console and write install.json; no sign-in, no setup)
//! save-relay hub publish --app <id> --os <os> --from <dir> [--build-id <id>] [--json]
//! save-relay hub serve --app <id> --name <name> --address <ip:port> [--pair]
//! save-relay hub find --app <id> [--wait-ms <n>] [--os <os>] [--json]
//! save-relay hub pair --app <id> --address <ip:port> --hub <name> [--json]
//! save-relay hub paired --app <id> [--wait-ms <n>] [--json]
//! save-relay hub peers --app <id> [--json]
//! save-relay hub forget --app <id> <name> [--json]
//! save-relay hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir> [--json]
//! save-relay help | --help | -h
//! save-relay version | --version | -V
//! ```

use crate::api::{
    self, Action, AnswerData, HistoryData, InstallWrapData, InstallWrapSkipReason,
    InstallWrapSkipped, LaunchOptionData, SetupData, Side, SignInPrompt, SteamCloud, SteamGame,
    SteamGamesData, SteamSaves, SyncReport, UninstallData, WhereData, WhichData, WhichSource,
};
use crate::clients::{self, Client, ClientSet};
use crate::creds::{self, CredentialStore, Secret};
use crate::error::{Error, Result};
use crate::http::{Request, Response, Transport};
use crate::layout::{self, Layout};
use crate::local::{self, Config, GameFilesSetup, GameRecord, LocalStore, MirrorConfig};
use crate::ludusavi::{self, Facts};
use crate::manifest::Manifest;
use crate::mirror::run;
use crate::oauth::{self, Pending, TokenSource, Tokens};
use crate::pending::{self, Answer};
use crate::platform::{AppDirs, PathVars, Platform};
use crate::remote::{self, Precondition, Remote, RemoteEntry};
use crate::service::{self, Service};
use crate::stamp::{self, Clock};
use crate::steam;
use crate::sync::{self, Game, Resolve, Session};
use crate::webdav;
use crate::webdav::WebDav;
use crate::wrap;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod game_files;
#[cfg(feature = "hub")]
mod hub;
mod mirror;
mod threeds;

pub use game_files::{install_interrupt, request_interrupt, GameFilesCommand, EXIT_CANCELLED};
#[cfg(feature = "hub")]
pub use hub::{answer_waiting, ask_yes_no, HubCommand};
pub use threeds::ThreeDsCommand;

/// The default server folder that holds every game.
pub const DEFAULT_ROOT: &str = "save-relay";

/// A game named on the command line. With `--manifest`, the manifest's id must equal `id`;
/// without it, the manifest remembered on this machine is used (`local::GameRecord`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameArg {
    pub id: String,
    pub manifest: Option<PathBuf>,
    pub saves_dir: Option<PathBuf>,
}

impl GameArg {
    /// The manifest and saves folder this command works on, read without writing anything, so
    /// a refusal comes before any server call or file write. The manifest is `--manifest` (its
    /// id must equal `id`, or `id` without a `-slot-<1..10>` suffix for desktop `--slot`) or the one remembered here (`Error::GameUnknown` when neither). The
    /// folder is `--saves-dir` verbatim; else, for a `saves_from` game, `Error::Usage` naming
    /// `--saves-dir` (never a remembered or guessed folder, #48); else the remembered
    /// `--saves-dir`, else the manifest's template for `platform`.
    /// A `<game>` outside the manifest id rule is `Error::Usage`, before any file is read.
    pub fn load(&self, store: &LocalStore, platform: Platform, vars: &PathVars) -> Result<Game> {
        if crate::manifest::check_id(&self.id).is_err() {
            return Err(Error::Usage(format!(
                "<game> must be 1-64 lowercase letters, digits, or hyphens, not '{}'",
                self.id
            )));
        }
        let base_id = self
            .id
            .rsplit_once("-slot-")
            .filter(|(_, slot)| (1..=10).any(|n| *slot == n.to_string()))
            .map(|(base, _)| base)
            .unwrap_or(&self.id);
        if base_id != self.id && crate::threeds::layout::is_title_game(base_id) {
            return Err(Error::Usage(format!(
                "a 3DS game has no slots: '{base_id}' is one title and one relay game"
            )));
        }
        let record = store.load_game(&self.id)?;
        let mut manifest = match &self.manifest {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| {
                    Error::Io(format!("cannot read manifest {}: {error}", path.display()))
                })?;
                let manifest = Manifest::from_json(&text)?;
                if manifest.id != self.id && manifest.id != base_id {
                    return Err(Error::Usage(format!(
                        "--manifest is for '{}', not '{}'",
                        manifest.id, self.id
                    )));
                }
                manifest
            }
            None => match &record {
                Some(record) => record.manifest.clone(),
                None => return Err(Error::GameUnknown(self.id.clone())),
            },
        };
        manifest.id = self.id.clone();
        // A remembered manifest is not validated when it is read back, so a 3DS game's is
        // checked against the contract here (a `--manifest` one was checked by `from_json`).
        if crate::threeds::layout::is_title_game(&manifest.id) {
            crate::threeds::layout::check_manifest(&manifest)
                .map_err(|refused| Error::ManifestInvalid(refused.0))?;
        }
        let saves_dir = match &self.saves_dir {
            Some(folder) => folder.clone(),
            None if manifest.saves_from.is_some() => {
                return Err(crate::manifest::saves_dir_required(&manifest.id));
            }
            None => match record.and_then(|record| record.saves_dir) {
                Some(folder) => folder,
                None => manifest.saves_dir(platform, vars)?,
            },
        };
        Ok(Game {
            manifest,
            saves_dir,
        })
    }
}

/// How `setup` signs in to Google Drive or Dropbox (`oauth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInStep {
    /// Open the browser here and wait for the loopback redirect (the default outside Game Mode).
    Browser,
    /// `--no-browser`: print the sign-in to finish on any device (`api::SignInPrompt`).
    Code,
    /// `--finish`: complete the sign-in a `--no-browser` run started.
    Finish,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Pull {
        game: GameArg,
        resolve: Option<Resolve>,
    },
    /// `pull --anyway` (M11): a sibling of `Pull`, so #10's struct literals stay valid.
    PullAnyway {
        game: GameArg,
        resolve: Option<Resolve>,
    },
    Push {
        game: GameArg,
        resolve: Option<Resolve>,
    },
    /// `push --checkpoint` (owner ruling 2026-12-05): a sibling of `Push`, so its struct literals
    /// stay valid. The saves go up; the mark and the play session stay (`sync::checkpoint`).
    Checkpoint {
        game: GameArg,
        resolve: Option<Resolve>,
    },
    /// `remark <game>` (#504): a delayed write of this machine's open-elsewhere mark that a
    /// checkpoint could not write back. Only the game id is used (`sync::remark`).
    Remark {
        game: String,
    },
    /// `forget <game>` (#637): remove this machine's local records for one game; the server,
    /// save files, config, credentials and other games are left alone.
    Forget {
        game: String,
    },
    Status {
        game: GameArg,
    },
    GlobalStatus,
    /// X8, X12: `mirror status`, `mirror sync`, `mirror verify` and `mirror copy`.
    MirrorStatus,
    MirrorSync {
        game: Option<String>,
    },
    MirrorVerify {
        root: Option<String>,
    },
    MirrorCopy {
        from: crate::mirror::Which,
        root: Option<String>,
        dry_run: bool,
    },
    SignOut,
    /// `sign-out --mirror`: ends only the second cloud, leaving the primary set up.
    SignOutMirror,
    /// `sync-off`: "Turn off save sync" (M19): the syncing stops and the sync setup is forgotten,
    /// but the game-file sign-in is kept so installs still work. `sign-out` ends both.
    SyncOff,
    History {
        game: String,
    },
    Repair {
        game: String,
        yes: bool,
    },
    Restore {
        game: GameArg,
        entry: String,
    },
    /// Nextcloud: `--server` and `--user` (with or without `--service nextcloud`).
    Setup {
        server: String,
        user: String,
        device: Option<String>,
        root: String,
    },
    /// Google Drive or Dropbox (`--service gdrive|dropbox`), or `service: None` when setup got
    /// none of `--service`, `--server`, `--user`: `run` then asks which service on standard input.
    SetupService {
        service: Option<Service>,
        device: Option<String>,
        root: String,
        step: SignInStep,
    },
    /// `setup --service gdrive|dropbox --mirror`: add or replace the second cloud, leaving the
    /// primary (`config.json`) as it is. Refused when no primary is set up, when the service is
    /// the primary's, or for Nextcloud.
    SetupMirror {
        service: Service,
        device: Option<String>,
        root: String,
        step: SignInStep,
    },
    /// M12: `wrap [--game <id>] [--manifest <file>] [--saves-dir <dir>] [--slot <n>] -- <command>...`.
    /// No `--game` is `steam-<appid>` from the environment (`wrap::game_id`); `command` is
    /// everything after `--` and may not be empty.
    Wrap {
        game: Option<String>,
        manifest: Option<PathBuf>,
        saves_dir: Option<PathBuf>,
        command: Vec<String>,
    },
    /// M13: `which <appid>`.
    Which {
        app_id: u32,
    },
    /// M16 F74: list installed Steam games and their Steam Cloud and saves status.
    SteamGames {
        no_steam_cloud: bool,
        refresh: bool,
    },
    /// M16 F76: compute an app's launch option without reading or writing Steam files.
    LaunchOption {
        app_id: u32,
        remove: bool,
        current: Option<String>,
    },
    /// M12 explicit / `--all-known` selection, or M16 `--no-steam-cloud` selection (mutually
    /// exclusive; the latter may combine with `--dry-run` and `--json`).
    InstallWrap {
        app_ids: Vec<u32>,
        all_known: bool,
        remove: bool,
        dry_run: bool,
        no_steam_cloud: bool,
    },
    /// #383: `uninstall [--forget] [--yes] [--dry-run]`: take save-relay out of every Steam launch
    /// option and prune its own `localconfig.vdf` backups; with `forget`, also remove this
    /// machine's stored sign-in and state folders (asked first unless `yes`).
    Uninstall {
        forget: bool,
        yes: bool,
        dry_run: bool,
    },
    /// M12: `answer <game> <answer>` (`pending::Answer::parse`).
    Answer {
        game: String,
        answer: Answer,
    },
    /// M11: `where`.
    Where,
    /// M14: `picture <game> <entry> --out <file> [--slot <n>]`.
    Picture {
        game: String,
        entry: String,
        out: PathBuf,
    },
    /// M15: `panel [--port <n>] [--no-open]`; `open` is false with `--no-open`. With `--json`
    /// it prints `api::PanelData` as one envelope line once it listens, then serves.
    Panel {
        port: Option<u16>,
        open: bool,
    },
    /// #310, #485, #328: `game-files plan|download|cleanup|manifest|publish`, the installer
    /// engine from the command line.
    GameFiles(GameFilesCommand),
    /// #724: `3ds pack`, cut a CIA into pieces for the console and write `install.json`. A plain
    /// file tool: no sign-in, no setup.
    ThreeDs(ThreeDsCommand),
    /// #500, #509: `hub publish`, offer a prepared folder on this build computer's home-network
    /// hub; `hub find`, list the hubs on the home network that serve one app.
    #[cfg(feature = "hub")]
    Hub(HubCommand),
    Help,
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub command: Command,
    pub json: bool,
}

/// True for `--password` and for `--password=<value>` (both are refused).
fn is_password_flag(arg: &str) -> bool {
    arg == "--password" || arg.starts_with("--password=")
}

/// Parse the arguments after the program name. Flags may come in any order after the command;
/// `--json` anywhere. A flag's value is the next argument (`--flag=value` is not accepted).
/// No arguments is `Command::Help`. Errors are `Error::Usage` with one line saying what is
/// wrong: an unknown command or flag, a missing `<game>` or `<entry>`, an extra positional, a
/// flag given twice or without its value, a `--resolve` other than `keep-server`/`keep-local`,
/// `--manifest`/`--saves-dir`/`--resolve` on a command that does not take them, `setup` without
/// `--server` or `--user`, and `--password` or `--password=<value>` (the message says the
/// password is read from standard input, so it never shows in a process list). `--root`
/// defaults to `DEFAULT_ROOT`.
///
/// `setup` and the service (docs/code-map.md § API shape): `--service nextcloud`, or no
/// `--service` with `--server` or `--user`, is `Command::Setup` (both needed, as above);
/// `--service gdrive|dropbox` is `Command::SetupService` (`--server`/`--user` with it, a
/// `--service` other than the three keys, `--no-browser` or `--finish` without an OAuth
/// service, and `--no-browser` with `--finish` are each `Error::Usage` naming the flag); no
/// `--service`, `--server` or `--user` is `SetupService { service: None, .. }`, except with
/// `--json`, where it is `Error::Usage` naming `--service` (a launcher must say which).
pub fn parse(args: &[String]) -> Result<Args> {
    let first_non_json = args
        .iter()
        .find(|arg| arg.as_str() != "--json")
        .map(String::as_str);

    if first_non_json == Some("launch-option") {
        return parse_launch_option(args);
    }

    if first_non_json == Some("wrap") {
        let dash_pos = args.iter().position(|arg| arg.as_str() == "--");
        let before_dash = match dash_pos {
            Some(idx) => &args[..idx],
            None => args,
        };
        if before_dash.iter().any(|arg| is_password_flag(arg)) {
            return Err(Error::Usage(
                "the password is read from standard input, not from --password".to_string(),
            ));
        }
        let dash_idx = match dash_pos {
            Some(idx) => idx,
            None => return missing("--"),
        };
        let command: Vec<String> = args[dash_idx + 1..].to_vec();
        if command.is_empty() {
            return missing("<command>");
        }
        let json = args[..dash_idx].iter().any(|arg| arg.as_str() == "--json");
        let before: Vec<&str> = args[..dash_idx]
            .iter()
            .filter(|arg| arg.as_str() != "--json")
            .map(String::as_str)
            .collect();
        let flags = split(
            &before[1..],
            &["--game", "--manifest", "--saves-dir", "--slot"],
            &[],
        )?;
        require(&flags.positionals, 0, &[])?;
        if flags.flag("--slot").is_some() && flags.flag("--game").is_none() {
            return Err(Error::Usage("wrap --slot requires --game".into()));
        }
        let game = flags
            .flag("--game")
            .map(|id| selected_game(id, &flags))
            .transpose()?;
        let manifest = flags.flag("--manifest").map(PathBuf::from);
        let saves_dir = flags.flag("--saves-dir").map(PathBuf::from);
        return Ok(Args {
            command: Command::Wrap {
                game,
                manifest,
                saves_dir,
                command,
            },
            json,
        });
    }

    if args.iter().any(|arg| is_password_flag(arg)) {
        return Err(Error::Usage(
            "the password is read from standard input, not from --password".to_string(),
        ));
    }
    let json = args.iter().any(|arg| arg == "--json");
    let args: Vec<&str> = args
        .iter()
        .filter(|arg| arg.as_str() != "--json")
        .map(String::as_str)
        .collect();
    if args.is_empty() {
        return Ok(Args {
            command: Command::Help,
            json,
        });
    }
    let command = match args[0] {
        "help" | "--help" | "-h" => Command::Help,
        "version" | "--version" | "-V" => Command::Version,
        "pull" => {
            let flags = split(
                &args[1..],
                &["--manifest", "--saves-dir", "--resolve", "--slot"],
                &["--anyway"],
            )?;
            require(&flags.positionals, 1, &["<game>"])?;
            let game = game_arg(flags.positionals[0], &flags)?;
            let resolve = resolve(&flags)?;
            if flags.has("--anyway") {
                Command::PullAnyway { game, resolve }
            } else {
                Command::Pull { game, resolve }
            }
        }
        "push" => {
            let flags = split(
                &args[1..],
                &["--manifest", "--saves-dir", "--resolve", "--slot"],
                &["--checkpoint"],
            )?;
            require(&flags.positionals, 1, &["<game>"])?;
            let game = game_arg(flags.positionals[0], &flags)?;
            let resolve = resolve(&flags)?;
            if flags.has("--checkpoint") {
                Command::Checkpoint { game, resolve }
            } else {
                Command::Push { game, resolve }
            }
        }
        "remark" => {
            let flags = split(&args[1..], &["--slot"], &[])?;
            require(&flags.positionals, 1, &["<game>"])?;
            if !is_game_id(flags.positionals[0]) {
                return Err(Error::Usage("invalid <game> id".into()));
            }
            Command::Remark {
                game: selected_game(flags.positionals[0], &flags)?,
            }
        }
        "forget" => {
            let flags = split(&args[1..], &[], &[])?;
            require(&flags.positionals, 1, &["<game>"])?;
            Command::Forget {
                game: flags.positionals[0].to_string(),
            }
        }
        "status" => {
            let flags = split(&args[1..], &["--manifest", "--saves-dir", "--slot"], &[])?;
            if flags.positionals.is_empty() {
                if flags.flag("--manifest").is_some()
                    || flags.flag("--saves-dir").is_some()
                    || flags.flag("--slot").is_some()
                {
                    return Err(Error::Usage("global status takes no game flags".into()));
                }
                Command::GlobalStatus
            } else {
                require(&flags.positionals, 1, &["<game>"])?;
                Command::Status {
                    game: game_arg(flags.positionals[0], &flags)?,
                }
            }
        }
        "mirror" => {
            let sub = match args.get(1) {
                Some(sub) => *sub,
                None => {
                    return Err(Error::Usage(
                        "mirror needs a subcommand: status, sync, verify or copy".into(),
                    ));
                }
            };
            match sub {
                "status" => {
                    let flags = split(&args[2..], &[], &[])?;
                    require(&flags.positionals, 0, &[])?;
                    Command::MirrorStatus
                }
                "sync" => {
                    let flags = split(&args[2..], &[], &[])?;
                    if flags.positionals.len() > 1 {
                        return Err(Error::Usage(format!(
                            "unexpected argument '{}'",
                            flags.positionals[1]
                        )));
                    }
                    let game = match flags.positionals.first() {
                        Some(id) if is_game_id(id) => Some((*id).to_string()),
                        Some(_) => return Err(Error::Usage("invalid <game> id".into())),
                        None => None,
                    };
                    Command::MirrorSync { game }
                }
                "verify" => {
                    let flags = split(&args[2..], &["--root"], &[])?;
                    require(&flags.positionals, 0, &[])?;
                    let root = match flags.flag("--root") {
                        Some(value) => Some(Layout::new(value)?.root().to_string()),
                        None => None,
                    };
                    Command::MirrorVerify { root }
                }
                "copy" => {
                    let flags = split(&args[2..], &["--from", "--root"], &["--dry-run"])?;
                    require(&flags.positionals, 0, &[])?;
                    let from = match flags.flag("--from") {
                        None | Some("primary") => crate::mirror::Which::Primary,
                        Some("secondary") => crate::mirror::Which::Secondary,
                        Some(other) => {
                            return Err(Error::Usage(format!(
                                "unknown --from '{other}': use primary or secondary"
                            )));
                        }
                    };
                    let root = match flags.flag("--root") {
                        Some(value) => Some(Layout::new(value)?.root().to_string()),
                        None => None,
                    };
                    Command::MirrorCopy {
                        from,
                        root,
                        dry_run: flags.has("--dry-run"),
                    }
                }
                other => {
                    return Err(Error::Usage(format!(
                        "unknown mirror subcommand '{other}': use status, sync, verify or copy"
                    )));
                }
            }
        }
        "history" => {
            let flags = split(&args[1..], &["--slot"], &[])?;
            require(&flags.positionals, 1, &["<game>"])?;
            if !is_game_id(flags.positionals[0]) {
                return Err(Error::Usage("invalid <game> id".into()));
            }
            Command::History {
                game: selected_game(flags.positionals[0], &flags)?,
            }
        }
        "repair" => {
            let flags = split(&args[1..], &["--slot"], &["--yes"])?;
            require(&flags.positionals, 1, &["<game>"])?;
            if !is_game_id(flags.positionals[0]) {
                return Err(Error::Usage("invalid <game> id".into()));
            }
            Command::Repair {
                game: selected_game(flags.positionals[0], &flags)?,
                yes: flags.has("--yes"),
            }
        }
        "restore" => {
            let flags = split(&args[1..], &["--manifest", "--saves-dir", "--slot"], &[])?;
            require(&flags.positionals, 2, &["<game>", "<entry>"])?;
            Command::Restore {
                game: game_arg(flags.positionals[0], &flags)?,
                entry: flags.positionals[1].to_string(),
            }
        }
        "sign-out" => {
            let flags = split(&args[1..], &[], &["--mirror"])?;
            require(&flags.positionals, 0, &[])?;
            if flags.has("--mirror") {
                Command::SignOutMirror
            } else {
                Command::SignOut
            }
        }
        "sync-off" => {
            let flags = split(&args[1..], &[], &[])?;
            require(&flags.positionals, 0, &[])?;
            Command::SyncOff
        }
        "setup" => {
            let flags = split(
                &args[1..],
                &[
                    "--service",
                    "--server",
                    "--url",
                    "--user",
                    "--device",
                    "--root",
                ],
                &["--no-browser", "--finish", "--password-stdin", "--mirror"],
            )?;
            if flags.positionals.len() > 1 {
                return Err(Error::Usage("setup takes at most one service".into()));
            }
            if flags.flag("--service").is_some() && !flags.positionals.is_empty() {
                return Err(Error::Usage(
                    "use a service argument or --service, not both".into(),
                ));
            }
            if flags.flag("--server").is_some() && flags.flag("--url").is_some() {
                return Err(Error::Usage("use --server or --url, not both".into()));
            }
            let server = flags.flag("--server").or(flags.flag("--url"));
            let user = flags.flag("--user");
            let device = flags.flag("--device").map(String::from);
            let root = flags.flag("--root").unwrap_or(DEFAULT_ROOT).to_string();
            let no_browser = flags.has("--no-browser")
                || (json
                    && !flags.positionals.is_empty()
                    && !flags.has("--finish")
                    && matches!(flags.positionals[0], "gdrive" | "dropbox"));
            let finish = flags.has("--finish");
            if no_browser && finish {
                return Err(Error::Usage(
                    "--no-browser and --finish cannot be used together".to_string(),
                ));
            }
            let step = if no_browser {
                SignInStep::Code
            } else if finish {
                SignInStep::Finish
            } else {
                SignInStep::Browser
            };
            let service = match flags
                .flag("--service")
                .or(flags.positionals.first().copied())
            {
                Some("nextcloud") => Some(Service::Nextcloud),
                Some("gdrive") => Some(Service::Gdrive),
                Some("dropbox") => Some(Service::Dropbox),
                Some(value) => {
                    return Err(Error::Usage(format!(
                        "unknown service '{value}': use nextcloud, gdrive or dropbox"
                    )));
                }
                None => None,
            };
            if flags.has("--password-stdin") && service != Some(Service::Nextcloud) {
                return Err(Error::Usage("--password-stdin requires nextcloud".into()));
            }
            if flags.has("--mirror") && !matches!(service, Some(Service::Gdrive | Service::Dropbox))
            {
                return Err(Error::Usage(
                    "--mirror requires --service gdrive or dropbox".into(),
                ));
            }
            match service {
                Some(Service::Nextcloud) => {
                    if no_browser {
                        return Err(Error::Usage(
                            "--no-browser requires an OAuth service".to_string(),
                        ));
                    }
                    if finish {
                        return Err(Error::Usage(
                            "--finish requires an OAuth service".to_string(),
                        ));
                    }
                    let server = match server {
                        Some(value) => value.to_string(),
                        None => return missing("--server"),
                    };
                    let user = match user {
                        Some(value) => value.to_string(),
                        None => return missing("--user"),
                    };
                    Command::Setup {
                        server,
                        user,
                        device,
                        root,
                    }
                }
                None if server.is_some() || user.is_some() => {
                    if no_browser {
                        return Err(Error::Usage(
                            "--no-browser requires an OAuth service".to_string(),
                        ));
                    }
                    if finish {
                        return Err(Error::Usage(
                            "--finish requires an OAuth service".to_string(),
                        ));
                    }
                    let server = match server {
                        Some(value) => value.to_string(),
                        None => return missing("--server"),
                    };
                    let user = match user {
                        Some(value) => value.to_string(),
                        None => return missing("--user"),
                    };
                    Command::Setup {
                        server,
                        user,
                        device,
                        root,
                    }
                }
                Some(service @ (Service::Gdrive | Service::Dropbox)) => {
                    if server.is_some() {
                        return Err(Error::Usage(
                            "--server cannot be used with this service".to_string(),
                        ));
                    }
                    if user.is_some() {
                        return Err(Error::Usage(
                            "--user cannot be used with this service".to_string(),
                        ));
                    }
                    if flags.has("--mirror") {
                        Command::SetupMirror {
                            service,
                            device,
                            root,
                            step,
                        }
                    } else {
                        Command::SetupService {
                            service: Some(service),
                            device,
                            root,
                            step,
                        }
                    }
                }
                None => {
                    if no_browser {
                        return Err(Error::Usage(
                            "--no-browser requires an OAuth service".to_string(),
                        ));
                    }
                    if finish {
                        return Err(Error::Usage(
                            "--finish requires an OAuth service".to_string(),
                        ));
                    }
                    if json {
                        return Err(Error::Usage("--json setup requires --service".to_string()));
                    }
                    Command::SetupService {
                        service: None,
                        device,
                        root,
                        step: SignInStep::Browser,
                    }
                }
            }
        }
        "which" => {
            let flags = split(&args[1..], &[], &[])?;
            require(&flags.positionals, 1, &["<appid>"])?;
            let app_id = parse_app_id(flags.positionals[0])?;
            Command::Which { app_id }
        }
        "steam-games" => {
            let flags = split(&args[1..], &[], &["--no-steam-cloud", "--refresh"])?;
            require(&flags.positionals, 0, &[])?;
            Command::SteamGames {
                no_steam_cloud: flags.has("--no-steam-cloud"),
                refresh: flags.has("--refresh"),
            }
        }
        "install-wrap" => {
            let flags = split(
                &args[1..],
                &[],
                &["--all-known", "--remove", "--dry-run", "--no-steam-cloud"],
            )?;
            let all_known = flags.has("--all-known");
            let remove = flags.has("--remove");
            let dry_run = flags.has("--dry-run");
            let no_steam_cloud = flags.has("--no-steam-cloud");
            if no_steam_cloud {
                if all_known || remove || !flags.positionals.is_empty() {
                    return Err(Error::Usage(
                        "--no-steam-cloud cannot be combined with <appid>, --all-known or --remove"
                            .into(),
                    ));
                }
                Command::InstallWrap {
                    app_ids: Vec::new(),
                    all_known: false,
                    remove: false,
                    dry_run,
                    no_steam_cloud: true,
                }
            } else {
                if all_known && !flags.positionals.is_empty() {
                    return Err(Error::Usage(
                        "cannot use both <appid> and --all-known".to_string(),
                    ));
                }
                if !all_known && flags.positionals.is_empty() {
                    return Err(Error::Usage("missing <appid> or --all-known".to_string()));
                }
                let mut app_ids = Vec::with_capacity(flags.positionals.len());
                for pos in &flags.positionals {
                    app_ids.push(parse_app_id(pos)?);
                }
                app_ids.sort_unstable();
                app_ids.dedup();
                Command::InstallWrap {
                    app_ids,
                    all_known,
                    remove,
                    dry_run,
                    no_steam_cloud: false,
                }
            }
        }
        "uninstall" => {
            let flags = split(&args[1..], &[], &["--forget", "--yes", "--dry-run"])?;
            require(&flags.positionals, 0, &[])?;
            Command::Uninstall {
                forget: flags.has("--forget"),
                yes: flags.has("--yes"),
                dry_run: flags.has("--dry-run"),
            }
        }
        "answer" => {
            let flags = split(&args[1..], &["--slot"], &[])?;
            require(&flags.positionals, 2, &["<game>", "<answer>"])?;
            // Checked before any path is built from `<game>` (pending/<game>.json).
            if !is_game_id(flags.positionals[0]) {
                return Err(Error::Usage(format!(
                    "'{}' is not a game id: use 1-64 lowercase letters, digits or hyphens, starting with a letter or digit, and not a Windows device name",
                    flags.positionals[0]
                )));
            }
            let answer = match Answer::parse(flags.positionals[1]) {
                Some(a) => a,
                None => {
                    return Err(Error::Usage(format!(
                        "unknown answer '{}': use keep-server, keep-local, play-anyway or wait",
                        flags.positionals[1]
                    )));
                }
            };
            Command::Answer {
                game: selected_game(flags.positionals[0], &flags)?,
                answer,
            }
        }
        "where" => {
            let flags = split(&args[1..], &[], &[])?;
            require(&flags.positionals, 0, &[])?;
            Command::Where
        }
        "picture" => {
            let flags = split(&args[1..], &["--out", "--slot"], &[])?;
            require(&flags.positionals, 2, &["<game>", "<entry>"])?;
            if !is_game_id(flags.positionals[0]) {
                return Err(Error::Usage("invalid <game> id".into()));
            }
            let out = match flags.flag("--out") {
                Some(value) => PathBuf::from(value),
                None => return missing("--out"),
            };
            Command::Picture {
                game: selected_game(flags.positionals[0], &flags)?,
                entry: flags.positionals[1].to_string(),
                out,
            }
        }
        "game-files" => Command::GameFiles(game_files::parse(&args[1..])?),
        "3ds" => Command::ThreeDs(threeds::parse(&args[1..])?),
        #[cfg(feature = "hub")]
        "hub" if matches!(args.get(1), Some(&"help" | &"--help" | &"-h")) && args.len() == 2 => {
            Command::Help
        }
        #[cfg(feature = "hub")]
        "hub" => {
            let parsed_hub = hub::parse(&args[1..])?;
            if json && matches!(parsed_hub, HubCommand::Serve { .. }) {
                return Err(Error::Usage(
                    "hub serve does not support --json (--json prints one envelope line)".into(),
                ));
            }
            Command::Hub(parsed_hub)
        }
        #[cfg(not(feature = "hub"))]
        "hub" => {
            return Err(Error::Usage(
                "save-relay was built without the hub feature".into(),
            ));
        }
        "panel" => {
            let flags = split(&args[1..], &["--port"], &["--no-open"])?;
            require(&flags.positionals, 0, &[])?;
            let port = match flags.flag("--port") {
                None => None,
                Some(value) => {
                    let p = match value.parse::<u16>() {
                        Ok(p) if p >= 1 => p,
                        _ => {
                            return Err(Error::Usage(format!(
                                "--port must be a whole number from 1 to {}",
                                u16::MAX
                            )));
                        }
                    };
                    Some(p)
                }
            };
            let open = !flags.has("--no-open");
            Command::Panel { port, open }
        }
        other => {
            return Err(Error::Usage(format!("unknown command '{other}'")));
        }
    };
    Ok(Args { command, json })
}

fn parse_launch_option(args: &[String]) -> Result<Args> {
    let mut json = false;
    let mut positionals_and_flags = Vec::with_capacity(args.len());
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--json" {
            json = true;
        } else if arg == "--current" {
            positionals_and_flags.push(arg);
            positionals_and_flags.extend(args.next());
        } else if let Some(value) = arg.strip_prefix("--current=") {
            positionals_and_flags.extend(["--current", value]);
        } else if is_password_flag(arg) {
            return Err(Error::Usage(
                "the password is read from standard input, not from --password".into(),
            ));
        } else {
            positionals_and_flags.push(arg);
        }
    }
    let flags = split(&positionals_and_flags[1..], &["--current"], &["--remove"])?;
    require(&flags.positionals, 1, &["<appid>"])?;
    let app_id = parse_app_id(flags.positionals[0])?;
    let current = flags.flag("--current");
    if current.is_some_and(|text| text.contains(['\n', '\r', '\0'])) {
        return Err(Error::Usage(
            "--current must be single-line text without NUL".into(),
        ));
    }
    Ok(Args {
        command: Command::LaunchOption {
            app_id,
            remove: flags.has("--remove"),
            current: current.map(str::to_owned),
        },
        json,
    })
}

struct Flags<'a> {
    positionals: Vec<&'a str>,
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

impl<'a> Flags<'a> {
    fn flag(&self, name: &str) -> Option<&'a str> {
        for (flag, value) in &self.values {
            if *flag == name {
                return Some(*value);
            }
        }
        None
    }

    fn all(&self, name: &str) -> Vec<&'a str> {
        self.values
            .iter()
            .filter(|(flag, _)| *flag == name)
            .map(|(_, value)| *value)
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }
}

fn split<'a>(
    args: &[&'a str],
    allowed_values: &[&str],
    allowed_switches: &[&str],
) -> Result<Flags<'a>> {
    split_with(args, allowed_values, allowed_switches, &[])
}

/// `split`, with the flags in `repeatable` accepted more than once (their values are collected
/// in order); every other flag still refuses a second use.
fn split_with<'a>(
    args: &[&'a str],
    allowed_values: &[&str],
    allowed_switches: &[&str],
    repeatable: &[&str],
) -> Result<Flags<'a>> {
    let mut flags = Flags {
        positionals: Vec::new(),
        values: Vec::new(),
        switches: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        let is_negative_number =
            arg.len() > 1 && arg.starts_with('-') && arg[1..].chars().all(|c| c.is_ascii_digit());
        if arg.starts_with('-') && arg != "-" && !is_negative_number {
            if allowed_switches.contains(&arg) {
                if flags.switches.contains(&arg) {
                    return Err(Error::Usage(format!("flag '{arg}' given twice")));
                }
                flags.switches.push(arg);
                index += 1;
            } else if allowed_values.contains(&arg) {
                if !repeatable.contains(&arg) && flags.values.iter().any(|(name, _)| *name == arg) {
                    return Err(Error::Usage(format!("flag '{arg}' given twice")));
                }
                let value = match args.get(index + 1) {
                    Some(value) => *value,
                    None => return Err(Error::Usage(format!("flag '{arg}' needs a value"))),
                };
                flags.values.push((arg, value));
                index += 2;
            } else {
                return Err(Error::Usage(format!("unknown flag '{arg}'")));
            }
        } else {
            flags.positionals.push(arg);
            index += 1;
        }
    }
    Ok(flags)
}

fn parse_app_id(text: &str) -> Result<u32> {
    match text.parse::<u32>() {
        Ok(id) if id >= 1 => Ok(id),
        _ => Err(Error::Usage(format!(
            "<appid> must be a whole number from 1 to {}",
            u32::MAX
        ))),
    }
}

fn require(positionals: &[&str], count: usize, missing: &[&str]) -> Result<()> {
    if positionals.len() < count {
        return missing_value(missing[positionals.len()]);
    }
    if positionals.len() > count {
        return Err(Error::Usage(format!(
            "unexpected argument '{}'",
            positionals[count]
        )));
    }
    Ok(())
}

fn missing<T>(what: &str) -> Result<T> {
    missing_value(what)
}

fn missing_value<T>(what: &str) -> Result<T> {
    Err(Error::Usage(format!("missing {what}")))
}

fn selected_game(id: &str, flags: &Flags<'_>) -> Result<String> {
    match flags.flag("--slot") {
        None => Ok(id.to_string()),
        Some(value) => {
            let slot: u8 = value
                .parse()
                .map_err(|_| Error::Usage("--slot must be 1-10".into()))?;
            if !(1..=10).contains(&slot) {
                return Err(Error::Usage("--slot must be 1-10".into()));
            }
            Ok(format!("{id}-slot-{slot}"))
        }
    }
}

fn game_arg(id: &str, flags: &Flags<'_>) -> Result<GameArg> {
    Ok(GameArg {
        id: selected_game(id, flags)?,
        manifest: flags.flag("--manifest").map(PathBuf::from),
        saves_dir: flags.flag("--saves-dir").map(PathBuf::from),
    })
}

fn resolve(flags: &Flags<'_>) -> Result<Option<Resolve>> {
    match flags.flag("--resolve") {
        None => Ok(None),
        Some("keep-server") => Ok(Some(Resolve::KeepServer)),
        Some("keep-local") => Ok(Some(Resolve::KeepLocal)),
        Some(other) => Err(Error::Usage(format!(
            "unknown --resolve '{other}': use keep-server or keep-local"
        ))),
    }
}

/// A game id as the manifest id rule has it (`manifest::check_id`).
fn is_game_id(id: &str) -> bool {
    crate::manifest::check_id(id).is_ok()
}

/// Whether `run` connects to the server before the command, through the saved setup: the commands
/// that talk to the server. `setup` connects on its own (it reads its password first), and the
/// other commands need no server.
pub fn needs_server(command: &Command) -> bool {
    matches!(
        command,
        Command::Pull { .. }
            | Command::PullAnyway { .. }
            | Command::Push { .. }
            | Command::Checkpoint { .. }
            | Command::Remark { .. }
            | Command::Status { .. }
            | Command::History { .. }
            | Command::Repair { .. }
            | Command::Restore { .. }
            | Command::Where
            | Command::Picture { .. }
    )
}

/// The remote a command works on, connected before the command runs (`run` calls this): the saved
/// setup's server for a command that `needs_server`, and `NoRemote` for the others. Google Drive
/// and Dropbox connect inside the command (`with_remote`), so they get `NoRemote` here as well.
/// `answer` gets `NoRemote` even on a set-up machine: it is local.
pub fn connect_before(
    command: &Command,
    store: &LocalStore,
    creds: &dyn CredentialStore,
) -> Result<Box<dyn Remote>> {
    connect_before_via(command, store, creds, &connect)
}

/// How a Nextcloud server is reached: server, user, password.
pub type Connector = dyn Fn(&str, &str, Secret) -> Result<Box<dyn Remote>>;

/// `connect_before` with the Nextcloud connection passed in, so the C interface (`ffi`) can
/// connect through the host app's transport instead of the `http` feature's.
pub fn connect_before_via(
    command: &Command,
    store: &LocalStore,
    creds: &dyn CredentialStore,
    connect: &Connector,
) -> Result<Box<dyn Remote>> {
    if let Command::Answer { game, .. } = command {
        return if store.is_waiting(game)? || store.load_pending(game)?.is_none() {
            Ok(Box::new(NoRemote))
        } else {
            Ok(wrap_remote(store, creds))
        };
    }
    if !needs_server(command) || uses_service_tokens(store)? {
        return Ok(Box::new(NoRemote));
    }
    let (config, secret) = connection(store, creds)?;
    connect(&config.server, &config.user, secret)
}

/// The command's name as it appears in the envelope: "pull" (`Pull` and `PullAnyway`), "push",
/// "status", "mirror" (both mirror forms), "history", "restore", "setup" (both setup forms),
/// "wrap", "which", "steam-games", "install-wrap", "uninstall", "answer", "where", "picture",
/// "panel", "help", "version".
pub fn command_name(command: &Command) -> &'static str {
    match command {
        Command::Pull { .. } | Command::PullAnyway { .. } => "pull",
        Command::Push { .. } | Command::Checkpoint { .. } => "push",
        Command::Remark { .. } => "remark",
        Command::Forget { .. } => "forget",
        Command::Status { .. } | Command::GlobalStatus => "status",
        Command::MirrorStatus
        | Command::MirrorSync { .. }
        | Command::MirrorVerify { .. }
        | Command::MirrorCopy { .. } => "mirror",
        Command::SignOut | Command::SignOutMirror => "sign-out",
        Command::SyncOff => "sync-off",
        Command::History { .. } => "history",
        Command::Repair { .. } => "repair",
        Command::Restore { .. } => "restore",
        Command::Setup { .. } | Command::SetupService { .. } | Command::SetupMirror { .. } => {
            "setup"
        }
        Command::Wrap { .. } => "wrap",
        Command::Which { .. } => "which",
        Command::SteamGames { .. } => "steam-games",
        Command::LaunchOption { .. } => "launch-option",
        Command::InstallWrap { .. } => "install-wrap",
        Command::Uninstall { .. } => "uninstall",
        Command::Answer { .. } => "answer",
        Command::Where => "where",
        Command::Picture { .. } => "picture",
        Command::Panel { .. } => "panel",
        Command::GameFiles(command) => command.name(),
        Command::ThreeDs(command) => command.name(),
        #[cfg(feature = "hub")]
        Command::Hub(command) => command.name(),
        Command::Help => "help",
        Command::Version => "version",
    }
}

/// The help text printed by `help`.
pub fn usage() -> &'static str {
    #[cfg(feature = "hub")]
    const HUB: &str = "  hub publish --app <id> --os <os> --from <dir> [--build-id <id>]\n  hub serve --app <id> --name <name> --address <ip:port> [--pair]\n  hub find --app <id> [--wait-ms <n>] [--os <os>]\n          (default --wait-ms 2000; plain text is one line per hub, `<name> <addr>:<port> <targets comma-joined>`, or `no hubs found`)\n  hub pair --app <id> --address <ip:port> --hub <name>\n  hub paired --app <id> [--wait-ms <n>]\n  hub peers --app <id>\n  hub forget --app <id> <name>\n  hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir>\n";
    #[cfg(not(feature = "hub"))]
    const HUB: &str = "";
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        format!(
            "save-relay <command> [--json]

Commands:
  pull    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local]
  push    <game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>] [--resolve keep-server|keep-local] [--checkpoint]
  status  [<game> [--manifest <file>] [--saves-dir <dir>] [--slot <n>]]
  remark  <game> [--slot <n>]
  forget <game>
  sign-out [--mirror]
  sync-off
  history <game> [--slot <n>]
  repair  <game> [--slot <n>] [--yes]
  restore <game> <entry> [--manifest <file>] [--saves-dir <dir>] [--slot <n>]
  pull    <game> --anyway [...]
  wrap    [--game <id>] [--manifest <file>] [--saves-dir <dir>] [--slot <n>] -- <command>...
  which   <appid>
  steam-games [--no-steam-cloud] [--refresh]
  install-wrap (<appid>... | --all-known) [--remove] [--dry-run]
  install-wrap --no-steam-cloud [--dry-run]
  uninstall [--forget] [--yes] [--dry-run]
  launch-option <appid> [--remove] [--current=<text>]
  answer  <game> keep-server|keep-local|play-anyway|wait [--slot <n>]
  where
  picture <game> <entry> --out <file> [--slot <n>]
  panel   [--port <n>] [--no-open]
  mirror  status
  mirror  sync [<game>]
  mirror  verify [--root <folder>]
  mirror  copy [--from primary|secondary] [--root <folder>] [--dry-run]
  game-files plan     <app-id> --dest <dir> --state <dir> [--legacy-root <root>]
  game-files download <app-id> --dest <dir> --state <dir> [--chunk <bytes>] [--retries <n>] [--legacy-root <root>]
  game-files installed <app-id> --dest <dir> --state <dir> [--verify]
          (default checks sizes only, not contents; --verify hashes every recorded file)
  game-files cleanup  --state <dir>
  game-files manifest <app-id> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>]
  game-files publish  <app-id> <os> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>] [--mirror]
  3ds pack <file.cia> --title-id <16 hex> --version <n> --out <dir> [--piece-mib <n>] [--install-bytes <n>]
          (cut a CIA into pieces for the console and write install.json; no sign-in, no setup)
{HUB}  setup   [nextcloud] (--server|--url) <url> --user <name> [--password-stdin] [--device <name>] [--root <folder>]
          (reads the app password from the first line of standard input)
  setup   (gdrive|dropbox | --service gdrive|dropbox) [--mirror] [--no-browser | --finish] [--device <name>] [--root <folder>]
          (positional service with --json returns a challenge; --finish reads Dropbox's code from standard input)
  help | --help | -h
  version | --version | -V

--json prints exactly one envelope line for launchers.
"
        )
    })
}

// ---------------------------------------------------------------------------------------
// Running a command
// ---------------------------------------------------------------------------------------

/// The service key of the Nextcloud setup (`SetupData::service`).
const NEXTCLOUD: &str = "nextcloud";

/// What a command produced: the one envelope line, the text for people, the exit code.
struct Outcome {
    json: String,
    text: String,
    code: i32,
}

fn outcome<T: Serialize>(command: &str, data: &T, text: String, code: i32) -> Outcome {
    Outcome {
        json: api::success(command, data),
        text,
        code,
    }
}

/// Everything a command needs from outside, so tests can stand in for each part.
struct Context<'a> {
    remote: &'a dyn Remote,
    creds: &'a dyn CredentialStore,
    #[cfg(feature = "hub")]
    hub_creds: Option<Arc<dyn CredentialStore + Send + Sync>>,
    store: &'a LocalStore,
    vars: &'a PathVars,
    platform: Platform,
    now: u64,
    net: &'a Net<'a>,
}

/// Route Unix `SIGTERM` to `request_interrupt` for `hub serve` so subprocess tests and service
/// managers stop the hub cleanly instead of killing it mid-announcement (#528).
#[cfg(all(unix, feature = "hub"))]
fn install_serve_term_signal() {
    const SIGTERM: i32 = 15;
    extern "C" {
        /// Install `handler` for Unix signal `sig` via libc `signal(2)`.
        fn signal(sig: i32, handler: usize) -> usize;
    }
    /// Async-signal-safe `SIGTERM` handler setting the shared CLI stop flag.
    extern "C" fn on_sigterm(_: i32) {
        request_interrupt();
    }
    let handler = on_sigterm as extern "C" fn(i32) as usize;
    // SAFETY: `on_sigterm` only stores to an `AtomicBool`.
    unsafe {
        signal(SIGTERM, handler);
    }
}

/// What a command needs from outside that `Context` does not carry: the transport Google Drive
/// and Dropbox talk through, the browser opener, the app registrations, Game Mode, and the clock
/// their token expiry is judged by. `run` builds the real one; tests build their own with fakes.
pub struct Net<'a> {
    pub transport: Arc<dyn Transport>,
    pub open_browser: &'a dyn Fn(&str) -> Result<()>,
    pub clients: ClientSet,
    pub game_mode: bool,
    pub clock: Clock,
}

/// Run one command end to end: parse, load the config, the credential store and the game,
/// connect, call `sync`, print text or the `--json` envelope to `stdout`, and return the exit
/// code (`api::exit_code_for`, `api::exit_code`). A parse error with `--json` among the
/// arguments is still printed as an envelope (command "unknown" when none was recognised), except
/// for `wrap`, whose standard output is the game's: its failures are notes on standard error
/// (`front_door_failure`).
///
/// This is the real environment: the platform folders from the process environment, the system
/// credential store, the real network and browser, and this session's Game Mode. `run_with_env`
/// does the work with the environment passed in, and `run_with_net` the rest.
pub fn run(args: &[String], stdin: &mut dyn Read, stdout: &mut dyn Write) -> i32 {
    run_with_paths(
        args,
        stdin,
        stdout,
        &|name| std::env::var(name).ok(),
        PathVars::current(),
    )
}

/// Refuse Nextcloud password input from an echoing terminal before reading any bytes.
/// Piped input and injected readers are unaffected. A launcher still gets one JSON envelope.
pub fn refuse_terminal_password(
    args: &[String],
    is_terminal: bool,
    stdout: &mut dyn Write,
) -> Option<i32> {
    if !is_terminal
        || !matches!(
            parse(args),
            Ok(Args {
                command: Command::Setup { .. },
                ..
            })
        )
    {
        return None;
    }
    Some(print_failure(stdout, args.iter().any(|arg| arg == "--json"), "setup", &Error::Usage(
        "Nextcloud password cannot be read safely from a terminal. Pipe it on standard input; see docs/services.md for private input instructions.".into(),
    )))
}

/// Report an argument that cannot be represented as UTF-8. The binary checks this before
/// converting `args_os`, so malformed arguments never get lossy-normalized into a command.
pub fn non_utf8_argument(json: bool, stdout: &mut dyn Write) -> i32 {
    print_failure(
        stdout,
        json,
        "unknown",
        &Error::Usage("arguments must be valid UTF-8".into()),
    )
}

/// `run` with the environment passed in: the platform folders and Game Mode are read through
/// `var`, not the process environment. A test passes its own (an empty one for the folders-not-
/// found path). Unlike `run`, this does not query Windows known folders.
pub fn run_with_env(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    var: &dyn Fn(&str) -> Option<String>,
) -> i32 {
    run_with_paths(
        args,
        stdin,
        stdout,
        var,
        PathVars::from_env(Platform::current(), var),
    )
}

fn run_with_paths(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    var: &dyn Fn(&str) -> Option<String>,
    vars: Result<PathVars>,
) -> i32 {
    let json = args.iter().any(|arg| arg == "--json");
    let vars = match vars {
        Ok(vars) => vars,
        Err(error) => return front_door_failure(stdout, json, args, &error),
    };
    let store = LocalStore::new(AppDirs::from_vars(&vars));
    let creds = real_credentials();
    let now = stamp::now();
    let net = Net {
        transport: real_transport(),
        open_browser: &crate::oauth::open_browser,
        clients: ClientSet::shipped(),
        game_mode: crate::oauth::in_game_mode(var),
        clock: stamp::now,
    };

    // Only a command that talks to the server needs a connection; the others get a remote
    // that is never asked. Google Drive and Dropbox connect inside the command (`with_remote`).
    let parsed = parse(args);
    // Ctrl-C stops a game-file download after its next durable chunk (`game_files`) and shuts down
    // `hub serve` cleanly (#528).
    let needs_interrupt = match &parsed {
        Ok(Args {
            command: Command::GameFiles(GameFilesCommand::Download { .. }),
            ..
        }) => true,
        #[cfg(feature = "hub")]
        Ok(Args {
            command: Command::Hub(HubCommand::Pull { .. } | HubCommand::Serve { .. }),
            ..
        }) => true,
        _ => false,
    };
    if needs_interrupt {
        install_interrupt();
        #[cfg(all(unix, feature = "hub"))]
        if matches!(
            &parsed,
            Ok(Args {
                command: Command::Hub(HubCommand::Serve { .. }),
                ..
            })
        ) {
            install_serve_term_signal();
        }
    }
    let connected: Result<(Box<dyn Remote>, Option<Secret>)> = match &parsed {
        Ok(Args {
            command: Command::Setup { server, user, .. },
            ..
        }) => read_first_line(stdin).and_then(|line| {
            let remote = connect(server, user, line.clone())?;
            Ok((remote, Some(line)))
        }),
        Ok(Args {
            command: Command::Wrap { .. },
            ..
        }) => Ok((wrap_remote(&store, &*creds), None)),
        Ok(Args { command, .. }) => {
            connect_before(command, &store, &*creds).map(|remote| (remote, None))
        }
        Err(_) => Ok((Box::new(NoRemote), None)),
    };
    let (remote, password_line) = match connected {
        Ok(pair) => pair,
        Err(error) => {
            let (name, json) = match &parsed {
                Ok(parsed) => (command_name(&parsed.command).to_string(), parsed.json),
                Err(_) => (guess_command(args), json),
            };
            return print_failure(stdout, json, &name, &error);
        }
    };
    match password_line {
        // `setup` read its password above; `run_with_net_inner` reads it again from this one line.
        Some(line) => {
            // Both copies of the password are wiped when the command ends; the second is one
            // exact allocation, where `format!` would grow it and free smaller copies (K8).
            let mut again = std::io::Cursor::new(creds::line(line.expose()));
            run_with_net_inner(
                args,
                &mut again,
                stdout,
                &*remote,
                &*creds,
                #[cfg(feature = "hub")]
                Some(Arc::clone(&creds)),
                &store,
                &vars,
                now,
                &net,
                None,
            )
        }
        None => run_with_net_inner(
            args,
            stdin,
            stdout,
            &*remote,
            &*creds,
            #[cfg(feature = "hub")]
            Some(Arc::clone(&creds)),
            &store,
            &vars,
            now,
            &net,
            None,
        ),
    }
}

/// `run` with its parts passed in, so `tests/cli_run.rs` drives every command against
/// `MemoryRemote` and `MemoryStore` with no network and no keyring. `remote` is the server the
/// command talks to; `creds` holds the app password (`setup` writes it); `store` and `vars`
/// are this machine's folders; `now` is the clock in seconds since the Unix epoch. Google Drive
/// and Dropbox need a transport and a browser opener too: `run_with_net`, which tests of those
/// services call with fakes. Here they answer as an offline build would, and `which` needs the
/// ludusavi data already cached.
#[allow(clippy::too_many_arguments)]
pub fn run_with(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    remote: &dyn Remote,
    creds: &dyn CredentialStore,
    store: &LocalStore,
    vars: &PathVars,
    now: u64,
) -> i32 {
    let refuse: &dyn Fn(&str) -> Result<()> = &refuse_browser;
    let net = Net {
        transport: Arc::new(NoNetwork),
        open_browser: refuse,
        clients: ClientSet::shipped(),
        game_mode: false,
        clock: stamp::now,
    };
    run_with_net(args, stdin, stdout, remote, creds, store, vars, now, &net)
}

/// `run_with` with the transport, browser opener, registrations and Game Mode passed in.
#[allow(clippy::too_many_arguments)]
pub fn run_with_net(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    remote: &dyn Remote,
    creds: &dyn CredentialStore,
    store: &LocalStore,
    vars: &PathVars,
    now: u64,
    net: &Net<'_>,
) -> i32 {
    run_with_net_inner(
        args,
        stdin,
        stdout,
        remote,
        creds,
        #[cfg(feature = "hub")]
        None,
        store,
        vars,
        now,
        net,
        None,
    )
}

/// `run_with_net` with a writer for the notices that must not mix with the answer (the
/// game-files retry lines), so a test can read them apart from `stdout`. `run_with_net` sends
/// them to the process's standard error.
#[allow(clippy::too_many_arguments)]
pub fn run_with_net_and_stderr(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    remote: &dyn Remote,
    creds: &dyn CredentialStore,
    store: &LocalStore,
    vars: &PathVars,
    now: u64,
    net: &Net<'_>,
    stderr: &mut dyn Write,
) -> i32 {
    run_with_net_inner(
        args,
        stdin,
        stdout,
        remote,
        creds,
        #[cfg(feature = "hub")]
        None,
        store,
        vars,
        now,
        net,
        Some(stderr),
    )
}

/// Shared `run_with_net` implementation carrying an optional thread-safe `hub_creds` handle when
/// invoked from `run_with_paths`.
#[allow(clippy::too_many_arguments)]
fn run_with_net_inner(
    args: &[String],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    remote: &dyn Remote,
    creds: &dyn CredentialStore,
    #[cfg(feature = "hub")] hub_creds: Option<Arc<dyn CredentialStore + Send + Sync>>,
    store: &LocalStore,
    vars: &PathVars,
    now: u64,
    net: &Net<'_>,
    stderr: Option<&mut dyn Write>,
) -> i32 {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            let json = args.iter().any(|arg| arg == "--json");
            return front_door_failure(stdout, json, args, &error);
        }
    };
    let name = command_name(&parsed.command);
    let json = parsed.json;
    // `setup` with no `--service` asks which one on standard input (text mode; `--json` is refused
    // at parse time, so a launcher always names it).
    let command = match parsed.command {
        Command::SetupService {
            service: None,
            device,
            root,
            step,
        } => match choose_service(stdin, stdout) {
            Ok(service) => Command::SetupService {
                service: Some(service),
                device,
                root,
                step,
            },
            Err(error) => return print_failure(stdout, json, name, &error),
        },
        other => other,
    };
    if let Command::Panel { port, open } = &command {
        return panel_command(*port, *open, json, stdout);
    }
    let context = Context {
        remote,
        creds,
        #[cfg(feature = "hub")]
        hub_creds,
        store,
        vars,
        platform: Platform::current(),
        now,
        net,
    };
    // `wrap` starts the game itself: its stdout is the game's, and its exit code is the game's.
    if let Command::Wrap {
        game,
        manifest,
        saves_dir,
        command: child,
    } = &command
    {
        return wrap_command(
            game.as_deref(),
            manifest.as_ref(),
            saves_dir.as_ref(),
            child,
            &context,
        );
    }
    if let Command::Repair { game, yes } = &command {
        return repair_command(game, *yes, json, stdin, stdout, &context);
    }
    if let Command::Uninstall {
        forget,
        yes,
        dry_run,
    } = &command
    {
        return uninstall_command(*forget, *yes, *dry_run, json, stdin, stdout, &context);
    }
    if let Command::GameFiles(game_files) = &command {
        return match game_files::execute(game_files, json, stdout, stderr, &context) {
            Ok(done) => {
                let shown = if json { &done.json } else { &done.text };
                let _ = writeln!(stdout, "{}", shown.trim_end());
                done.code
            }
            Err(error) => print_failure(stdout, json, name, &error),
        };
    }
    #[cfg(feature = "hub")]
    if let Command::Hub(hub_command) = &command {
        return match hub::execute(hub_command, json, stdin, stdout, &context) {
            Ok(done) => {
                let shown = if json { &done.json } else { &done.text };
                if !(matches!(hub_command, HubCommand::Serve { .. }) && shown.is_empty()) {
                    let _ = writeln!(stdout, "{}", shown.trim_end());
                }
                done.code
            }
            Err(error) => print_failure(stdout, json, name, &error),
        };
    }
    match execute(command, stdin, &context) {
        Ok(mut done) => {
            // The positional launcher form adds aliases without changing the existing panel contract.
            let positional_oauth = {
                let argv: Vec<&str> = args
                    .iter()
                    .map(String::as_str)
                    .filter(|arg| *arg != "--json")
                    .collect();
                argv.first() == Some(&"setup")
                    && split(
                        &argv[1..],
                        &[
                            "--service",
                            "--server",
                            "--url",
                            "--user",
                            "--device",
                            "--root",
                        ],
                        &["--no-browser", "--finish", "--password-stdin", "--mirror"],
                    )
                    .ok()
                    .and_then(|flags| flags.positionals.first().copied())
                    .is_some_and(|s| s == "gdrive" || s == "dropbox")
            };
            if json && positional_oauth {
                if let Ok(mut envelope) = serde_json::from_str::<serde_json::Value>(&done.json) {
                    if let Some(data) = envelope.get_mut("data").and_then(|v| v.as_object_mut()) {
                        if let Some(url) = data.get("url").cloned() {
                            data.insert("verification_url".into(), url);
                            data.insert(
                                "user_code".into(),
                                data.get("code").cloned().unwrap_or(serde_json::Value::Null),
                            );
                            done.json = envelope.to_string();
                        }
                    }
                }
            }
            let shown = if json { &done.json } else { &done.text };
            let _ = writeln!(stdout, "{}", shown.trim_end());
            done.code
        }
        Err(error) => print_failure(stdout, json, name, &error),
    }
}

fn print_failure(stdout: &mut dyn Write, json: bool, command: &str, error: &Error) -> i32 {
    if json {
        // The game-files commands tell the caller what to do next (`error.class`).
        let line = if command.starts_with("game-files") {
            api::failure_with_class(command, error)
        } else {
            api::failure(command, error)
        };
        let _ = writeln!(stdout, "{line}");
    } else {
        if command == "game-files-download" && error.class() == crate::error::Class::Retryable {
            let _ = writeln!(
                stdout,
                "save-relay: {error}. Run the same command again to continue; what was fetched is kept."
            );
        } else {
            let _ = writeln!(stdout, "save-relay: {error}");
        }
        if matches!(error, Error::Usage(_)) {
            let _ = writeln!(stdout, "Run `save-relay help` for the commands.");
        }
    }
    api::exit_code(error)
}

/// A failure before `wrap` could sync: the arguments did not parse, or the platform folders are
/// not set. `wrap`'s standard output is the game's, so its failure is a note on standard error
/// and the command after its first `--` still starts, unsynced (`start_unsynced`), with its exit
/// code. With no command to start (no `--`, or nothing after it) the note and the usage code are
/// the whole result. Any other command prints its failure on standard output (`print_failure`).
fn front_door_failure(stdout: &mut dyn Write, json: bool, args: &[String], error: &Error) -> i32 {
    if !is_wrap(args) {
        return print_failure(stdout, json, &guess_command(args), error);
    }
    match wrap_child(args) {
        Some(command) => start_unsynced(Some(error), command),
        None => {
            eprintln!("save-relay: {error}");
            if matches!(error, Error::Usage(_)) {
                eprintln!("Run `save-relay help` for the commands.");
            }
            api::exit_code(error)
        }
    }
}

/// True when the first argument other than `--json` is `wrap` (the rule `parse` uses).
fn is_wrap(args: &[String]) -> bool {
    args.iter()
        .find(|arg| arg.as_str() != "--json")
        .is_some_and(|arg| arg == "wrap")
}

/// The command after the first `--`, when there is one: what `wrap` starts after a front-door
/// failure. None when there is no `--`, or nothing after it.
fn wrap_child(args: &[String]) -> Option<&[String]> {
    let dash = args.iter().position(|arg| arg == "--")?;
    let command = &args[dash + 1..];
    (!command.is_empty()).then_some(command)
}

/// The command word for an envelope when the arguments did not parse: the first argument that
/// is a command, else "unknown".
fn guess_command(args: &[String]) -> String {
    if args
        .iter()
        .find(|arg| arg.as_str() != "--json")
        .is_some_and(|arg| arg == "game-files")
    {
        return game_files::guess_name(args);
    }
    if args
        .iter()
        .find(|arg| arg.as_str() != "--json")
        .is_some_and(|arg| arg == "3ds")
    {
        return threeds::guess_name(args);
    }
    #[cfg(feature = "hub")]
    if args
        .iter()
        .find(|arg| arg.as_str() != "--json")
        .is_some_and(|arg| arg == "hub")
    {
        return hub::guess_name(args);
    }
    const NAMES: [&str; 24] = [
        "pull",
        "push",
        "status",
        "mirror",
        "remark",
        "forget",
        "history",
        "repair",
        "restore",
        "setup",
        "sign-out",
        "sync-off",
        "wrap",
        "which",
        "steam-games",
        "install-wrap",
        "uninstall",
        "launch-option",
        "answer",
        "where",
        "picture",
        "panel",
        "help",
        "version",
    ];
    args.iter()
        .find(|arg| arg.as_str() != "--json")
        .filter(|arg| NAMES.contains(&arg.as_str()))
        .cloned()
        .unwrap_or_else(|| "unknown".to_string())
}

fn execute(command: Command, stdin: &mut dyn Read, cx: &Context) -> Result<Outcome> {
    match command {
        Command::Help => Ok(outcome(
            "help",
            &serde_json::json!({ "usage": usage() }),
            usage().to_string(),
            0,
        )),
        Command::Version => {
            let version = env!("CARGO_PKG_VERSION");
            Ok(outcome(
                "version",
                &serde_json::json!({ "version": version }),
                format!("save-relay {version}"),
                0,
            ))
        }
        Command::Setup {
            server,
            user,
            device,
            root,
        } => setup(&server, &user, device.as_deref(), &root, stdin, cx),
        Command::SetupService {
            service,
            device,
            root,
            step,
        } => match service {
            Some(service) => setup_service(
                service,
                device.as_deref(),
                &root,
                step,
                stdin,
                cx,
                SetupTarget::Primary,
            ),
            None => Err(Error::Usage(
                "choose a service: nextcloud, gdrive or dropbox".into(),
            )),
        },
        Command::SetupMirror {
            service,
            device,
            root,
            step,
        } => setup_service(
            service,
            device.as_deref(),
            &root,
            step,
            stdin,
            cx,
            SetupTarget::Mirror,
        ),
        Command::Pull { game, resolve } => sync_command("pull", &game, resolve, false, cx),
        Command::PullAnyway { game, resolve } => sync_command("pull", &game, resolve, true, cx),
        Command::Push { game, resolve } => sync_command("push", &game, resolve, false, cx),
        Command::Checkpoint { game, resolve } => {
            sync_command("checkpoint", &game, resolve, false, cx)
        }
        Command::Remark { game } => remark_command(&game, cx),
        Command::Forget { game } => forget_command(&game, cx),
        Command::Status { game } => status(&game, cx),
        Command::GlobalStatus => global_status(cx),
        Command::MirrorStatus => mirror::status(cx),
        Command::MirrorSync { game } => mirror::sync(game, cx),
        Command::MirrorVerify { root } => mirror::verify(root.as_deref(), cx),
        Command::MirrorCopy {
            from,
            root,
            dry_run,
        } => mirror::copy(from, root.as_deref(), dry_run, cx),
        Command::SignOut => sign_out(cx),
        Command::SignOutMirror => sign_out_mirror(cx),
        Command::SyncOff => sync_off(cx),
        Command::History { game } => history(&game, cx),
        Command::Repair { .. } => unreachable!("repair runs with confirmation in run_with_net"),
        Command::Restore { game, entry } => restore(&game, &entry, cx),
        // `wrap` is started by `run_with_net` before it gets here; the rest are plain commands.
        Command::Wrap { .. } => unreachable!("run_with_net starts wrap itself"),
        Command::Which { app_id } => which(app_id, cx),
        Command::SteamGames {
            no_steam_cloud,
            refresh,
        } => steam_games(no_steam_cloud, refresh, cx),
        Command::LaunchOption {
            app_id,
            remove,
            current,
        } => launch_option(app_id, remove, current.as_deref(), cx),
        Command::InstallWrap {
            app_ids,
            all_known,
            remove,
            dry_run,
            no_steam_cloud,
        } => install_wrap(app_ids, all_known, remove, dry_run, no_steam_cloud, cx),
        Command::Uninstall { .. } => {
            unreachable!("uninstall runs with confirmation in run_with_net")
        }
        Command::Answer { game, answer } => answer_command(&game, answer, cx),
        Command::Where => where_command(cx),
        Command::Picture { game, entry, out } => picture_command(&game, &entry, &out, cx),
        Command::GameFiles(_) => unreachable!("run_with_net runs game-files itself"),
        Command::ThreeDs(command) => threeds::execute(&command, cx),
        #[cfg(feature = "hub")]
        Command::Hub(_) => unreachable!("run_with_net runs hub itself"),
        // `run_with_net` serves the panel before it gets here.
        Command::Panel { .. } => Err(Error::Usage("panel runs as `save-relay panel`".into())),
    }
}

/// `save-relay panel`: serves until the process stops (SPEC.md M15). The token-free URL is
/// printed first: the `--json` envelope of `api::PanelData`, or a line of text. Each command the
/// page asks for runs through `run`, the same code as the command line.
fn panel_command(port: Option<u16>, open: bool, json: bool, stdout: &mut dyn Write) -> i32 {
    let out = std::cell::RefCell::new(stdout);
    let announce = |data: &api::PanelData| {
        let line = if json {
            api::success("panel", data)
        } else {
            format!(
                "Save Relay panel: {}\nClose this window or press Ctrl+C to stop.",
                data.url
            )
        };
        let mut sink = out.borrow_mut();
        let _ = writeln!(sink, "{line}");
    };
    let run_line = |args: &[String], mut stdin: &[u8]| -> (i32, Vec<u8>) {
        let mut captured = Vec::new();
        let code = run(args, &mut stdin, &mut captured);
        (code, captured)
    };
    match crate::panel::serve(port, open, &announce, &run_line) {
        Ok(()) => 0,
        Err(error) => {
            let mut sink = out.borrow_mut();
            print_failure(&mut *sink, json, "panel", &error)
        }
    }
}

/// `wrap`: start the game, synced around it when that can be done. The game is never refused:
/// a setup or game problem is a note on standard error and an unsynced start. Nothing goes to
/// standard output, so the game's own output is the only output. The exit code is the game's.
fn wrap_command(
    explicit: Option<&str>,
    manifest: Option<&PathBuf>,
    saves_dir: Option<&PathBuf>,
    command: &[String],
    cx: &Context,
) -> i32 {
    let env = |name: &str| std::env::var(name).ok();
    let app_id = steam::app_id_from_env(&env);
    let id = match wrap::game_id(explicit, &env) {
        Ok(id) => id,
        Err(error) => return start_unsynced(Some(&error), command),
    };
    let config = match load_config(cx) {
        Ok(config) => config,
        Err(error) => return start_unsynced(Some(&error), command),
    };
    let arg = GameArg {
        id: id.clone(),
        manifest: manifest.cloned(),
        saves_dir: saves_dir.cloned(),
    };
    let target = match wrap_game(&arg, app_id, cx) {
        Ok(target) => target,
        Err(error) => return start_unsynced(Some(&error), command),
    };
    let mirror_config = match cx.store.load_mirror() {
        Ok(mirror_config) => mirror_config,
        Err(error) => return start_unsynced(Some(&error), command),
    };
    let scratch = if mirror_config.is_some() {
        let dir = mirror::scratch_dir(cx);
        if let Err(error) = std::fs::create_dir_all(&dir).map_err(Error::from) {
            return start_unsynced(Some(&error), command);
        }
        Some(dir)
    } else {
        None
    };
    // Set once the game has run, so a failure after it (a rotated token that cannot be stored)
    // is a note and never a second start of the game.
    let mut ran: Option<i32> = None;
    let pause = |secs: u64| std::thread::sleep(std::time::Duration::from_secs(secs));
    let synced =
        mirror::with_optional_mirror(cx, &config, mirror_config.as_ref(), |remote, secondary| {
            let engine = SyncEngine {
                config: &config,
                remote,
                secondary,
                mirror_unauthenticated: mirror_config.is_some() && secondary.is_none(),
                scratch: scratch.as_deref(),
                clock: cx.net.clock,
                game: &target,
                store: cx.store,
                id: &id,
            };
            ran = Some(wrap::run(&engine, cx.store, command, cx.net.clock, &pause));
            Ok(())
        });
    match ran {
        Some(code) => {
            // with_remote has now attempted to save any rotated refresh token. Keep that
            // storage inside the console handler's original 4.5 s cleanup budget.
            #[cfg(windows)]
            wrap::finish_console_cleanup();
            if let Err(error) = synced {
                eprintln!("save-relay: {error}");
            }
            code
        }
        None => start_unsynced(synced.as_ref().err(), command),
    }
}

/// Start the game without sync. A note says why (when there is a reason), then the game runs
/// with the command's standard streams. Its exit code, or 1 when it cannot start.
fn start_unsynced(reason: Option<&Error>, command: &[String]) -> i32 {
    if let Some(error) = reason {
        eprintln!("save-relay: {error}; the game starts without sync");
    }
    match wrap::run_child(command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("save-relay: {error}");
            1
        }
    }
}

/// The connection a `wrap` works through. A connection that cannot be made is a remote that
/// says why on every call (`FailedRemote`). Google Drive and Dropbox open their server inside
/// the command (`with_remote`), so they get no connection here.
fn wrap_remote(store: &LocalStore, creds: &dyn CredentialStore) -> Box<dyn Remote> {
    let remote: Result<Box<dyn Remote>> = match uses_service_tokens(store) {
        Ok(true) => Ok(Box::new(NoRemote)),
        Ok(false) => connection(store, creds)
            .and_then(|(config, secret)| connect(&config.server, &config.user, secret)),
        Err(error) => Err(error),
    };
    match remote {
        Ok(remote) => remote,
        Err(error) => Box::new(FailedRemote(error)),
    }
}

/// The game a `wrap` syncs: the manifest the person gave or remembered (`load_game`). With none,
/// and a Steam app id from the environment that the game id names, the ludusavi entry for it.
fn wrap_game(arg: &GameArg, app_id: Option<u32>, cx: &Context) -> Result<Game> {
    match load_game(arg, cx) {
        Err(Error::GameUnknown(_)) if arg.manifest.is_none() => match app_id {
            Some(app_id) if steam::game_id(app_id) == arg.id => ludusavi_game(arg, app_id, cx),
            _ => Err(Error::GameUnknown(arg.id.clone())),
        },
        other => other,
    }
}

/// The game for a Steam app with no manifest of the person's own: the ludusavi data, refreshed
/// when a week old. A failed refresh is a note; the data already cached still serves. The
/// located folder (or one the person gave with `--saves-dir`) and manifest are remembered so
/// later commands can load the wrapped game by id alone, unless the located folder is not on
/// disk yet.
fn ludusavi_game(arg: &GameArg, app_id: u32, cx: &Context) -> Result<Game> {
    let cache = ludusavi::Cache::new(&AppDirs::from_vars(cx.vars));
    if let Err(error) = cache.refresh(&*cx.net.transport, cx.now, false) {
        eprintln!("save-relay: ludusavi data not refreshed: {error}");
    }
    let (name, entry, facts) = ludusavi_lookup(app_id, cx, &cache)?;
    let located = match ludusavi_translate(&name, &entry, &facts) {
        Ok(located) => located,
        // `--saves-dir` is the person's word for where the saves are: when the data cannot
        // place the folder, that folder stands, with the entry's include rules under it.
        Err(Error::SaveLocationUnclear(_)) if arg.saves_dir.is_some() => {
            let saves_dir = arg.saves_dir.clone().unwrap_or_default();
            ludusavi::Located {
                manifest: ludusavi::manifest_for_folder(&name, &entry, &facts, &saves_dir)?,
                existed: saves_dir.exists(),
                saves_dir,
            }
        }
        Err(error) => return Err(error),
    };
    let existed = located.existed;
    let saves_dir = arg.saves_dir.clone().unwrap_or(located.saves_dir);
    // A folder that was not on disk when it was located is not remembered: the next launch
    // locates it again (the pull has made it by then, or the game has).
    if existed || arg.saves_dir.is_some() {
        cx.store.save_game(&GameRecord {
            manifest: located.manifest.clone(),
            saves_dir: Some(saves_dir.clone()),
        })?;
    }
    Ok(Game {
        manifest: located.manifest,
        saves_dir,
    })
}

/// The game's name and where its saves are, from the ludusavi data: the entry (`lookup`)
/// translated for this machine (`steam_facts`, `translate`).
fn ludusavi_located(
    app_id: u32,
    cx: &Context,
    cache: &ludusavi::Cache,
) -> Result<(String, ludusavi::Located)> {
    let (name, entry, facts) = ludusavi_lookup(app_id, cx, cache)?;
    let located = ludusavi_translate(&name, &entry, &facts)?;
    Ok((name, located))
}

/// The game's name, its ludusavi entry and this machine's facts about it.
fn ludusavi_lookup(
    app_id: u32,
    cx: &Context,
    cache: &ludusavi::Cache,
) -> Result<(String, ludusavi::Entry, Facts)> {
    let (name, entry) = cache.lookup(app_id)?;
    let facts = steam_facts(app_id, cx)?;
    Ok((name, entry, facts))
}

/// `ludusavi::translate` against the real disk.
fn ludusavi_translate(
    name: &str,
    entry: &ludusavi::Entry,
    facts: &Facts,
) -> Result<ludusavi::Located> {
    ludusavi::translate(
        name,
        entry,
        facts,
        &|path: &std::path::Path| path.exists(),
        &|path: &std::path::Path| path.is_dir(),
    )
}

/// The engine a `wrap` runs for one game: `sync::pull` and `sync::push` (or `mirror::run` when a
/// second cloud is configured, #776). Each call builds its own session with the time of that call,
/// so the push after the game is stamped with the exit time, not the launch time.
struct SyncEngine<'a> {
    config: &'a Config,
    remote: &'a dyn Remote,
    secondary: Option<&'a dyn Remote>,
    mirror_unauthenticated: bool,
    scratch: Option<&'a Path>,
    clock: Clock,
    game: &'a Game,
    store: &'a LocalStore,
    id: &'a str,
}

impl SyncEngine<'_> {
    fn session(&self) -> Result<Session<'_>> {
        Ok(Session {
            remote: self.remote,
            layout: Layout::new(&self.config.root)?,
            device: self.config.device.clone(),
            now: (self.clock)(),
        })
    }
}

impl wrap::Engine for SyncEngine<'_> {
    fn game(&self) -> &str {
        self.id
    }
    fn pull(&self, resolve: Option<Resolve>, anyway: bool) -> Result<SyncReport> {
        if let (Some(secondary), Some(scratch)) = (self.secondary, self.scratch) {
            let layout = Layout::new(&self.config.root)?;
            let pair = run::Pair {
                primary: self.remote,
                secondary,
            };
            let ctx = run::Ctx {
                layout: &layout,
                device: &self.config.device,
                now: (self.clock)(),
                game: self.game,
                store: self.store,
                scratch,
            };
            return Ok(run::pull_mirrored(&pair, &ctx, resolve, anyway)?.report);
        }
        let report = sync::pull(&self.session()?, self.game, self.store, resolve, anyway)?;
        if self.mirror_unauthenticated {
            let _ = self.store.mark_mirror_pending(self.id);
        }
        Ok(report)
    }
    fn push(&self, resolve: Option<Resolve>) -> Result<SyncReport> {
        if let (Some(secondary), Some(scratch)) = (self.secondary, self.scratch) {
            let layout = Layout::new(&self.config.root)?;
            let pair = run::Pair {
                primary: self.remote,
                secondary,
            };
            let ctx = run::Ctx {
                layout: &layout,
                device: &self.config.device,
                now: (self.clock)(),
                game: self.game,
                store: self.store,
                scratch,
            };
            return Ok(run::push_mirrored(&pair, &ctx, resolve)?.report);
        }
        let report = sync::push(&self.session()?, self.game, self.store, resolve)?;
        if self.mirror_unauthenticated {
            let _ = self.store.mark_mirror_pending(self.id);
        }
        Ok(report)
    }
}

/// The config of a machine that has been set up, or `Error::NotSetUp`.
fn load_config(cx: &Context) -> Result<Config> {
    cx.store.load_config()?.ok_or(Error::NotSetUp)
}

/// The config and the app password of a machine that has been set up; `Error::NotSetUp` when
/// either is missing. `run` calls this once to build the connection.
pub fn connection(store: &LocalStore, creds: &dyn CredentialStore) -> Result<(Config, Secret)> {
    let config = store.load_config()?.ok_or(Error::NotSetUp)?;
    let account = creds::account(&config.server, &config.user)?;
    let secret = creds.get(&account)?.ok_or(Error::NotSetUp)?;
    Ok((config, secret))
}

/// True when the config names Google Drive or Dropbox: their server is opened from the stored
/// sign-in (`with_remote`), not from an app password.
fn uses_service_tokens(store: &LocalStore) -> Result<bool> {
    match store.load_config()? {
        Some(config) => Ok(Service::from_server(&config.server)?.uses_oauth()),
        None => Ok(false),
    }
}

/// The server a command works on: the service the config names. Google Drive and Dropbox open
/// their backend from the stored sign-in (`service::open_with`); any other service is `cx.remote`.
/// A refresh token the service rotates during the command is stored the moment it is issued
/// (`service::storing_rotation`), and a store that refuses it fails the command with
/// `token_not_stored`, so the next command still has a valid one.
fn with_remote<T>(
    config: &Config,
    cx: &Context,
    body: impl FnOnce(&dyn Remote) -> Result<T>,
) -> Result<T> {
    if !Service::from_server(&config.server)?.uses_oauth() {
        return body(cx.remote);
    }
    let opened = service::open_with(
        config,
        cx.creds,
        cx.net.transport.clone(),
        cx.net.clock,
        &cx.net.clients,
    )?;
    service::storing_rotation(opened.tokens.as_ref(), config, cx.creds, || {
        body(&*opened.remote)
    })
}

fn session<'a>(config: &Config, remote: &'a dyn Remote, cx: &Context) -> Result<Session<'a>> {
    Ok(Session {
        remote,
        layout: Layout::new(&config.root)?,
        device: config.device.clone(),
        now: cx.now,
    })
}

/// Load the game (before any server call or file write), then remember it when `--manifest`
/// was given.
fn load_game(arg: &GameArg, cx: &Context) -> Result<Game> {
    let game = arg.load(cx.store, cx.platform, cx.vars)?;
    if arg.manifest.is_some() {
        let remembered = cx
            .store
            .load_game(&arg.id)?
            .and_then(|record| record.saves_dir);
        cx.store.save_game(&GameRecord {
            manifest: game.manifest.clone(),
            saves_dir: arg.saves_dir.clone().or(remembered),
        })?;
    }
    Ok(game)
}

/// `pull` and `push`. `anyway` is `pull --anyway` (M11): play past another machine's open-elsewhere
/// mark; a push decides without the mark and ignores it.
fn sync_command(
    command: &str,
    arg: &GameArg,
    resolve: Option<Resolve>,
    anyway: bool,
    cx: &Context,
) -> Result<Outcome> {
    let config = load_config(cx)?;
    let game = load_game(arg, cx)?;
    let mirror_config = cx.store.load_mirror()?;
    let (report, mirror_summary) = match &mirror_config {
        // X8, #776: with a second cloud, run through the mirror (X7), or degrade gracefully to
        // the primary when the second cloud has no usable stored credential.
        Some(mirror_config) => {
            let layout = Layout::new(&config.root)?;
            let scratch = mirror::scratch_dir(cx);
            std::fs::create_dir_all(&scratch)?;
            mirror::with_optional_mirror(cx, &config, Some(mirror_config), |primary, secondary| {
                match secondary {
                    Some(secondary) => {
                        let pair = run::Pair { primary, secondary };
                        let ctx = run::Ctx {
                            layout: &layout,
                            device: &config.device,
                            now: cx.now,
                            game: &game,
                            store: cx.store,
                            scratch: &scratch,
                        };
                        let mirrored = match command {
                            "pull" => run::pull_mirrored(&pair, &ctx, resolve, anyway)?,
                            "checkpoint" => run::checkpoint_mirrored(&pair, &ctx, resolve)?,
                            _ => run::push_mirrored(&pair, &ctx, resolve)?,
                        };
                        let summary = mirror::MirrorSummary::new(&mirrored);
                        Ok((mirrored.report, Some(summary)))
                    }
                    None => {
                        let s = session(&config, primary, cx)?;
                        let report = match command {
                            "pull" => sync::pull(&s, &game, cx.store, resolve, anyway)?,
                            "checkpoint" => sync::checkpoint(&s, &game, cx.store, resolve)?,
                            _ => sync::push(&s, &game, cx.store, resolve)?,
                        };
                        let _ = cx.store.mark_mirror_pending(&game.manifest.id);
                        Ok((report, Some(mirror::MirrorSummary::primary_pending())))
                    }
                }
            })?
        }
        None => {
            let report = with_remote(&config, cx, |remote| {
                let s = session(&config, remote, cx)?;
                match command {
                    "pull" => sync::pull(&s, &game, cx.store, resolve, anyway),
                    "checkpoint" => sync::checkpoint(&s, &game, cx.store, resolve),
                    _ => sync::push(&s, &game, cx.store, resolve),
                }
            })?;
            (report, None)
        }
    };
    // A checkpoint is `push --checkpoint`: its text and envelope are the push's.
    let command = if command == "checkpoint" {
        "push"
    } else {
        command
    };
    let mut text = sync_text(command, &arg.id, &report);
    if let (Some(summary), Some(mirror_config)) = (&mirror_summary, &mirror_config) {
        let primary = Service::from_server(&config.server)?.label();
        let secondary = Service::from_server(&mirror_config.server)?.label();
        text.push('\n');
        text.push_str(&summary.line(primary, secondary));
    }
    let code = api::exit_code_for(report.sync.action);
    let data = mirror::MirroredSync::new(&report, mirror_summary);
    Ok(outcome(command, &data, text, code))
}

/// `remark <game>` (#504): retry the open-elsewhere mark a checkpoint could not write back. The
/// game id alone is used; when the mark-waiting flag is not set `sync::remark` touches no server.
fn remark_command(game: &str, cx: &Context) -> Result<Outcome> {
    let config = load_config(cx)?;
    let mirror_config = cx.store.load_mirror()?;
    let layout = Layout::new(&config.root)?;
    let result =
        mirror::with_optional_mirror(cx, &config, mirror_config.as_ref(), |primary, secondary| {
            match secondary {
                Some(secondary) => {
                    let pair = run::Pair { primary, secondary };
                    run::remark_mirrored(&pair, &layout, &config.device, cx.now, game, cx.store)
                }
                None => {
                    let s = session(&config, primary, cx)?;
                    sync::remark(&s, game, cx.store)
                }
            }
        })?;
    let data = api::RemarkData {
        outcome: match result {
            sync::RemarkOutcome::NotWaiting => api::RemarkOutcome::NothingToDo,
            sync::RemarkOutcome::Kept => api::RemarkOutcome::Kept,
            sync::RemarkOutcome::Elsewhere => api::RemarkOutcome::Elsewhere,
            sync::RemarkOutcome::MovedOn => api::RemarkOutcome::MovedOn,
        },
    };
    let text = match data.outcome {
        api::RemarkOutcome::NothingToDo => "No mark is waiting.".to_string(),
        api::RemarkOutcome::Kept => "Wrote this device's open-elsewhere mark.".to_string(),
        api::RemarkOutcome::Elsewhere => {
            "Another device has the game open; its mark was left alone.".to_string()
        }
        api::RemarkOutcome::MovedOn => {
            "Another device pushed a newer revision; no mark was written.".to_string()
        }
    };
    Ok(outcome("remark", &data, text, 0))
}

/// `forget <game>` (#637): remove this machine's local records for one game. The `<game>` is the
/// record key verbatim. The per-game lock is taken first; a held lock is `Error::Busy` (exit 1)
/// and changes nothing. On success the lock file is removed best effort.
fn forget_command(game: &str, cx: &Context) -> Result<Outcome> {
    if !is_game_id(game) {
        return Err(Error::Usage(format!(
            "<game> must be 1-64 lowercase letters, digits, or hyphens, not '{}'",
            game
        )));
    }
    let data_dir = cx.store.dirs().data.clone();
    let removed = {
        let guard = crate::lock::acquire_with_wait(&data_dir, game, std::time::Duration::ZERO)?;
        let removed = cx.store.forget_game(game)?;
        drop(guard);
        removed
    };
    let _ = std::fs::remove_file(crate::lock::path(&data_dir, game));
    let data = api::ForgetData {
        game: game.to_string(),
        removed,
    };
    let text = if data.removed.is_empty() {
        format!("No local records for {game}.")
    } else {
        format!(
            "Forgot local records for {game}: {}.",
            data.removed.join(", ")
        )
    };
    Ok(outcome("forget", &data, text, 0))
}

/// `status`'s `mirror`: the second cloud's service, its user and whether its token is in the
/// credential store. Never a token or secret.
#[derive(Debug, Clone, Serialize)]
struct MirrorStatus {
    /// The service key, `gdrive` or `dropbox`.
    service: String,
    user: String,
    signed_in: bool,
}

/// The per-game `status` data: `StatusData`'s fields plus `mirror` (`null` when there is none).
#[derive(Serialize)]
struct StatusReport<'a> {
    #[serde(flatten)]
    status: &'a api::StatusData,
    mirror: Option<MirrorStatus>,
}

/// The second cloud named by `status`, or `None` when no `mirror.json` is recorded. Its token is
/// looked up in the credential store only to answer `signed_in`; no secret ever leaves it.
fn mirror_status(cx: &Context) -> Result<Option<MirrorStatus>> {
    let Some(mirror) = cx.store.load_mirror()? else {
        return Ok(None);
    };
    let service = Service::from_server(&mirror.server)?;
    let signed_in = match service {
        Service::Nextcloud => false,
        _ => cx
            .creds
            .get(&service::token_account(service, &mirror.user)?)?
            .is_some(),
    };
    Ok(Some(MirrorStatus {
        service: service.key().to_string(),
        user: mirror.user,
        signed_in,
    }))
}

fn status(arg: &GameArg, cx: &Context) -> Result<Outcome> {
    let config = load_config(cx)?;
    let game = load_game(arg, cx)?;
    let service = Service::from_server(&config.server)?;
    let mirror_cfg = cx.store.load_mirror()?;
    let mut data =
        mirror::with_optional_mirror(cx, &config, mirror_cfg.as_ref(), |primary, secondary| {
            let s_primary = session(&config, primary, cx)?;
            let primary_status = sync::status(&s_primary, &game, cx.store)?;
            if primary_status.reachable {
                return Ok(primary_status);
            }
            let Some(secondary) = secondary else {
                return Ok(primary_status);
            };
            let s_secondary = session(&config, secondary, cx)?;
            match sync::status(&s_secondary, &game, cx.store) {
                Ok(sec_status) if sec_status.reachable => Ok(sec_status),
                Ok(_) => Ok(primary_status),
                Err(error) if mirror::secondary_cred_unavailable(&error) => Ok(primary_status),
                Err(error) => Err(error),
            }
        })?;
    data.service = service.key().to_string();
    let mirror = mirror_status(cx)?;
    let mut text = format!("Service: {}", service.label());
    if let Some(mirror) = &mirror {
        text.push_str(&format!(
            "\nMirror: {} ({})",
            Service::parse(&mirror.service)?.label(),
            mirror.user
        ));
    }
    text.push_str(&format!("\n{}", data.message));
    if let Some(server) = &data.server {
        text.push_str(&format!("\nServer: {}", side_text(server)));
    }
    if let Some(local) = &data.local {
        text.push_str(&format!("\nThis machine: {}", side_text(local)));
    }
    let report = StatusReport {
        status: &data,
        mirror,
    };
    Ok(outcome("status", &report, text, 0))
}

fn history(game: &str, cx: &Context) -> Result<Outcome> {
    let config = load_config(cx)?;
    let mirror_cfg = cx.store.load_mirror()?;
    let data =
        mirror::with_optional_mirror(cx, &config, mirror_cfg.as_ref(), |primary, secondary| {
            let s = session(&config, primary, cx)?;
            match sync::history(&s, game) {
                Err(primary_err @ Error::Unreachable(_)) => match secondary {
                    Some(sec) => match sync::history(&session(&config, sec, cx)?, game) {
                        Err(err) if mirror::secondary_cred_unavailable(&err) => Err(primary_err),
                        other => other,
                    },
                    None => Err(primary_err),
                },
                other => other,
            }
        })?;
    let text = history_text(&data);
    Ok(outcome("history", &data, text, 0))
}

fn repair_command(
    game: &str,
    yes: bool,
    json: bool,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    cx: &Context,
) -> i32 {
    let result = (|| -> Result<Outcome> {
        let config = load_config(cx)?;
        let preview = with_remote(&config, cx, |remote| {
            sync::repair_with_store(&session(&config, remote, cx)?, game, false, cx.store)
        })?;
        let eligible = preview
            .markers
            .iter()
            .any(|m| m.status == "releasable" || m.status == "releasable_set_aside")
            || preview
                .claim_recovery
                .as_deref()
                .is_some_and(|message| message.starts_with("missing Drive claim "));
        let approved = if yes {
            true
        } else if json || !eligible {
            false
        } else {
            let prompt = if preview
                .claim_recovery
                .as_deref()
                .is_some_and(|message| message.starts_with("missing Drive claim "))
            {
                "Apply eligible repair? Drive claim recovery requires sync stopped on every other device; it changes claim metadata only and preserves state bytes. [y/N] "
            } else {
                "Release eligible revision claim(s)? A complete entry is moved to set-aside/ first, never deleted. [y/N] "
            };
            eprint!("{} {}", preview.message, prompt);
            let mut answer = String::new();
            let mut byte = [0u8; 1];
            while stdin.read(&mut byte)? == 1 && byte[0] != b'\n' {
                if byte[0].is_ascii() {
                    answer.push(byte[0] as char);
                }
            }
            answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes")
        };
        let data = if approved && eligible {
            with_remote(&config, cx, |remote| {
                sync::repair_with_store(&session(&config, remote, cx)?, game, true, cx.store)
            })?
        } else {
            preview
        };
        let text = data.message.clone();
        Ok(outcome("repair", &data, text, 0))
    })();
    match result {
        Ok(done) => {
            let _ = writeln!(stdout, "{}", if json { done.json } else { done.text });
            done.code
        }
        Err(error) => print_failure(stdout, json, "repair", &error),
    }
}

fn restore(arg: &GameArg, entry: &str, cx: &Context) -> Result<Outcome> {
    let config = load_config(cx)?;
    let game = load_game(arg, cx)?;
    let mirror_cfg = cx.store.load_mirror()?;
    let data = match &mirror_cfg {
        Some(mirror_cfg) => {
            let layout = Layout::new(&config.root)?;
            let scratch = mirror::scratch_dir(cx);
            std::fs::create_dir_all(&scratch)?;
            mirror::with_optional_mirror(cx, &config, Some(mirror_cfg), |primary, secondary| {
                match secondary {
                    Some(secondary) => {
                        let pair = run::Pair { primary, secondary };
                        let ctx = run::Ctx {
                            layout: &layout,
                            device: &config.device,
                            now: cx.now,
                            game: &game,
                            store: cx.store,
                            scratch: &scratch,
                        };
                        Ok(run::restore_mirrored(&pair, &ctx, entry)?.report)
                    }
                    None => {
                        let s = session(&config, primary, cx)?;
                        let restored = sync::restore(&s, &game, cx.store, entry)?;
                        let _ = cx.store.mark_mirror_pending(&game.manifest.id);
                        Ok(restored)
                    }
                }
            })?
        }
        None => with_remote(&config, cx, |remote| {
            let s = session(&config, remote, cx)?;
            sync::restore(&s, &game, cx.store, entry)
        })?,
    };
    let mut text = data.message.clone();
    if let Some(backup) = &data.backup {
        text.push_str(&format!(
            "\nYour local changes were kept first as {backup}."
        ));
    }
    Ok(outcome("restore", &data, text, 0))
}

fn picture_command(
    game: &str,
    entry: &str,
    out: &std::path::Path,
    cx: &Context,
) -> Result<Outcome> {
    let config = load_config(cx)?;
    let mirror_cfg = cx.store.load_mirror()?;
    let data =
        mirror::with_optional_mirror(cx, &config, mirror_cfg.as_ref(), |primary, secondary| {
            let s = session(&config, primary, cx)?;
            match sync::picture(&s, game, entry, out) {
                Err(primary_err @ (Error::Unreachable(_) | Error::NotFound(_))) => {
                    match secondary {
                        Some(sec) => {
                            match sync::picture(&session(&config, sec, cx)?, game, entry, out) {
                                Ok(pic) => Ok(pic),
                                Err(sec_err)
                                    if mirror::secondary_cred_unavailable(&sec_err)
                                        || matches!(primary_err, Error::NotFound(_)) =>
                                {
                                    Err(primary_err)
                                }
                                Err(sec_err) => Err(sec_err),
                            }
                        }
                        None => Err(primary_err),
                    }
                }
                other => other,
            }
        })?;
    let text = format!("Saved the picture of {entry} to {}.", data.path);
    Ok(outcome("picture", &data, text, 0))
}

fn where_command(cx: &Context) -> Result<Outcome> {
    let config = load_config(cx)?;
    let games = cx.store.list_games()?;
    let mirror_cfg = cx.store.load_mirror()?;
    let mut data =
        mirror::with_optional_mirror(cx, &config, mirror_cfg.as_ref(), |primary, secondary| {
            let s = session(&config, primary, cx)?;
            match sync::where_open(&s, &games) {
                Err(primary_err @ Error::Unreachable(_)) => match secondary {
                    Some(sec) => match sync::where_open(&session(&config, sec, cx)?, &games) {
                        Err(err) if mirror::secondary_cred_unavailable(&err) => Err(primary_err),
                        other => other,
                    },
                    None => Err(primary_err),
                },
                other => other,
            }
        })?;
    // K6: the safety copies are this machine's, so they are read here, not from the server;
    // best effort: an unreadable safety folder lists none.
    for row in &mut data.games {
        row.safety_copies = cx
            .store
            .safety_copies(&row.game)
            .unwrap_or_default()
            .iter()
            .map(|dir| dir.display().to_string())
            .collect();
    }
    let text = where_text(&data);
    Ok(outcome("where", &data, text, 0))
}

/// `answer <game> <answer>` (M12): record an answer for a waiting `wrap`, or resolve a late
/// answer immediately when no `wrap` is waiting.
fn answer_command(game: &str, answer: Answer, cx: &Context) -> Result<Outcome> {
    if cx.store.load_pending(game)?.is_none() {
        return Err(Error::NoPendingChoice(game.into()));
    }
    let waiting = cx.store.is_waiting(game)?;
    let loaded = if waiting {
        None
    } else {
        match cx.store.load_config()? {
            Some(config) => {
                let saves_dir = cx
                    .store
                    .load_game(game)?
                    .and_then(|record| record.saves_dir);
                let arg = GameArg {
                    id: game.into(),
                    manifest: None,
                    saves_dir,
                };
                Some((config, load_game(&arg, cx)?))
            }
            None => None,
        }
    };
    let choice = pending::answer(cx.store, game, answer)?;
    if waiting || loaded.is_none() {
        let message = answer_text(&choice.game, answer);
        let data = AnswerData {
            game: choice.game,
            kind: choice.kind,
            answer,
            message: message.clone(),
        };
        return Ok(outcome("answer", &data, message, 0));
    }

    let (config, game_data) = loaded.expect("late answers loaded their game and config");
    let (resolve, anyway) = match answer {
        Answer::KeepServer => (Some(Resolve::KeepServer), false),
        Answer::KeepLocal => (Some(Resolve::KeepLocal), false),
        Answer::PlayAnyway => (None, true),
        Answer::Wait => (None, false),
    };
    let mirror_cfg = cx.store.load_mirror()?;
    let report = match &mirror_cfg {
        Some(mirror_cfg) => {
            let layout = Layout::new(&config.root)?;
            let scratch = mirror::scratch_dir(cx);
            std::fs::create_dir_all(&scratch)?;
            mirror::with_optional_mirror(cx, &config, Some(mirror_cfg), |primary, secondary| {
                match secondary {
                    Some(secondary) => {
                        let pair = run::Pair { primary, secondary };
                        let ctx = run::Ctx {
                            layout: &layout,
                            device: &config.device,
                            now: cx.now,
                            game: &game_data,
                            store: cx.store,
                            scratch: &scratch,
                        };
                        Ok(run::pull_mirrored(&pair, &ctx, resolve, anyway)?.report)
                    }
                    None => {
                        let s = session(&config, primary, cx)?;
                        let r = sync::pull(&s, &game_data, cx.store, resolve, anyway)?;
                        let _ = cx.store.mark_mirror_pending(&game_data.manifest.id);
                        Ok(r)
                    }
                }
            })?
        }
        None => with_remote(&config, cx, |remote| {
            let s = session(&config, remote, cx)?;
            sync::pull(&s, &game_data, cx.store, resolve, anyway)
        })?,
    };
    let message = if let Some(pending) = wrap::choice_for(game, &report, cx.now) {
        cx.store.save_pending(&pending)?;
        format!(
            "Still unresolved for {game}: {} The choice remains pending.",
            report.sync.message
        )
    } else {
        cx.store.clear_pending(game)?;
        format!(
            "Applied {} for {game}: {}",
            answer.key(),
            report.sync.message
        )
    };
    let data = AnswerData {
        game: choice.game,
        kind: choice.kind,
        answer,
        message: message.clone(),
    };
    let code = api::exit_code_for(report.sync.action);
    Ok(outcome("answer", &data, message, code))
}

/// What `answer` says back: the answer on record, and what the waiting `wrap` does with it.
fn answer_text(game: &str, answer: Answer) -> String {
    let effect = match answer {
        Answer::KeepServer => "the server's saves win the conflict",
        Answer::KeepLocal => "this machine's saves win the conflict",
        Answer::PlayAnyway => "the game starts past the open-elsewhere mark",
        Answer::Wait => "the game waits until the open-elsewhere mark clears",
    };
    format!("Recorded {} for {game}: {effect}.", answer.key())
}

/// Report saved configuration without contacting a service. It reads the credential store only to
/// answer the second cloud's `signed_in`.
fn global_status(cx: &Context) -> Result<Outcome> {
    let config = cx.store.load_config()?;
    let mirror = mirror_status(cx)?;
    let data = match config {
        Some(config) => {
            serde_json::json!({"configured": true, "service": Service::from_server(&config.server)?.key(), "account": config.user, "mirror": mirror})
        }
        None => {
            serde_json::json!({"configured": false, "service": null, "account": null, "mirror": mirror})
        }
    };
    Ok(outcome("status", &data, data.to_string(), 0))
}

/// Remove saved credentials before removing configuration, allowing a failed deletion to be retried.
/// The credential-store accounts this machine's sign-in may be filed under: the saved config's,
/// the second cloud's, and the pending sign-ins of Google Drive and Dropbox.
fn sign_in_accounts(cx: &Context) -> Result<BTreeSet<String>> {
    let mut accounts = BTreeSet::new();
    if let Some(config) = cx.store.load_config()? {
        accounts.extend(service::credential_accounts(&config)?);
    }
    if let Some(mirror) = cx.store.load_mirror()? {
        accounts.extend(mirror_accounts(&mirror)?);
    }
    for service in [Service::Gdrive, Service::Dropbox] {
        accounts.insert(service::pending_account(service));
    }
    Ok(accounts)
}

/// Revoke every OAuth token this machine still holds for the sign-out (K20), both the configured
/// service's and the game-files copy "turn off save sync" kept: `"revoked"` when the provider
/// accepted at least one and none failed, `"failed"` when any did not, and `"not_applicable"`
/// when there was nothing to revoke (Nextcloud, no records, no stored token, or a store that does
/// not read). A token held under both records is revoked once. Best effort: the sign-out carries
/// on whatever this answers.
fn revoke_on_sign_out(cx: &Context) -> &'static str {
    let mut tokens: Vec<(Service, Secret)> = Vec::new();

    // The configured sign-in, when it is an OAuth service that still has its token stored.
    if let Some(config) = cx.store.load_config().ok().flatten() {
        if let Ok(service) = Service::from_server(&config.server) {
            if service.uses_oauth() {
                if let Ok(account) = service::token_account(service, &config.user) {
                    if let Ok(Some(token)) = cx.creds.get(&account) {
                        remember_token(&mut tokens, service, token);
                    }
                }
            }
        }
    }

    // The second cloud's sign-in, when it is an OAuth service that still has its token stored.
    if let Some(mirror) = cx.store.load_mirror().ok().flatten() {
        if let Ok(service) = Service::from_server(&mirror.server) {
            if service.uses_oauth() {
                if let Ok(account) = service::token_account(service, &mirror.user) {
                    if let Ok(Some(token)) = cx.creds.get(&account) {
                        remember_token(&mut tokens, service, token);
                    }
                }
            }
        }
    }

    // The game-files copy kept by "turn off save sync", when the service uses OAuth.
    if let Some(setup) = cx.store.load_game_files_setup().ok().flatten() {
        if let Ok(service) = Service::from_server(&setup.server) {
            if service.uses_oauth() {
                if let Ok(account) = service::game_files_account(service, &setup.user) {
                    if let Ok(Some(token)) = cx.creds.get(&account) {
                        remember_token(&mut tokens, service, token);
                    }
                }
            }
        }
    }

    if tokens.is_empty() {
        return "not_applicable";
    }
    let mut revoked = false;
    let mut failed = false;
    for (service, token) in &tokens {
        match oauth::revoke(*service, token, cx.net.transport.as_ref()) {
            Ok(()) => revoked = true,
            Err(_) => failed = true,
        }
    }
    if failed {
        "failed"
    } else if revoked {
        "revoked"
    } else {
        "not_applicable"
    }
}

/// Add `token` for `service` to the sign-out's tokens unless the same service's token is already
/// there, so a secret kept under both the sync and game-files records is revoked once.
fn remember_token(tokens: &mut Vec<(Service, Secret)>, service: Service, token: Secret) {
    let known = tokens
        .iter()
        .any(|(known_service, known_token)| *known_service == service && *known_token == token);
    if !known {
        tokens.push((service, token));
    }
}

fn sign_out(cx: &Context) -> Result<Outcome> {
    let revocation = revoke_on_sign_out(cx);
    let mut leftover: Vec<String> = Vec::new();
    for account in sign_in_accounts(cx)? {
        if cx.creds.delete(&account).is_err() {
            leftover.push(account);
        }
    }
    if let Some(account) = clear_game_files_sign_in(cx.store, cx.creds)? {
        leftover.push(account);
    }
    if !leftover.is_empty() {
        return Err(Error::Credentials(format!(
            "signed out, but the {} credential store still holds: {}",
            cx.creds.kind(),
            leftover.join(", ")
        )));
    }
    cx.store.clear_config()?;
    cx.store.clear_mirror()?;
    cx.store.clear_all_mark_waiting()?;
    Ok(outcome(
        "sign-out",
        &serde_json::json!({ "revocation": revocation }),
        "Signed out.".into(),
        0,
    ))
}

/// `sign-out --mirror`: end only the second cloud. The primary's config, token and pending
/// sign-in stay. The mirror's token, Google client kind and pending sign-in go, then
/// `mirror.json`. Nothing there is fine: the command still removes a stray `mirror.json`.
fn sign_out_mirror(cx: &Context) -> Result<Outcome> {
    let Some(mirror) = cx.store.load_mirror()? else {
        return Ok(outcome(
            "sign-out",
            &serde_json::json!({ "revocation": "not_applicable" }),
            "No second cloud is set up.".into(),
            0,
        ));
    };
    let revocation = revoke_mirror(cx, &mirror);
    let mut leftover: Vec<String> = Vec::new();
    for account in mirror_accounts(&mirror)? {
        if cx.creds.delete(&account).is_err() {
            leftover.push(account);
        }
    }
    if !leftover.is_empty() {
        return Err(Error::Credentials(format!(
            "the second cloud is signed out, but the {} credential store still holds: {}",
            cx.creds.kind(),
            leftover.join(", ")
        )));
    }
    cx.store.clear_mirror()?;
    Ok(outcome(
        "sign-out",
        &serde_json::json!({ "revocation": revocation }),
        "Signed out of the second cloud.".into(),
        0,
    ))
}

/// Revoke the second cloud's token at the provider, best effort (K20): `"revoked"`, `"failed"` or
/// `"not_applicable"`, the same words the plain sign-out uses.
fn revoke_mirror(cx: &Context, mirror: &MirrorConfig) -> &'static str {
    let Ok(service) = Service::from_server(&mirror.server) else {
        return "not_applicable";
    };
    if !service.uses_oauth() {
        return "not_applicable";
    }
    let Ok(account) = service::token_account(service, &mirror.user) else {
        return "not_applicable";
    };
    let Ok(Some(token)) = cx.creds.get(&account) else {
        return "not_applicable";
    };
    match oauth::revoke(service, &token, cx.net.transport.as_ref()) {
        Ok(()) => "revoked",
        Err(_) => "failed",
    }
}

/// "Turn off save sync": stop syncing and forget the sync setup, but first keep a small
/// game-files setup record and a game-files account holding a copy of the secret, so game
/// installs keep working. `sign-out` ends both. A store that cannot delete a secret does not
/// leave a false success: a `FileStore` keeps only the game-files account (or, when the file
/// does not read, the whole file goes), and any other store answers an error naming what is
/// left, but only after everything else was done.
fn sync_off(cx: &Context) -> Result<Outcome> {
    let Some(config) = cx.store.load_config()? else {
        return Ok(sync_off_outcome());
    };
    let service = Service::from_server(&config.server)?;

    // Copy the sync secret, and for Drive the client kind, into the game-files account and
    // record. Every read is best effort: a credential file that does not read still turns off.
    let secret_account = match service {
        Service::Nextcloud => creds::account(&config.server, &config.user).ok(),
        _ => service::token_account(service, &config.user).ok(),
    };
    let secret = secret_account.and_then(|account| cx.creds.get(&account).ok().flatten());
    let client_kind = if service == Service::Gdrive {
        cx.creds
            .get(&service::google_client_account(&config.user))
            .ok()
            .flatten()
            .map(|kind| kind.expose().to_string())
    } else {
        None
    };
    let game_account = service::game_files_account(service, &config.user).ok();
    let copied = match (&secret, &game_account) {
        (Some(secret), Some(account)) => cx.creds.set(account, secret).is_ok(),
        _ => false,
    };
    if copied {
        cx.store.save_game_files_setup(&GameFilesSetup {
            server: config.server.clone(),
            user: config.user.clone(),
            client_kind,
        })?;
    }

    // Delete the sync accounts. A failure keeps the game-files account where the store can; a
    // file that does not read is removed whole, so sync still turns off.
    let accounts = service::credential_accounts(&config)?;
    let mut failed: Vec<String> = Vec::new();
    for account in &accounts {
        if cx.creds.delete(account).is_err() {
            failed.push(account.clone());
        }
    }
    let mut leftover: Vec<String> = Vec::new();
    if !failed.is_empty() {
        let kept = match &game_account {
            Some(account) => cx.creds.retain(&[account.as_str()]),
            None => cx.creds.retain(&[]),
        };
        if kept.is_err() && cx.creds.remove_file().is_err() {
            leftover = failed;
        }
    }

    cx.store.clear_config()?;
    cx.store.clear_all_push_waiting()?;
    cx.store.clear_all_mark_waiting()?;
    cx.store.clear_all_sessions()?;
    cx.store.clear_all_pending()?;

    if !leftover.is_empty() {
        return Err(Error::Credentials(format!(
            "save sync is off, but the {} credential store still holds: {}",
            cx.creds.kind(),
            leftover.join(", ")
        )));
    }
    Ok(sync_off_outcome())
}

fn sync_off_outcome() -> Outcome {
    outcome(
        "sync-off",
        &serde_json::json!({}),
        "Sync is off. Game installs still work.".into(),
        0,
    )
}

/// A new sign-in, or a sign-out, replaces what "turn off save sync" kept for game installs: the
/// record's game-files account and the record. The delete is best effort, like ACNH's
/// `signedIn`; the record is cleared regardless, and the account whose delete failed is
/// returned, if any.
fn clear_game_files_sign_in(
    store: &LocalStore,
    creds: &dyn CredentialStore,
) -> Result<Option<String>> {
    let mut leftover = None;
    if let Some(setup) = store.load_game_files_setup()? {
        if let Ok(service) = Service::from_server(&setup.server) {
            if let Ok(account) = service::game_files_account(service, &setup.user) {
                if creds.delete(&account).is_err() {
                    leftover = Some(account);
                }
            }
        }
    }
    store.clear_game_files_setup()?;
    Ok(leftover)
}

/// Switching service or account starts fresh (docs/adr/0002-storage-backends.md): the credentials
/// of the config being replaced are deleted, nothing is moved. The same server and user keep what
/// is stored (a new password or refresh token replaces it).
fn forget_other_sign_in(
    store: &LocalStore,
    creds: &dyn CredentialStore,
    server: &str,
    user: &str,
) -> Result<()> {
    if let Some(old) = store.load_config()? {
        if old.server != server || old.user != user {
            for account in service::credential_accounts(&old)? {
                creds.delete(&account)?;
            }
        }
    }
    Ok(())
}

/// Every credential-store account a mirror's sign-in lives under: the refresh token, the Google
/// client kind (Drive only) and any pending sign-in.
fn mirror_accounts(mirror: &MirrorConfig) -> Result<Vec<String>> {
    let service = Service::from_server(&mirror.server)?;
    Ok(match service {
        Service::Gdrive => vec![
            service::token_account(service, &mirror.user)?,
            service::google_client_account(&mirror.user),
            service::pending_account(service),
        ],
        Service::Dropbox => vec![
            service::token_account(service, &mirror.user)?,
            service::pending_account(service),
        ],
        Service::Nextcloud => Vec::new(),
    })
}

/// The mirror's equivalent of `forget_other_sign_in`: replacing the second cloud with a different
/// service or account deletes the old sign-in's credentials, nothing is moved.
fn forget_other_mirror_sign_in(
    store: &LocalStore,
    creds: &dyn CredentialStore,
    server: &str,
    user: &str,
) -> Result<()> {
    if let Some(old) = store.load_mirror()? {
        if old.server != server || old.user != user {
            for account in mirror_accounts(&old)? {
                creds.delete(&account)?;
            }
        }
    }
    Ok(())
}

/// `setup` for Nextcloud: the app password is the first line of `stdin`. The login is checked
/// before anything is stored, so a wrong password leaves the machine as it was.
fn setup(
    server: &str,
    user: &str,
    device: Option<&str>,
    root: &str,
    stdin: &mut dyn Read,
    cx: &Context,
) -> Result<Outcome> {
    let password = read_first_line(stdin)?;
    let account = creds::account(server, user)?;
    let layout = Layout::new(root)?;
    let device = layout::device_slug(&match device {
        Some(name) => name.to_string(),
        None => default_device_name(),
    });

    cx.remote.list("")?;
    remote::ensure_dir(cx.remote, layout.root())?;
    forget_other_sign_in(cx.store, cx.creds, server, user)?;
    clear_game_files_sign_in(cx.store, cx.creds)?;
    cx.creds.set(&account, &password)?;
    let config = Config {
        format: local::FORMAT,
        server: server.to_string(),
        user: user.to_string(),
        root: layout.root().to_string(),
        device,
    };
    cx.store.save_config(&config)?;

    let data = SetupData {
        service: NEXTCLOUD.to_string(),
        server: config.server.clone(),
        user: config.user.clone(),
        device: config.device.clone(),
        root: config.root.clone(),
        credential_store: cx.creds.kind().to_string(),
    };
    let mut text = format!(
        "Set up: this machine ({}) syncs through {} as {}, in the folder '{}'.\nThe app password is stored in the {} credential store.",
        data.device, data.server, data.user, data.root, data.credential_store
    );
    if let Some(warning) = webdav::http_warning(server) {
        text.push('\n');
        text.push_str(&warning);
    }
    Ok(outcome("setup", &data, text, 0))
}

/// Whether a `setup` sign-in sets up the primary cloud (`config.json`) or the second cloud
/// (`mirror.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupTarget {
    Primary,
    Mirror,
}

/// `setup --service gdrive|dropbox`, in the three shapes of `SignInStep`: the browser (the
/// loopback redirect), `--no-browser` (a `SignInPrompt`; the sign-in waits in the credential store)
/// and `--finish` (completes it; Dropbox's code is the first line of `stdin`). In Game Mode the
/// browser step becomes the code step. Nothing is set up until the sign-in and the account's
/// folder both succeed. With `SetupTarget::Mirror` the primary must already be set up and be a
/// different service; the primary's root and device are used and `config.json` is not touched.
fn setup_service(
    service: Service,
    device: Option<&str>,
    root: &str,
    step: SignInStep,
    stdin: &mut dyn Read,
    cx: &Context,
    target: SetupTarget,
) -> Result<Outcome> {
    let primary = match target {
        SetupTarget::Primary => None,
        SetupTarget::Mirror => {
            let primary = cx.store.load_config()?.ok_or_else(|| {
                Error::Usage(
                    "set up the primary cloud first: save-relay setup --service gdrive|dropbox"
                        .into(),
                )
            })?;
            if Service::from_server(&primary.server)? == service {
                return Err(Error::Usage(
                    "the second cloud must be a different service".into(),
                ));
            }
            Some(primary)
        }
    };
    let root = match &primary {
        Some(primary) => primary.root.clone(),
        None => root.to_string(),
    };
    let layout = Layout::new(&root)?;
    let device = layout::device_slug(&match device {
        Some(name) => name.to_string(),
        None => default_device_name(),
    });
    let step = if step == SignInStep::Browser && cx.net.game_mode {
        SignInStep::Code
    } else {
        step
    };
    let (client, kind) = sign_in_client(service, step, &cx.net.clients)?;
    let provider = oauth::provider(service)
        .ok_or_else(|| Error::Usage("this service does not sign in with OAuth".into()))?;
    let transport: &dyn Transport = &*cx.net.transport;
    let clock = cx.net.clock;

    match step {
        SignInStep::Code => {
            let pending = oauth::start_code(provider, client, transport, clock())?;
            cx.creds
                .set(&service::pending_account(service), &pending.to_secret())?;
            let data = SignInPrompt {
                service: service.key().to_string(),
                url: pending.url.clone(),
                code: pending.user_code.clone(),
                expires_at: stamp::rfc3339(pending.expires_at),
                message: sign_in_message(service, &pending),
            };
            let text = data.message.clone();
            Ok(outcome("setup", &data, text, 0))
        }
        SignInStep::Browser => {
            let tokens =
                oauth::sign_in_browser(provider, client, transport, cx.net.open_browser, clock)
                    .map_err(sign_in_refused)?;
            finish_setup(FinishSetup {
                service,
                tokens,
                client,
                kind,
                device: &device,
                layout: &layout,
                creds: cx.creds,
                store: cx.store,
                net: cx.net,
                target,
                primary: primary.as_ref(),
            })
        }
        SignInStep::Finish => {
            let account = service::pending_account(service);
            let secret = cx.creds.get(&account)?.ok_or_else(|| {
                Error::SignInFailed(
                    "no sign-in is waiting: run setup with --no-browser first".into(),
                )
            })?;
            let pending = Pending::from_secret(&secret)?;
            if pending.service != service {
                return Err(Error::SignInFailed(
                    "the waiting sign-in is for another service: run setup with --no-browser again"
                        .into(),
                ));
            }
            let typed = if service == Service::Dropbox {
                Some(read_code(stdin)?)
            } else {
                None
            };
            let finished = oauth::finish_code(
                provider,
                client,
                &pending,
                typed.as_ref().map(Secret::expose),
                transport,
                clock,
            );
            // Keep the waiting sign-in after transport or server failures so `--finish`
            // can be retried. Only success or a definite refusal/expiry uses it up.
            if matches!(
                finished,
                Ok(_) | Err(Error::ReauthNeeded(_) | Error::SignInFailed(_))
            ) {
                cx.creds.delete(&account)?;
            }
            let tokens = finished.map_err(sign_in_refused)?;
            finish_setup(FinishSetup {
                service,
                tokens,
                client,
                kind,
                device: &device,
                layout: &layout,
                creds: cx.creds,
                store: cx.store,
                net: cx.net,
                target,
                primary: primary.as_ref(),
            })
        }
    }
}

/// The client a sign-in uses, checked to have an app id, and the kind a Google refresh token is
/// recorded under (`service::google_client_account`): `desktop` for the browser, `device` for the
/// code flows. Dropbox has no kind.
fn sign_in_client(
    service: Service,
    step: SignInStep,
    clients: &ClientSet,
) -> Result<(Client, &'static str)> {
    match service {
        Service::Dropbox => Ok((clients::registered(clients.dropbox, "Dropbox")?, "")),
        Service::Gdrive if step == SignInStep::Browser => Ok((
            clients::registered(clients.google_desktop, "Google Drive")?,
            "desktop",
        )),
        Service::Gdrive => Ok((
            clients::registered(clients.google_device, "Google Drive")?,
            "device",
        )),
        Service::Nextcloud => Err(Error::Usage(
            "Nextcloud uses an app password, not a sign-in".into(),
        )),
    }
}

/// The words a `SignInPrompt` shows: where to go and what to type, then the `--finish` step.
fn sign_in_message(service: Service, pending: &Pending) -> String {
    match (service, &pending.user_code) {
        (Service::Gdrive, Some(code)) => format!(
            "On a phone or computer, open {} and enter {code}. Then the panel finishes sign-in by itself; on the command line, run save-relay setup --service gdrive --finish.",
            pending.url
        ),
        _ => format!(
            "On a phone or computer, open {} and sign in to Dropbox. Then run setup --service dropbox --finish and type the code Dropbox shows.",
            pending.url
        ),
    }
}

/// A refused sign-in is `sign_in_failed` (exit 4), not `reauth_needed`: nothing was signed in before.
fn sign_in_refused(error: Error) -> Error {
    match error {
        Error::ReauthNeeded(label) => {
            Error::SignInFailed(format!("{label} refused the sign-in: start it again"))
        }
        other => other,
    }
}

/// Everything `finish_setup` needs: the sign-in's result and the machine it is set up for.
struct FinishSetup<'a> {
    service: Service,
    tokens: Tokens,
    client: Client,
    kind: &'a str,
    device: &'a str,
    layout: &'a Layout,
    creds: &'a dyn CredentialStore,
    store: &'a LocalStore,
    net: &'a Net<'a>,
    target: SetupTarget,
    /// The primary's config when `target` is `SetupTarget::Mirror`.
    primary: Option<&'a Config>,
}

/// The last step of a sign-in: the account's e-mail address and its folder, then the refresh
/// token under `service::token_account` (the newest one, if the service rotated it). For the
/// primary, the Google client kind and the config whose `server` is the service key are written,
/// and the old sign-in is forgotten first so a failure above leaves the machine as it was. For
/// the mirror, `mirror.json` is written and `config.json` is not touched.
fn finish_setup(finish: FinishSetup<'_>) -> Result<Outcome> {
    let FinishSetup {
        service,
        tokens,
        client,
        kind,
        device,
        layout,
        creds,
        store,
        net,
        target,
        primary,
    } = finish;
    let provider = oauth::provider(service)
        .ok_or_else(|| Error::Usage("this service does not sign in with OAuth".into()))?;
    let refresh = tokens.refresh.ok_or_else(|| {
        Error::SignInFailed(format!(
            "{} sent no refresh token: start the sign-in again",
            service.label()
        ))
    })?;
    let transport = net.transport.clone();
    let source = TokenSource::new(
        provider,
        client,
        refresh.clone(),
        transport.clone(),
        net.clock,
    );
    let (email, remote) = service::sign_in_account(service, source.clone(), transport, net.clock)?;
    remote::ensure_dir(&*remote, layout.root())?;
    let refresh = source.rotated().unwrap_or(refresh);

    match target {
        SetupTarget::Primary => {
            forget_other_sign_in(store, creds, service.key(), &email)?;
            clear_game_files_sign_in(store, creds)?;
            creds.set(&service::token_account(service, &email)?, &refresh)?;
            if service == Service::Gdrive {
                creds.set(&service::google_client_account(&email), &Secret::new(kind))?;
            }
            let config = Config {
                format: local::FORMAT,
                server: service.key().to_string(),
                user: email,
                root: layout.root().to_string(),
                device: device.to_string(),
            };
            store.save_config(&config)?;
            let data = SetupData {
                service: service.key().to_string(),
                server: config.server.clone(),
                user: config.user.clone(),
                device: config.device.clone(),
                root: config.root.clone(),
                credential_store: creds.kind().to_string(),
            };
            let text = format!(
                "Set up: this machine ({}) syncs through {} as {}, in the folder '{}'.\nThe sign-in is kept in the {} credential store.",
                data.device,
                service.label(),
                data.user,
                data.root,
                data.credential_store
            );
            Ok(outcome("setup", &data, text, 0))
        }
        SetupTarget::Mirror => {
            let primary = primary.expect("a mirror setup loads the primary first");
            forget_other_mirror_sign_in(store, creds, service.key(), &email)?;
            creds.set(&service::token_account(service, &email)?, &refresh)?;
            if service == Service::Gdrive {
                creds.set(&service::google_client_account(&email), &Secret::new(kind))?;
            }
            let mirror = MirrorConfig {
                format: local::FORMAT,
                server: service.key().to_string(),
                user: email,
            };
            store.save_mirror(&mirror)?;
            let data = SetupData {
                service: service.key().to_string(),
                server: mirror.server.clone(),
                user: mirror.user.clone(),
                device: primary.device.clone(),
                root: primary.root.clone(),
                credential_store: creds.kind().to_string(),
            };
            let text = format!(
                "Set up the second cloud: this machine ({}) also syncs through {} as {}.\nThe sign-in is kept in the {} credential store.",
                data.device,
                service.label(),
                data.user,
                data.credential_store
            );
            Ok(outcome("setup", &data, text, 0))
        }
    }
}

/// Finish a Google Drive or Dropbox sign-in that the app's own browser session completed
/// (`src/ffi.rs`, #254): the same last step as `setup --service`, with the app's transport and
/// credential store. The refresh token goes to `creds` only. `kind` is the Google client kind
/// the sign-in used ("desktop" for the platform browser session). Returns the `setup` envelope.
#[allow(clippy::too_many_arguments)]
pub fn finish_platform_setup(
    service: Service,
    tokens: Tokens,
    client: Client,
    kind: &str,
    device: Option<&str>,
    root: &str,
    creds: &dyn CredentialStore,
    store: &LocalStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
) -> Result<String> {
    let layout = Layout::new(root)?;
    let device = layout::device_slug(&match device {
        Some(name) => name.to_string(),
        None => default_device_name(),
    });
    let net = Net {
        transport,
        open_browser: &|_| Ok(()),
        clients: ClientSet::shipped(),
        game_mode: false,
        clock,
    };
    finish_setup(FinishSetup {
        service,
        tokens,
        client,
        kind,
        device: &device,
        layout: &layout,
        creds,
        store,
        net: &net,
        target: SetupTarget::Primary,
        primary: None,
    })
    .map(|outcome| outcome.json)
}

/// Finish a Google Drive or Dropbox sign-in for the second cloud that the app's own browser
/// session completed (`src/ffi.rs`, X10, #719): as `finish_platform_setup`, but the primary must
/// already be set up and of a different service, its root is used, and `mirror.json` is written
/// where `config.json` is not touched. The refresh token goes to `creds` only.
#[allow(clippy::too_many_arguments)]
pub fn finish_platform_mirror_setup(
    service: Service,
    tokens: Tokens,
    client: Client,
    kind: &str,
    creds: &dyn CredentialStore,
    store: &LocalStore,
    transport: Arc<dyn Transport>,
    clock: Clock,
) -> Result<String> {
    let primary = store.load_config()?.ok_or_else(|| {
        Error::Usage(
            "set up the primary cloud first: save-relay setup --service gdrive|dropbox".into(),
        )
    })?;
    if Service::from_server(&primary.server)? == service {
        return Err(Error::Usage(
            "the second cloud must be a different service".into(),
        ));
    }
    let layout = Layout::new(&primary.root)?;
    let net = Net {
        transport,
        open_browser: &|_| Ok(()),
        clients: ClientSet::shipped(),
        game_mode: false,
        clock,
    };
    finish_setup(FinishSetup {
        service,
        tokens,
        client,
        kind,
        device: &primary.device,
        layout: &layout,
        creds,
        store,
        net: &net,
        target: SetupTarget::Mirror,
        primary: Some(&primary),
    })
    .map(|outcome| outcome.json)
}

/// `setup` with no `--service`: asks on standard input which service, as `1`, `2`, `3` or the key.
/// Nextcloud needs its address and user name, so choosing it here is a usage error that says so.
fn choose_service(stdin: &mut dyn Read, stdout: &mut dyn Write) -> Result<Service> {
    let _ = write!(
        stdout,
        "Where do you keep your saves? [1] Nextcloud  [2] Google Drive  [3] Dropbox: "
    );
    let _ = stdout.flush();
    let answer = read_line(stdin)?;
    let service = match answer.as_str() {
        "" => {
            return Err(Error::Usage(
                "no service chosen: answer 1, 2 or 3, or nextcloud, gdrive or dropbox".into(),
            ));
        }
        "1" | "nextcloud" => Service::Nextcloud,
        "2" | "gdrive" => Service::Gdrive,
        "3" | "dropbox" => Service::Dropbox,
        other => {
            return Err(Error::Usage(format!(
                "unknown service '{other}': answer 1, 2 or 3, or nextcloud, gdrive or dropbox"
            )));
        }
    };
    if service == Service::Nextcloud {
        return Err(Error::Usage(
            "Nextcloud needs its address and user name: run setup --service nextcloud --server <url> --user <name>"
                .into(),
        ));
    }
    Ok(service)
}

/// `which <appid>`: where a wrapped Steam game keeps its saves. A manifest of the person's own
/// for `steam-<appid>` (remembered by `--manifest`) always wins. Otherwise the ludusavi data is
/// refreshed when a week old (`Cache::refresh`), the game's entry is translated for this
/// machine (`ludusavi::translate`) and its one clear folder is printed. No clear folder is
/// `save_location_unclear`.
fn which(app_id: u32, cx: &Context) -> Result<Outcome> {
    let game = steam::game_id(app_id);
    if let Some(record) = cx.store.load_game(&game)? {
        let saves_dir = match record.saves_dir {
            Some(dir) => dir,
            None => record.manifest.saves_dir(cx.platform, cx.vars)?,
        };
        let saves_dir = saves_dir.to_string_lossy().replace('\\', "/");
        let message = format!(
            "{}: saves are in {saves_dir} (your manifest)",
            record.manifest.name
        );
        let data = WhichData {
            app_id,
            game,
            name: record.manifest.name.clone(),
            saves_dir,
            include: record.manifest.include.clone(),
            source: WhichSource::Manifest,
            message: message.clone(),
        };
        return Ok(which_outcome(&data, message));
    }

    let cache = ludusavi::Cache::new(&AppDirs::from_vars(cx.vars));
    cache.refresh(&*cx.net.transport, cx.now, false)?;
    let (name, located) = ludusavi_located(app_id, cx, &cache)?;
    let saves_dir = located.saves_dir.to_string_lossy().replace('\\', "/");
    let message = format!("{name}: saves are in {saves_dir} (ludusavi data)");
    let data = WhichData {
        app_id,
        game,
        name,
        saves_dir,
        include: located.manifest.include,
        source: WhichSource::Ludusavi,
        message: message.clone(),
    };
    Ok(which_outcome(&data, message))
}

/// `launch-option <appid>`: calculate the wrapped launch option the Decky shell hands back to
/// Steam's client. This intentionally does not inspect Steam's files; `current` comes from
/// Steam's app-details callback and the client owns the eventual write.
fn launch_option(
    app_id: u32,
    remove: bool,
    current: Option<&str>,
    cx: &Context,
) -> Result<Outcome> {
    let before = current.map(str::to_owned);
    let after = if remove {
        current.and_then(crate::steam::launch::unwrapped)
    } else {
        let binary = std::env::current_exe()?;
        let binary = binary.display().to_string();
        if !steam::launch::is_program_name(&binary) {
            return Err(Error::Usage(
                "launch-option needs the program named save-relay or save-relay.exe".into(),
            ));
        }
        Some(steam::launch::wrapped(current, &binary, cx.platform))
    };
    let data = LaunchOptionData {
        app_id,
        before,
        after: after.clone(),
    };
    let text = format!(
        "{}: {}",
        app_id,
        after.as_deref().unwrap_or("(no launch option)")
    );
    Ok(outcome("launch-option", &data, text, 0))
}

/// `steam-games`: refresh store and ludusavi data, then list installed games from Steam's
/// library manifests. A failed network connection keeps using cached data; it never blocks the
/// read-only listing. This shared data builder also supplies the selection used by F75.
fn steam_games(no_steam_cloud: bool, force: bool, cx: &Context) -> Result<Outcome> {
    let env = |name: &str| std::env::var(name).ok();
    let root = steam::find_root(cx.platform, cx.vars, &env)?;
    let mut data = steam_games_data(&root, force, cx)?;
    if no_steam_cloud {
        data.games.retain(|game| game.steam_cloud == SteamCloud::No);
        data.unknown = 0;
    }
    let text = data
        .games
        .iter()
        .map(|game| {
            format!(
                "{} ({})  Steam Cloud: {}  saves: {}  wrapped: {}",
                game.name,
                game.app_id,
                match game.steam_cloud {
                    SteamCloud::Yes => "yes",
                    SteamCloud::No => "no",
                    SteamCloud::Unknown => "unknown",
                },
                match game.saves {
                    SteamSaves::Manifest => "manifest",
                    SteamSaves::Ludusavi => "ludusavi",
                    SteamSaves::None => "none",
                },
                if game.wrapped { "yes" } else { "no" },
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(outcome("steam-games", &data, text, 0))
}

/// Shared F74 game-data builder for `steam-games` and F75's wrap selection.
fn steam_games_data(root: &Path, force: bool, cx: &Context) -> Result<SteamGamesData> {
    let dirs = AppDirs::from_vars(cx.vars);
    let library_text = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf"))?;
    let libraries = steam::parse_libraries(&library_text)?;
    let mut installed = BTreeMap::new();
    for library in &libraries {
        for app_id in &library.apps {
            if installed.contains_key(app_id) {
                continue;
            }
            let manifest_path = library
                .path
                .join("steamapps")
                .join(format!("appmanifest_{app_id}.acf"));
            let manifest_text = match std::fs::read_to_string(manifest_path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let Some(name) = steam::parse_app_name(&manifest_text) else {
                continue;
            };
            installed.insert(*app_id, name);
        }
    }
    if installed.is_empty() {
        return Ok(SteamGamesData {
            unknown: 0,
            games: Vec::new(),
        });
    }
    let app_ids: Vec<u32> = installed.keys().copied().collect();

    let mut cloud = steam::cloud::Cache::open(&dirs)?;
    cloud.refresh(&*cx.net.transport, &app_ids, cx.now, force)?;

    let ludusavi_cache = ludusavi::Cache::new(&dirs);
    if let Err(error) = ludusavi_cache.refresh(&*cx.net.transport, cx.now, false) {
        if !matches!(error, Error::Unreachable(_)) {
            return Err(error);
        }
    }
    let index = ludusavi_cache
        .index()?
        .map(|index| index.apps)
        .unwrap_or_default();
    let users = steam::user_ids(root)?;
    let mut wrapped = BTreeSet::new();
    for user in users {
        let path = root
            .join("userdata")
            .join(user)
            .join("config/localconfig.vdf");
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let config = steam::vdf::parse(&text)?;
        for app_id in &app_ids {
            if steam::launch::launch_options(&config, *app_id)
                .as_deref()
                .is_some_and(steam::launch::is_wrapped)
            {
                wrapped.insert(*app_id);
            }
        }
    }

    let mut games = Vec::new();
    for (app_id, name) in installed {
        let cloud_state = match cloud.state(app_id) {
            steam::cloud::CloudState::Yes => SteamCloud::Yes,
            steam::cloud::CloudState::No => SteamCloud::No,
            steam::cloud::CloudState::Unknown => SteamCloud::Unknown,
            steam::cloud::CloudState::NotAGame => continue,
        };
        if cloud_state == SteamCloud::Unknown && !index.contains_key(&app_id) {
            continue;
        }
        let saves = if cx.store.load_game(&steam::game_id(app_id))?.is_some() {
            SteamSaves::Manifest
        } else if index.contains_key(&app_id) {
            SteamSaves::Ludusavi
        } else {
            SteamSaves::None
        };
        games.push(SteamGame {
            app_id,
            name,
            steam_cloud: cloud_state,
            saves,
            wrapped: wrapped.contains(&app_id),
        });
    }
    games.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.app_id.cmp(&right.app_id))
    });
    Ok(SteamGamesData {
        unknown: games
            .iter()
            .filter(|game| game.steam_cloud == SteamCloud::Unknown)
            .count(),
        games,
    })
}

/// The text form names the folder and lists the files that count as saves under it.
fn which_outcome(data: &WhichData, message: String) -> Outcome {
    let text = format!("{message}\nFiles: {}", data.include.join(", "));
    outcome("which", data, text, 0)
}

/// `install-wrap <appid>... | --all-known | --no-steam-cloud`: `save-relay wrap -- %command%` in the launch options
/// of the games picked, in every Steam user's `localconfig.vdf` (`steam::launch::install`).
/// Steam must not be running: checked before anything is read or written, and Steam is never
/// closed. `--all-known` takes every installed app id (`steam::parse_libraries`) that the
/// ludusavi data knows, refreshed when a week old (as `which` does).
fn install_wrap(
    app_ids: Vec<u32>,
    all_known: bool,
    remove: bool,
    dry_run: bool,
    no_steam_cloud: bool,
    cx: &Context,
) -> Result<Outcome> {
    if steam::launch::steam_running(cx.platform, &cx.vars.home)? {
        return Err(Error::SteamRunning);
    }
    let env = |name: &str| std::env::var(name).ok();
    let root = steam::find_root(cx.platform, cx.vars, &env)?;
    let (app_ids, skipped) = if no_steam_cloud {
        let listing = steam_games_data(&root, false, cx)?;
        let selected = listing
            .no_cloud_with_saves()
            .map(|game| game.app_id)
            .collect::<Vec<_>>();
        let skipped = listing
            .games
            .iter()
            .filter_map(|game| {
                let reason = if game.steam_cloud == SteamCloud::Unknown {
                    Some(InstallWrapSkipReason::SteamCloudUnknown)
                } else if game.steam_cloud == SteamCloud::No && game.saves == SteamSaves::None {
                    Some(InstallWrapSkipReason::NoSavesEntry)
                } else {
                    None
                }?;
                Some(InstallWrapSkipped {
                    app_id: game.app_id,
                    name: game.name.clone(),
                    reason,
                })
            })
            .collect::<Vec<_>>();
        (selected, skipped)
    } else if all_known {
        let cache = ludusavi::Cache::new(&AppDirs::from_vars(cx.vars));
        cache.refresh(&*cx.net.transport, cx.now, false)?;
        let known = cache
            .index()?
            .map(|index| index.apps.keys().copied().collect::<Vec<u32>>())
            .unwrap_or_default();
        let libraries = steam::parse_libraries(&std::fs::read_to_string(
            root.join("steamapps/libraryfolders.vdf"),
        )?)?;
        (
            steam::launch::installed_among(&libraries, known),
            Vec::new(),
        )
    } else {
        (app_ids, Vec::new())
    };
    if no_steam_cloud && app_ids.is_empty() {
        let data = InstallWrapData {
            dry_run,
            changed: Vec::new(),
            skipped,
            backups: Vec::new(),
            message: "no installed game without Steam Cloud and with known saves".into(),
        };
        return Ok(install_wrap_outcome(&data));
    }
    // Resolving either bulk selector can contact the network. Steam may have started
    // while the lookup was running.
    if !dry_run
        && (all_known || no_steam_cloud)
        && steam::launch::steam_running(cx.platform, &cx.vars.home)?
    {
        return Err(Error::SteamRunning);
    }
    let binary = std::env::current_exe()?;
    let mut data = steam::launch::install(
        &root,
        &app_ids,
        &binary,
        remove,
        dry_run,
        cx.platform,
        cx.now,
    )?;
    data.skipped = skipped;
    Ok(install_wrap_outcome(&data))
}

/// How to remove the Decky plugin: Decky Loader's own plugin list does it, not this program.
const DECKY_REMOVAL: &str = "To remove the Decky plugin in Game Mode: press the three-dots (quick access) button, open the Decky plug-in icon, open its settings (the gear), choose Plugins, and uninstall Save Relay there.";

/// `uninstall [--forget] [--yes] [--dry-run]`: Steam must not be running (checked first; Steam
/// is never closed). Takes save-relay out of every Steam launch option that has it, restoring
/// the previous option, then prunes its own `localconfig.vdf` backups to the newest few. With
/// `--forget` (asked first on a terminal; `--yes` skips the question; `--json` without `--yes`
/// does not forget) it also deletes this machine's stored sign-in and its state folders. Saves
/// on this machine and on the service are never touched.
fn uninstall_command(
    forget: bool,
    yes: bool,
    dry_run: bool,
    json: bool,
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    cx: &Context,
) -> i32 {
    let result = (|| -> Result<Outcome> {
        if steam::launch::steam_running(cx.platform, &cx.vars.home)? {
            return Err(Error::SteamRunning);
        }
        let approved = if !forget {
            false
        } else if yes || dry_run {
            true
        } else if json {
            false
        } else {
            eprint!(
                "Remove this machine's stored sign-in and save-relay's state folders? Saves on this machine and on the service are not deleted. [y/N] "
            );
            let mut answer = String::new();
            let mut byte = [0u8; 1];
            while stdin.read(&mut byte)? == 1 && byte[0] != b'\n' {
                if byte[0].is_ascii() {
                    answer.push(byte[0] as char);
                }
            }
            answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes")
        };
        let binary = std::env::current_exe()?;
        let env = |name: &str| std::env::var(name).ok();
        let steam_side = match steam::find_root(cx.platform, cx.vars, &env) {
            Ok(root) => Some(steam::launch::uninstall(
                &root,
                &binary,
                dry_run,
                cx.platform,
                cx.now,
            )?),
            Err(Error::SteamNotFound(_)) => None,
            Err(error) => return Err(error),
        };
        let mut removed = Vec::new();
        if approved {
            let mut found = false;
            for account in sign_in_accounts(cx)? {
                if cx.creds.get(&account)?.is_some() {
                    found = true;
                    if !dry_run {
                        cx.creds.delete(&account)?;
                    }
                }
            }
            if found {
                removed.push(format!(
                    "the stored sign-in (in the {} credential store)",
                    cx.creds.kind()
                ));
            }
            for dir in cx.store.forget_state(dry_run)? {
                removed.push(format!("the state folder {}", dir.display()));
            }
        }
        let mut kept = vec![
            "your saves, on this machine and on the service (never deleted)".to_string(),
            "the Save Relay folder on the service (never deleted)".to_string(),
        ];
        if !approved {
            kept.push(
                "the stored sign-in and this machine's state folders (run uninstall --forget to remove them)"
                    .to_string(),
            );
        }
        kept.push(format!(
            "the save-relay program itself, {} (delete that file yourself)",
            binary.display()
        ));
        let (changed, skipped, backups_written, deleted, kept_backups, steam_found, steam_message) =
            match steam_side {
                Some(done) => (
                    done.removed.changed,
                    done.removed.skipped,
                    done.removed.backups,
                    done.backups_deleted,
                    done.backups_kept,
                    true,
                    done.removed.message,
                ),
                None => (
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    false,
                    "no Steam folder found: no launch option to take out".to_string(),
                ),
            };
        let data = UninstallData {
            dry_run,
            steam_found,
            changed,
            skipped,
            backups_written,
            backups_deleted: deleted,
            backups_kept: kept_backups,
            forgot: approved && !dry_run,
            removed,
            kept,
            decky: DECKY_REMOVAL.to_string(),
            message: steam_message,
        };
        let text = uninstall_text(&data, forget && !approved);
        Ok(outcome("uninstall", &data, text, 0))
    })();
    match result {
        Ok(done) => {
            let _ = writeln!(stdout, "{}", if json { done.json } else { done.text });
            done.code
        }
        Err(error) => print_failure(stdout, json, "uninstall", &error),
    }
}

fn uninstall_text(data: &UninstallData, forget_declined: bool) -> String {
    let (restored, deleted, removed) = if data.dry_run {
        ("Would restore", "Would delete", "Would remove")
    } else {
        ("Restored", "Deleted", "Removed")
    };
    let mut text = data.message.clone();
    for change in &data.changed {
        text.push_str(&format!(
            "\n  {restored} {} (Steam user {}): {}",
            change.app_id,
            change.user_id,
            change.after.as_deref().unwrap_or("(no launch option)")
        ));
    }
    for backup in &data.backups_written {
        text.push_str(&format!("\nbackup: {backup}"));
    }
    for backup in &data.backups_deleted {
        text.push_str(&format!("\n{deleted} old backup: {backup}"));
    }
    if !data.backups_kept.is_empty() {
        text.push_str(&format!(
            "\nKept the newest {} backup(s) per Steam user.",
            steam::launch::KEEP_BACKUPS
        ));
    }
    for skipped in &data.skipped {
        text.push_str(&format!(
            "\nskipped {}: no localconfig.vdf (sign in to Steam once)",
            skipped.name
        ));
    }
    if forget_declined {
        text.push_str("\n--forget: not confirmed, nothing removed (add --yes to confirm).");
    }
    for item in &data.removed {
        text.push_str(&format!("\n{removed}: {item}"));
    }
    for item in &data.kept {
        text.push_str(&format!("\nLeft in place: {item}"));
    }
    text.push('\n');
    text.push_str(&data.decky);
    text
}

fn install_wrap_outcome(data: &InstallWrapData) -> Outcome {
    let mut text = data.message.clone();
    for change in &data.changed {
        text.push_str(&format!(
            "\n  {} (Steam user {}): {}",
            change.app_id,
            change.user_id,
            change.after.as_deref().unwrap_or("(no launch option)")
        ));
    }
    for backup in &data.backups {
        text.push_str(&format!("\nbackup: {backup}"));
    }
    for skipped in &data.skipped {
        let reason = match skipped.reason {
            InstallWrapSkipReason::SteamCloudUnknown => "steam_cloud_unknown",
            InstallWrapSkipReason::NoSavesEntry => "no_saves_entry",
            InstallWrapSkipReason::NoLocalConfig => "no_localconfig_vdf (sign in to Steam once)",
        };
        text.push_str(&format!(
            "\nskipped {} ({}): {reason}",
            skipped.name, skipped.app_id
        ));
    }
    outcome("install-wrap", data, text, 0)
}

/// What this machine knows about a wrapped Steam game for `ludusavi::translate`: its Steam
/// library (`<root>`; the Steam folder when the game is not installed), its install folder
/// (`<base>`), the one Steam user (`<storeUserId>`), and on Linux whether it runs under Proton
/// (this launch says so: Steam sets `STEAM_COMPAT_DATA_PATH`; the prefix folder existing says
/// nothing, since it is a leftover or not made yet).
fn steam_facts(app_id: u32, cx: &Context) -> Result<Facts> {
    let env = |name: &str| std::env::var(name).ok();
    let root = steam::find_root(cx.platform, cx.vars, &env)?;
    let libraries = steam::parse_libraries(&std::fs::read_to_string(
        root.join("steamapps/libraryfolders.vdf"),
    )?)?;
    let library = steam::library_for(&libraries, app_id)
        .map(|library| library.path.clone())
        .unwrap_or_else(|| root.clone());
    let install_dir = std::fs::read_to_string(
        library
            .join("steamapps")
            .join(format!("appmanifest_{app_id}.acf")),
    )
    .ok()
    .and_then(|text| steam::parse_install_dir(&text))
    .map(|dir| library.join("steamapps/common").join(dir));
    let (user_id, ambiguous_users) = match steam::choose_user(&root, app_id)? {
        Ok(user_id) => (user_id, Vec::new()),
        Err(ids) => (None, ids),
    };
    let proton = cx.platform == Platform::Linux
        && env("STEAM_COMPAT_DATA_PATH").is_some_and(|path| !path.is_empty());
    Ok(Facts {
        platform: cx.platform,
        vars: cx.vars.clone(),
        app_id,
        steam_root: root.clone(),
        library,
        install_dir,
        user_id,
        ambiguous_users,
        os_user: os_user_name(),
        proton,
    })
}

fn os_user_name() -> String {
    ["USER", "USERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "user".to_string())
}

/// This machine's name for `setup` without `--device` (`platform::machine_name`, #356).
fn default_device_name() -> String {
    crate::platform::machine_name()
}

/// The first line of `stdin` without its line ending. Empty is `Error::Usage`.
fn read_first_line(stdin: &mut dyn Read) -> Result<Secret> {
    let line = Secret::new(read_line(stdin).map_err(|error| match error {
        Error::Usage(_) => Error::Usage("the app password on standard input is not text".into()),
        other => other,
    })?);
    if line.expose().is_empty() {
        return Err(Error::Usage(
            "the app password must be the first line of standard input".into(),
        ));
    }
    Ok(line)
}

/// The sign-in code of Dropbox's `setup --finish`: the first line of `stdin`. Empty is `Error::Usage`.
fn read_code(stdin: &mut dyn Read) -> Result<Secret> {
    let line = Secret::new(read_line(stdin)?);
    if line.expose().is_empty() {
        return Err(Error::Usage(
            "the code must be the first line of standard input".into(),
        ));
    }
    Ok(line)
}

/// The first line of `stdin` without its line ending, possibly empty (at end of input too). It
/// may be an app password: the buffer is sized once (no copy left behind by growing) and wiped
/// when read (K8).
fn read_line(stdin: &mut dyn Read) -> Result<String> {
    let mut line = zeroize::Zeroizing::new(Vec::with_capacity(4096));
    let mut byte = [0u8; 1];
    while line.len() < 4096 {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => line.push(byte[0]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::Io(format!("cannot read standard input: {error}"))),
        }
    }
    zeroize::Zeroize::zeroize(&mut byte);
    let line = std::str::from_utf8(&line)
        .map_err(|_| Error::Usage("standard input is not text".into()))?;
    Ok(line.trim_end_matches('\r').to_string())
}

// ---- the real parts -------------------------------------------------------------------------

/// A remote for a command that never talks to the server.
struct NoRemote;

impl Remote for NoRemote {
    fn list(&self, _: &str) -> Result<Vec<RemoteEntry>> {
        Err(no_server())
    }
    fn get(&self, _: &str) -> Result<(Vec<u8>, String)> {
        Err(no_server())
    }
    fn put(&self, _: &str, _: &[u8], _: &Precondition) -> Result<String> {
        Err(no_server())
    }
    fn mkcol(&self, _: &str) -> Result<()> {
        Err(no_server())
    }
    fn copy(&self, _: &str, _: &str) -> Result<()> {
        Err(no_server())
    }
    fn move_to(&self, _: &str, _: &str) -> Result<()> {
        Err(no_server())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Err(no_server())
    }
}

fn no_server() -> Error {
    Error::Io("this command has no server connection".into())
}

/// A remote for a `wrap` whose connection could not be made: every call says why, so the
/// engine's error becomes a note and the game starts on the local saves.
struct FailedRemote(Error);

impl Remote for FailedRemote {
    fn list(&self, _: &str) -> Result<Vec<RemoteEntry>> {
        Err(self.0.clone())
    }
    fn get(&self, _: &str) -> Result<(Vec<u8>, String)> {
        Err(self.0.clone())
    }
    fn put(&self, _: &str, _: &[u8], _: &Precondition) -> Result<String> {
        Err(self.0.clone())
    }
    fn mkcol(&self, _: &str) -> Result<()> {
        Err(self.0.clone())
    }
    fn copy(&self, _: &str, _: &str) -> Result<()> {
        Err(self.0.clone())
    }
    fn move_to(&self, _: &str, _: &str) -> Result<()> {
        Err(self.0.clone())
    }
    fn delete(&self, _: &str) -> Result<()> {
        Err(self.0.clone())
    }
}

/// Return a `FileStore` path from `SAVE_RELAY_TEST_CREDS_FILE` in debug builds only so subprocess
/// CLI tests run without touching or requiring an OS keyring; release builds never read it.
#[cfg(debug_assertions)]
fn test_creds_file_from_env() -> Option<PathBuf> {
    std::env::var("SAVE_RELAY_TEST_CREDS_FILE")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Release builds ignore `SAVE_RELAY_TEST_CREDS_FILE`.
#[cfg(not(debug_assertions))]
fn test_creds_file_from_env() -> Option<PathBuf> {
    None
}

/// The system store, except in a debug build with `SAVE_RELAY_TEST_CREDS_FILE` or
/// `SAVE_RELAY_TEST_PASSWORD` set (for subprocess integration tests).
#[cfg(feature = "keyring")]
fn real_credentials() -> Arc<dyn CredentialStore + Send + Sync> {
    if let Some(path) = test_creds_file_from_env() {
        return Arc::new(creds::FileStore::new(path));
    }
    match creds::test_password_from_env(&|name| std::env::var(name).ok()) {
        Some(password) => Arc::new(creds::EnvPasswordStore::new(password)),
        None => Arc::new(creds::KeyringStore::new()),
    }
}

/// A build without the `keyring` feature has no credential store of its own (a mobile build
/// supplies one); every use says so unless a debug test points `SAVE_RELAY_TEST_CREDS_FILE` at a
/// scratch login file.
#[cfg(not(feature = "keyring"))]
fn real_credentials() -> Arc<dyn CredentialStore + Send + Sync> {
    /// Fallback credential store reporting that no OS keyring was compiled into this build.
    struct Missing;
    impl CredentialStore for Missing {
        /// Report that no credential store is compiled in.
        fn get(&self, _: &str) -> Result<Option<Secret>> {
            Err(unavailable())
        }
        /// Report that no credential store is compiled in.
        fn set(&self, _: &str, _: &Secret) -> Result<()> {
            Err(unavailable())
        }
        /// Report that no credential store is compiled in.
        fn delete(&self, _: &str) -> Result<()> {
            Err(unavailable())
        }
        /// Return `"none"` as the missing credential store's kind.
        fn kind(&self) -> &'static str {
            "none"
        }
    }
    /// Build the missing-credential-store error.
    fn unavailable() -> Error {
        Error::Credentials("this build has no credential store".into())
    }
    if let Some(path) = test_creds_file_from_env() {
        return Arc::new(creds::FileStore::new(path));
    }
    Arc::new(Missing)
}

/// The transport the real environment uses: ureq, or one that is always unreachable in a build
/// without network support.
#[cfg(feature = "http")]
fn real_transport() -> Arc<dyn Transport> {
    Arc::new(crate::http::UreqTransport::new())
}

#[cfg(not(feature = "http"))]
fn real_transport() -> Arc<dyn Transport> {
    Arc::new(NoNetwork)
}

/// The transport of an entry point with no network (`run_with`): every request is unreachable.
struct NoNetwork;

impl Transport for NoNetwork {
    fn send(&self, _: &Request) -> Result<Response> {
        Err(Error::Unreachable(
            "no network in this build or entry point".into(),
        ))
    }
}

/// The browser opener of an entry point with no browser (`run_with`): it refuses, so a sign-in
/// that needs one fails cleanly instead of opening anything.
fn refuse_browser(_: &str) -> Result<()> {
    Err(Error::SignInFailed(
        "no browser in this entry point: use --no-browser".into(),
    ))
}

/// A WebDAV remote for a Nextcloud `server` over `transport` (no feature needed).
pub fn connect_with(
    server: &str,
    user: &str,
    password: Secret,
    transport: Arc<dyn Transport>,
) -> Result<Box<dyn Remote>> {
    let url = webdav::files_url(server, user)?;
    Ok(Box::new(WebDav::new(&url, user, password, transport)))
}

#[cfg(feature = "http")]
fn connect(server: &str, user: &str, password: Secret) -> Result<Box<dyn Remote>> {
    connect_with(
        server,
        user,
        password,
        Arc::new(crate::http::UreqTransport::new()),
    )
}

#[cfg(not(feature = "http"))]
fn connect(server: &str, user: &str, _password: Secret) -> Result<Box<dyn Remote>> {
    webdav::files_url(server, user)?;
    Err(Error::Io("this build has no network support".into()))
}

// ---- text mode ------------------------------------------------------------------------------

/// `2026-10-31T19:51:00Z` -> `2026-10-31 19:51 UTC`.
fn when(time: &str) -> String {
    match time.get(..16) {
        Some(head) => format!("{} UTC", head.replacen('T', " ", 1)),
        None => time.to_string(),
    }
}

fn side_text(side: &Side) -> String {
    match side.revision {
        Some(revision) => format!(
            "{}, {} (revision {revision})",
            side.device,
            when(&side.time)
        ),
        None => format!("{}, {}", side.device, when(&side.time)),
    }
}

/// The lines `pull` and `push` print. A conflict is the prompt of docs/code-map.md § API shape
/// as plain text, with the two commands that answer it; every other action is its `message`.
fn sync_text(command: &str, game: &str, report: &SyncReport) -> String {
    let data = &report.sync;
    if data.action != Action::Conflict {
        return data.message.clone();
    }
    let server = data.server.as_ref().map(side_text);
    let local = data
        .local
        .as_ref()
        .map(|side| format!("{}, {}", side.device, when(&side.time)));
    format!(
        "Your saves changed on this machine and on the server since they last synced.\n\
         Server: saved on {}.\n\
         This machine: {}.\n\
         Keep which? The other one stays in history and can be restored.\n\
         \x20 save-relay {command} {game} --resolve keep-server    keep the server's\n\
         \x20 save-relay {command} {game} --resolve keep-local     keep this machine's",
        server.as_deref().unwrap_or("(nothing)"),
        local.as_deref().unwrap_or("(no saves)"),
    )
}

/// `where`: one line per game, in the order `where_open` gives them.
fn where_text(data: &WhereData) -> String {
    if data.games.is_empty() {
        return "No games on this machine yet.".to_string();
    }
    data.games
        .iter()
        .map(|row| {
            let open = match &row.held {
                Some(held) => format!("open on {} since {}", held.device, held.since),
                None => "free".to_string(),
            };
            let server = match &row.server {
                Some(side) => match side.revision {
                    Some(revision) => format!("server revision {revision} from {}", side.device),
                    None => format!("server saves from {}", side.device),
                },
                None => "nothing pushed".to_string(),
            };
            let mut line = format!("{}: {open}; {server}", row.game);
            if let Some(newest) = row.safety_copies.first() {
                let n = row.safety_copies.len();
                let copies = if n == 1 { "copy" } else { "copies" };
                line.push_str(&format!(
                    "\n  {n} safety {copies} of replaced saves; newest: {newest}"
                ));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `history` as a table, newest first; `*` marks the current entry.
fn history_text(data: &HistoryData) -> String {
    if data.entries.is_empty() {
        return format!("No history for {} yet.", data.game);
    }
    let entry_width = data
        .entries
        .iter()
        .map(|entry| entry.entry.len())
        .max()
        .unwrap_or(0)
        .max("ENTRY".len());
    let device_width = data
        .entries
        .iter()
        .map(|entry| entry.device.len())
        .max()
        .unwrap_or(0)
        .max("DEVICE".len());
    let mut lines = vec![format!(
        "  {:<entry_width$}  {:<device_width$}  TIME",
        "ENTRY", "DEVICE"
    )];
    for entry in &data.entries {
        lines.push(format!(
            "{} {:<entry_width$}  {:<device_width$}  {}",
            if entry.current { "*" } else { " " },
            entry.entry,
            entry.device,
            when(&entry.time)
        ));
    }
    lines.push(format!(
        "* is the current entry. Bring one back with: save-relay restore {} <entry>",
        data.game
    ));
    lines.join("\n")
}
