#[cfg(feature = "hub")]
use super::hub;
#[cfg(feature = "hub")]
use super::HubCommand;
use super::{game_files, threeds, DEFAULT_ROOT};
use super::{GameFilesCommand, ThreeDsCommand};
use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::local::LocalStore;
use crate::manifest::Manifest;
use crate::pending::Answer;
use crate::platform::{PathVars, Platform};
use crate::service::Service;
use crate::sync::{Game, Resolve};
use std::path::PathBuf;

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

    let second_non_json = args
        .iter()
        .filter(|arg| arg.as_str() != "--json")
        .nth(1)
        .map(String::as_str);
    if first_non_json == Some("3ds") && second_non_json == Some("wrap") {
        return threeds::parse_wrap(args);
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

pub(super) struct Flags<'a> {
    pub(super) positionals: Vec<&'a str>,
    values: Vec<(&'a str, &'a str)>,
    switches: Vec<&'a str>,
}

impl<'a> Flags<'a> {
    pub(super) fn flag(&self, name: &str) -> Option<&'a str> {
        for (flag, value) in &self.values {
            if *flag == name {
                return Some(*value);
            }
        }
        None
    }

    pub(super) fn all(&self, name: &str) -> Vec<&'a str> {
        self.values
            .iter()
            .filter(|(flag, _)| *flag == name)
            .map(|(_, value)| *value)
            .collect()
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }
}

pub(super) fn split<'a>(
    args: &[&'a str],
    allowed_values: &[&str],
    allowed_switches: &[&str],
) -> Result<Flags<'a>> {
    split_with(args, allowed_values, allowed_switches, &[])
}

/// `split`, with the flags in `repeatable` accepted more than once (their values are collected
/// in order); every other flag still refuses a second use.
pub(super) fn split_with<'a>(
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

pub(super) fn require(positionals: &[&str], count: usize, missing: &[&str]) -> Result<()> {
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

pub(super) fn missing<T>(what: &str) -> Result<T> {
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
pub(super) fn is_game_id(id: &str) -> bool {
    crate::manifest::check_id(id).is_ok()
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
    const HUB: &str = "  hub publish --app <id> --os <os> --from <dir> [--build-id <id>]\n  hub serve --app <id> --name <name> --address <ip:port> [--pair]\n  hub find --app <id> [--wait-ms <n>] [--os <os>]\n          (default --wait-ms 2000; plain text is one line per hub, `<name> <addr>:<port> <targets comma-joined>`, or `no hubs found`)\n  hub pair --app <id> --address <ip:port> --hub <name>\n  hub paired --app <id> [--wait-ms <n>]\n  hub peers --app <id>\n  hub forget --app <id> <name>\n  hub report --app <id> [--address <ip:port>] [--build-id <id>]\n  hub fleet --app <id>\n  hub pull --app <id> [--address <ip:port>] [--wait-ms <n>] --dest <dir> --state <dir>\n";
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
  game-files publish  <app-id> <os> --folder <dir> [--build-id <label>] [--abi <label>] [--legacy-root <root>] [--mirror | --into-folder <dir>]
  3ds pack <file.cia> --title-id <16 hex> --version <n> --out <dir> [--piece-mib <n>] [--install-bytes <n>]
          (cut a CIA into pieces for the console and write install.json; no sign-in, no setup)
  3ds list [--user-dir <dir>]
  3ds (pull|push) <title-id> [--user-dir <dir>] [--extdata-id <8 hex>]... [--anyway (pull)]
          (sync one title's save with desktop Azahar; close Azahar first)
  3ds wrap <title-id>... [--user-dir <dir>] [--extdata-id <8 hex>]... -- <command>...
          (pull, run Azahar, push after it quits)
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
