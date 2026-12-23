//! The `3ds` commands.
//!
//! `3ds pack` (#724, roadmap X16): cut one CIA into pieces a cloud and the console can handle
//! (`threeds::pack`), and write `install.json` beside them. A plain file tool: it needs no
//! sign-in and works with no setup. `game-files publish <app> 3ds --folder <out>` then puts the
//! folder on both clouds (docs/3ds.md, "Publishing a game for the console").
//!
//! `3ds list|pull|push|wrap` (#397): sync one title's save with desktop Azahar, as relay game
//! `3ds-<title id>`. The title's save set is staged from Azahar's SD card into a folder of this
//! tool's own, the engine syncs that folder, and a pulled set is applied back
//! (`threeds::desktop`). A conflict is settled by the route's one rule (`threeds::tie`), so
//! these commands never ask.

use super::{engine_sync, load_config, mirror, outcome, start_unsynced, sync_text};
use super::{Context, Outcome};
use crate::api::{self, Action, SyncReport};
use crate::error::{Error, Result};
use crate::local::{CARD_RECORD, CARD_STATE};
use crate::platform::Platform;
use crate::scan::hash_bytes;
use crate::state::LastSynced;
use crate::sync::{Game, Resolve};
use crate::threeds::desktop;
use crate::threeds::emulator::{self, Azahar, Env, Processes};
use crate::threeds::layout::{self, ExtdataId, TitleId, EXTDATA_PREFIX};
use crate::threeds::pack::{self, PackOptions, MAX_PIECE_BYTES};
use crate::threeds::tie;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// The default piece size: 256 MiB, well under a FAT32 card's one-file limit.
const DEFAULT_PIECE_MIB: u64 = 256;

/// The most `--piece-mib` accepts: [`MAX_PIECE_BYTES`] in MiB.
const MAX_PIECE_MIB: u64 = MAX_PIECE_BYTES / (1024 * 1024);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreeDsCommand {
    /// `3ds pack <file.cia> --title-id <16 hex> --version <n> --out <dir>
    /// [--piece-mib <n>] [--install-bytes <n>]`
    Pack {
        cia: PathBuf,
        title_id: u64,
        version: u16,
        out: PathBuf,
        piece_bytes: u64,
        install_bytes: Option<u64>,
    },
    /// `3ds list [--user-dir <dir>]`
    List { user_dir: Option<PathBuf> },
    /// `3ds pull <title-id> [...] [--anyway]`
    Pull {
        title: TitleId,
        options: ClientOptions,
        anyway: bool,
    },
    /// `3ds push <title-id> [...]`
    Push {
        title: TitleId,
        options: ClientOptions,
    },
    /// `3ds wrap <title-id>... [...] -- <command>...`
    Wrap {
        titles: Vec<TitleId>,
        options: ClientOptions,
        command: Vec<String>,
    },
}

/// The flags every desktop Azahar command takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientOptions {
    /// `--user-dir`: Azahar's user folder, instead of looking for it.
    pub user_dir: Option<PathBuf>,
    /// `--extdata-id`, repeatable: ids beside the title's default one.
    pub extdata: Vec<ExtdataId>,
}

/// What the desktop commands read about this machine; tests pass their own.
pub struct ThreeDsHost<'a> {
    pub platform: Platform,
    pub var: &'a dyn Fn(&str) -> Option<String>,
    pub current_dir: Option<PathBuf>,
    pub processes: &'a Processes<'a>,
}

impl ThreeDsHost<'static> {
    /// This machine.
    pub fn system() -> ThreeDsHost<'static> {
        ThreeDsHost {
            platform: Platform::current(),
            var: &|name| std::env::var(name).ok(),
            current_dir: std::env::current_dir().ok(),
            processes: &emulator::system_processes,
        }
    }
}

impl ThreeDsCommand {
    /// The envelope's command name.
    pub fn name(&self) -> &'static str {
        match self {
            ThreeDsCommand::Pack { .. } => "3ds-pack",
            ThreeDsCommand::List { .. } => "3ds-list",
            ThreeDsCommand::Pull { .. } => "3ds-pull",
            ThreeDsCommand::Push { .. } => "3ds-push",
            ThreeDsCommand::Wrap { .. } => "3ds-wrap",
        }
    }
}

/// The envelope name for arguments that did not parse: `3ds-<second word>` when that is a
/// command, else `3ds`.
pub(super) fn guess_name(args: &[String]) -> String {
    let mut words = args.iter().filter(|a| a.as_str() != "--json");
    words.next();
    match words.next().map(String::as_str) {
        Some(sub @ ("pack" | "list" | "pull" | "push")) => format!("3ds-{sub}"),
        _ => "3ds".to_string(),
    }
}

/// Parse the words after `3ds`.
pub(super) fn parse(args: &[&str]) -> Result<ThreeDsCommand> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(Error::Usage(
            "3ds needs pack, list, pull, push or wrap".into(),
        ));
    };
    match *sub {
        "pack" => {
            let flags = super::split(
                rest,
                &[
                    "--title-id",
                    "--version",
                    "--out",
                    "--piece-mib",
                    "--install-bytes",
                ],
                &[],
            )?;
            super::require(&flags.positionals, 1, &["<file.cia>"])?;
            let title_id = match flags.flag("--title-id") {
                Some(text) => title_id(text)?,
                None => return super::missing("--title-id"),
            };
            let version = match flags.flag("--version") {
                Some(text) => match text.parse::<u16>() {
                    Ok(version) => version,
                    Err(_) => {
                        return Err(Error::Usage(format!(
                            "--version must be a whole number from 0 to {} (got '{text}')",
                            u16::MAX
                        )));
                    }
                },
                None => return super::missing("--version"),
            };
            let out = match flags.flag("--out") {
                None => return super::missing("--out"),
                Some("") => return Err(Error::Usage("--out must not be empty".into())),
                Some(path) if path.contains('\0') => {
                    return Err(Error::Usage("--out must not contain NUL".into()));
                }
                Some(path) => PathBuf::from(path),
            };
            let piece_bytes = match flags.flag("--piece-mib") {
                None => DEFAULT_PIECE_MIB * 1024 * 1024,
                Some(text) => {
                    let mib = match text.parse::<u64>() {
                        Ok(mib) if (1..=MAX_PIECE_MIB).contains(&mib) => mib,
                        _ => {
                            return Err(Error::Usage(format!(
                                "--piece-mib must be a whole number of MiB from 1 to {MAX_PIECE_MIB} (a piece must fit a FAT32 card; got '{text}')"
                            )));
                        }
                    };
                    mib * 1024 * 1024
                }
            };
            let install_bytes = match flags.flag("--install-bytes") {
                None => None,
                Some(text) => match text.parse::<u64>() {
                    Ok(bytes) => Some(bytes),
                    Err(_) => {
                        return Err(Error::Usage(format!(
                            "--install-bytes must be a whole number of bytes (got '{text}')"
                        )));
                    }
                },
            };
            Ok(ThreeDsCommand::Pack {
                cia: PathBuf::from(flags.positionals[0]),
                title_id,
                version,
                out,
                piece_bytes,
                install_bytes,
            })
        }
        "list" => {
            let flags = super::split(rest, &["--user-dir"], &[])?;
            super::require(&flags.positionals, 0, &[])?;
            Ok(ThreeDsCommand::List {
                user_dir: user_dir(&flags)?,
            })
        }
        "pull" | "push" => {
            let switches: &[&str] = if *sub == "pull" { &["--anyway"] } else { &[] };
            let flags = super::split_with(
                rest,
                &["--user-dir", "--extdata-id"],
                switches,
                &["--extdata-id"],
            )?;
            super::require(&flags.positionals, 1, &["<title-id>"])?;
            let title = title(flags.positionals[0])?;
            let options = options(&flags)?;
            Ok(if *sub == "pull" {
                ThreeDsCommand::Pull {
                    title,
                    options,
                    anyway: flags.has("--anyway"),
                }
            } else {
                ThreeDsCommand::Push { title, options }
            })
        }
        other => Err(Error::Usage(format!(
            "unknown 3ds command '{other}': use pack, list, pull, push or wrap"
        ))),
    }
}

/// `3ds wrap`, split at the first `--` before anything else reads the arguments: what follows
/// is the emulator's, `--json` included.
pub(super) fn parse_wrap(args: &[String]) -> Result<super::Args> {
    let Some(dash) = args.iter().position(|arg| arg == "--") else {
        return super::missing("--");
    };
    let command = args[dash + 1..].to_vec();
    if command.is_empty() {
        return super::missing("<command>");
    }
    let before: Vec<&str> = args[..dash]
        .iter()
        .map(String::as_str)
        .filter(|arg| *arg != "--json")
        .collect();
    let flags = super::split_with(
        &before[2..],
        &["--user-dir", "--extdata-id"],
        &[],
        &["--extdata-id"],
    )?;
    let titles = flags
        .positionals
        .iter()
        .map(|text| title(text))
        .collect::<Result<Vec<_>>>()?;
    if titles.is_empty() {
        return super::missing("<title-id>");
    }
    let options = options(&flags)?;
    if titles.len() > 1 && !options.extdata.is_empty() {
        return Err(Error::Usage(
            "--extdata-id belongs to one title; wrap that title alone".into(),
        ));
    }
    Ok(super::Args {
        command: super::Command::ThreeDs(ThreeDsCommand::Wrap {
            titles,
            options,
            command,
        }),
        json: args[..dash].iter().any(|arg| arg == "--json"),
    })
}

fn title(text: &str) -> Result<TitleId> {
    TitleId::parse(text).map_err(|refused| Error::Usage(refused.to_string()))
}

fn user_dir(flags: &super::Flags<'_>) -> Result<Option<PathBuf>> {
    match flags.flag("--user-dir") {
        Some("") => Err(Error::Usage("--user-dir must not be empty".into())),
        other => Ok(other.map(PathBuf::from)),
    }
}

fn options(flags: &super::Flags<'_>) -> Result<ClientOptions> {
    let mut extdata = Vec::new();
    for text in flags.all("--extdata-id") {
        let id = ExtdataId::parse_key(&text.to_ascii_lowercase())
            .map_err(|refused| Error::Usage(format!("--extdata-id: {refused}")))?;
        extdata.push(id);
    }
    Ok(ClientOptions {
        user_dir: user_dir(flags)?,
        extdata,
    })
}

/// `--title-id`: 16 hex digits, either case, as `threeds::layout::TitleId::parse` reads them.
fn title_id(text: &str) -> Result<u64> {
    if text.len() != 16 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::Usage(format!(
            "--title-id must be 16 hex digits (got '{text}')"
        )));
    }
    u64::from_str_radix(text, 16)
        .map_err(|_| Error::Usage(format!("--title-id must be 16 hex digits (got '{text}')")))
}

/// Run one `3ds` command other than `wrap`.
pub(super) fn execute(command: &ThreeDsCommand, cx: &Context) -> Result<Outcome> {
    match command {
        ThreeDsCommand::List { user_dir } => list(user_dir.as_deref(), cx),
        ThreeDsCommand::Pull {
            title,
            options,
            anyway,
        } => {
            let synced = sync_title(Direction::Pull, *title, options, None, *anyway, cx.now, cx)?;
            Ok(synced_outcome("3ds-pull", *title, synced))
        }
        ThreeDsCommand::Push { title, options } => {
            let synced = sync_title(Direction::Push, *title, options, None, false, cx.now, cx)?;
            Ok(synced_outcome("3ds-push", *title, synced))
        }
        // `run_with_net` starts it: its standard output is the emulator's.
        ThreeDsCommand::Wrap { .. } => unreachable!("run_with_net runs 3ds wrap itself"),
        ThreeDsCommand::Pack {
            cia,
            title_id,
            version,
            out,
            piece_bytes,
            install_bytes,
        } => {
            let opts = PackOptions {
                title_id: *title_id,
                version: *version,
                piece_bytes: *piece_bytes,
                install_bytes: *install_bytes,
            };
            let packed = pack::pack(cia, out, &opts)?;
            let text = format!(
                "Packed {} into {} {} ({}) in {}.",
                cia.display(),
                packed.pieces.len(),
                if packed.pieces.len() == 1 {
                    "piece"
                } else {
                    "pieces"
                },
                bytes(packed.total_bytes),
                out.display()
            );
            Ok(outcome("3ds-pack", &packed, text, 0))
        }
    }
}

/// Azahar as this command sees it. `exe_dir` is the emulator program's folder, when known.
fn azahar(user_dir: Option<&Path>, exe_dir: Option<&Path>, cx: &Context) -> Result<Azahar> {
    let env = Env {
        platform: cx.threeds.platform,
        var: cx.threeds.var,
        current_dir: cx.threeds.current_dir.clone(),
        exe_dir: exe_dir.map(Path::to_path_buf),
    };
    emulator::locate(&env, user_dir)
}

#[derive(Serialize)]
struct Listed {
    title_id: String,
    game: String,
}

#[derive(Serialize)]
struct ListData {
    user_dir: String,
    titles: Vec<Listed>,
}

/// `3ds list`: the titles whose game has made a save here. Needs no server.
fn list(user_dir: Option<&Path>, cx: &Context) -> Result<Outcome> {
    let azahar = azahar(user_dir, None, cx)?;
    let titles = desktop::titles(&azahar.sdmc)?;
    let text = if titles.is_empty() {
        format!("No 3DS saves in {}.", azahar.user.display())
    } else {
        titles
            .iter()
            .map(TitleId::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let data = ListData {
        user_dir: azahar.user.display().to_string(),
        titles: titles
            .iter()
            .map(|title| Listed {
                title_id: title.to_string(),
                game: title.game_id(),
            })
            .collect(),
    };
    Ok(outcome("3ds-list", &data, text, 0))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Pull,
    Push,
}

struct Synced {
    report: SyncReport,
    mirror: Option<mirror::MirrorSummary>,
    /// Extdata that waits for the game to make its folder.
    waiting: Vec<ExtdataId>,
    /// Folders set aside on the card (`desktop::Recovery::kept`).
    kept: Vec<PathBuf>,
}

#[derive(Serialize)]
struct SyncedData<'a> {
    #[serde(flatten)]
    sync: mirror::MirroredSync<'a>,
    pending_extdata: Vec<String>,
    kept_folders: Vec<String>,
}

fn synced_outcome(command: &str, title: TitleId, synced: Synced) -> Outcome {
    let code = api::exit_code_for(synced.report.sync.action);
    let verb = command.trim_start_matches("3ds-");
    let mut text = if synced.report.sync.action == Action::Conflict {
        sync_text(verb, &title.game_id(), &synced.report)
    } else {
        synced.report.sync.message.clone()
    };
    for id in &synced.waiting {
        text.push_str(&format!("\n{}", waiting_line(*id)));
    }
    for folder in &synced.kept {
        text.push_str(&format!("\n{}", kept_line(folder)));
    }
    let data = SyncedData {
        sync: mirror::MirroredSync::new(&synced.report, synced.mirror),
        pending_extdata: synced.waiting.iter().map(ToString::to_string).collect(),
        kept_folders: synced
            .kept
            .iter()
            .map(|folder| folder.display().to_string())
            .collect(),
    };
    outcome(command, &data, text, code)
}

fn waiting_line(id: ExtdataId) -> String {
    format!("Extdata {id} waits: start the game once, then sync again.")
}

fn kept_line(folder: &Path) -> String {
    format!(
        "A sync was cut short and the game was played after it, so the card stays as it is. \
         What it held before is kept in {}.",
        folder.display()
    )
}

/// The name of an SD card's journal in its folder.
const JOURNAL: &str = "journal.json";
/// How long the push after `3ds wrap` waits for Azahar's last process to go.
const EXIT_WAIT_MS: u64 = 5000;
const EXIT_POLL_MS: u64 = 100;

/// One title, one direction: recover what was cut short, stage the save, run the engine, settle
/// a conflict by `threeds::tie`, and apply what was pulled.
fn sync_title(
    direction: Direction,
    title: TitleId,
    options: &ClientOptions,
    exe_dir: Option<&Path>,
    anyway: bool,
    now: u64,
    cx: &Context,
) -> Result<Synced> {
    let config = load_config(cx)?;
    let azahar = azahar(options.user_dir.as_deref(), exe_dir, cx)?;
    let processes = cx.threeds.processes;
    emulator::refuse_running(processes)?;

    let mut extdata: Vec<ExtdataId> = title.default_extdata().into_iter().collect();
    extdata.extend(options.extdata.iter().copied());
    extdata.sort();
    extdata.dedup();
    // Before anything of this tool's is made for the card: the game has run here once.
    desktop::check_ready(&azahar.sdmc, title, &extdata)?;
    // The card by its one absolute name: the journal holds it, and the card's own state is
    // filed under it, whatever folder the command runs in.
    let sdmc = &std::fs::canonicalize(&azahar.sdmc)
        .map_err(|error| Error::Io(format!("{}: {error}", azahar.sdmc.display())))?;

    let game_id = title.game_id();
    let data_dir = cx.store.dirs().data.clone();
    // Beside the engine's own per-game lock: one client at a time stages and applies.
    let _lock = crate::lock::acquire(&data_dir, &format!("{game_id}-client"))?;
    // One folder per SD card: its staged set, its journal and, while another card is the one
    // last synced, its last-synced record. Another card's save is never read as a change of
    // this one, and a cut-short apply on one card does not hold up another.
    let state = data_dir.join(CARD_STATE).join(&game_id);
    let key = hash_bytes(sdmc.to_string_lossy().as_bytes());
    let card = state.join(&key[..16]);
    let staging = card.join("staging");
    let journal = card.join(JOURNAL);
    use_card_record(&game_id, &state, &card, cx)?;
    let kept = desktop::recover(&journal, cx.store, processes)?.kept;

    let run = || -> Result<Synced> {
        let still_waiting = desktop::retry_pending(sdmc, title, &journal, cx.store, processes)?;
        desktop::collect(sdmc, title, &extdata, &staging)?;
        let game = Game {
            manifest: layout::manifest(title, ""),
            saves_dir: staging.clone(),
        };
        refuse_dropped_extdata(&game_id, &extdata, cx)?;
        desktop::begin_pull(&journal, sdmc, cx.store, &game_id)?;
        let command = match direction {
            Direction::Pull => "pull",
            Direction::Push => "push",
        };
        let call = |resolve: Option<Resolve>| {
            engine_sync(command, &config, &game, resolve, anyway, now, cx)
        };
        let (mut report, mut mirrored) = call(None)?;
        if let Some(resolve) = tie::resolve_conflict(&report.sync) {
            (report, mirrored) = call(Some(resolve))?;
        }
        let waiting = if report.sync.action == Action::Pulled {
            desktop::apply(
                &staging, sdmc, title, &extdata, &journal, cx.store, processes,
            )?
        } else {
            desktop::finish(&journal)?;
            still_waiting
        };
        Ok(Synced {
            report,
            mirror: mirrored,
            waiting,
            kept: kept.clone(),
        })
    };
    let synced = run();
    if synced.is_err() {
        // The pull never reached the card: forget it. A failed apply has done this already.
        let _ = desktop::recover(&journal, cx.store, processes);
        // The error is all that is printed, and this must not go unsaid.
        for folder in &kept {
            eprintln!("save-relay: {title}: {}", kept_line(folder));
        }
    }
    synced
}

fn read_record(path: &Path) -> Result<Option<LastSynced>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| Error::StateInvalid(format!("{}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Io(format!("{}: {error}", path.display()))),
    }
}

/// For `forget <game>`: the pull noted in each SD card's journal is dropped, so the next sync
/// of that card does not put a forgotten last-synced record back. A cut-short apply stays in
/// the journal, to be undone. True when a journal held a record.
pub(super) fn forget(game: &str, cx: &Context) -> Result<bool> {
    let state = cx.store.dirs().data.join(CARD_STATE).join(game);
    let cards = match std::fs::read_dir(&state) {
        Ok(cards) => cards,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::Io(format!("{}: {error}", state.display()))),
    };
    let mut forgotten = false;
    for card in cards {
        let card = card.map_err(|error| Error::Io(format!("{}: {error}", state.display())))?;
        if card.path().is_dir() {
            forgotten |= desktop::forget_pull(&card.path().join(JOURNAL))?;
        }
    }
    Ok(forgotten)
}

/// Makes the game's last-synced record the one of this SD card. The engine keeps one record per
/// game, and each card (each Azahar install) has its own history with the service: with one
/// shared record, syncing a second install would make the next sync of the first a first sync,
/// where the service's copy wins over newer play. So the record of the card last synced is filed
/// in that card's folder (`CARD_RECORD`) when another card's turn comes, and this card's is
/// taken out. A record lives in one place at a time; a card with none starts with a first sync.
fn use_card_record(game: &str, state: &Path, card: &Path, cx: &Context) -> Result<()> {
    std::fs::create_dir_all(card)
        .map_err(|error| Error::Io(format!("{}: {error}", card.display())))?;
    let canonical = |path: &Path| {
        std::fs::canonicalize(path)
            .map_err(|error| Error::Io(format!("{}: {error}", path.display())))
    };
    let here = canonical(card)?.join("staging");
    let last = cx.store.load_last(game)?;
    if let Some(last) = &last {
        match last.saves_folder.as_deref().map(Path::new) {
            Some(folder) if folder != here => {
                // Another card's record goes to that card's folder. One made outside these
                // commands has no card: this is a first sync, as it always was.
                let its_card = folder.parent().filter(|its_card| {
                    its_card.parent() == canonical(state).ok().as_deref() && its_card.is_dir()
                });
                if let Some(its_card) = its_card {
                    crate::local::write_json(&its_card.join(CARD_RECORD), last)?;
                }
            }
            // This card's own record.
            _ => return Ok(()),
        }
    }
    let filed = card.join(CARD_RECORD);
    match read_record(&filed)? {
        Some(record) => {
            cx.store.save_last(&record)?;
            std::fs::remove_file(&filed)
                .map_err(|error| Error::Io(format!("{}: {error}", filed.display())))
        }
        None => cx.store.clear_last(game),
    }
}

/// A record that holds extdata this run would not collect is refused: syncing would drop those
/// files from the service.
fn refuse_dropped_extdata(game: &str, extdata: &[ExtdataId], cx: &Context) -> Result<()> {
    let Some(last) = cx.store.load_last(game)? else {
        return Ok(());
    };
    for file in &last.files {
        let Some((key, _)) = file
            .path
            .strip_prefix(EXTDATA_PREFIX)
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        if !extdata.iter().any(|id| id.to_string() == key) {
            return Err(Error::StateInvalid(format!(
                "the last sync of {game} held extdata {key}; pass --extdata-id {key}"
            )));
        }
    }
    Ok(())
}

/// Waits, a few seconds at most, until no Azahar process is left. The emulator's own process
/// has ended by now, but an AppImage's mount helper keeps the AppImage's name for a moment
/// longer, and the push must not be refused for it. A check that cannot run is left to the push.
fn wait_for_azahar_to_go(processes: &Processes) {
    for _ in 0..EXIT_WAIT_MS / EXIT_POLL_MS {
        match processes() {
            Ok(names) if names.iter().any(|name| emulator::is_azahar(name)) => {
                std::thread::sleep(std::time::Duration::from_millis(EXIT_POLL_MS));
            }
            _ => return,
        }
    }
}

/// `3ds wrap`: pull each title, run the emulator, push each after it quits. The emulator is
/// never refused: every failure is a note on standard error. Nothing goes to standard output,
/// and the exit code is the emulator's.
pub(super) fn wrap(
    titles: &[TitleId],
    options: &ClientOptions,
    command: &[String],
    cx: &Context,
) -> i32 {
    if let Err(error) = load_config(cx) {
        return start_unsynced(Some(&error), command);
    }
    // A portable Azahar on Windows keeps its user folder beside the program.
    let exe_dir = command
        .first()
        .and_then(|program| Path::new(program).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let each = |direction: Direction| {
        if direction == Direction::Push {
            wait_for_azahar_to_go(cx.threeds.processes);
        }
        for &title in titles {
            let now = match direction {
                Direction::Pull => cx.now,
                // The push is stamped with the time the emulator quit.
                Direction::Push => (cx.net.clock)(),
            };
            let done = sync_title(
                direction,
                title,
                options,
                exe_dir.as_deref(),
                false,
                now,
                cx,
            );
            match done {
                Ok(synced) => {
                    let mut notes = vec![synced.report.sync.message.clone()];
                    notes.extend(synced.waiting.iter().copied().map(waiting_line));
                    notes.extend(synced.kept.iter().map(|folder| kept_line(folder)));
                    for note in notes.iter().filter(|note| !note.is_empty()) {
                        eprintln!("save-relay: {title}: {note}");
                    }
                }
                Err(error) => eprintln!("save-relay: {title}: {error}"),
            }
        }
    };
    let code = crate::wrap::around(command, || each(Direction::Pull), || each(Direction::Push));
    // Every rotated refresh token is stored by now (`with_remote`, in each sync).
    #[cfg(windows)]
    crate::wrap::finish_console_cleanup();
    code
}

/// `1.5 MiB` style, for people (as `cli::hub` prints it).
fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
