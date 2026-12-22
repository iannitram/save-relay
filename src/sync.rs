//! The engine: each CLI command as one function over a `Remote`, a `LocalStore` and the saves
//! folder. It reads, asks `plan::decide`, then acts through `transfer`, writes `state.json` with
//! `Precondition::Match` on the etag it read (so a second machine pushing at once gets
//! `Error::Changed`, never a lost revision: If-Match on WebDAV, behind a `rev/<n>` claim where
//! (#149), the rev on Dropbox, the claim guard on Google Drive, M9), applies `retention`, and
//! records `LastSynced`. It never knows which service it talks to.
//!
//! `pull` reads the game's open-elsewhere mark (`presence`, M11), asks `plan::decide_with_mark` and
//! writes this machine's mark after a launch that synced; `push` clears it again
//! (docs/adr/0003-baton-wrap-cards-panel.md). Each new history entry gets a save card
//! (`transfer::put_card`, M14), and `pull` starts this machine's play session (`local::Session`)
//! so the card can carry the playtime.

use crate::api::{
    Action, Held, HistoryData, HistoryEntry, PictureData, RepairData, RepairMarker, RestoreData,
    Side, StatusData, SyncData, SyncReport, WhereData, WhereGame,
};
use crate::card::{self, Card, PictureKind};
use crate::error::{Error, Result};
use crate::layout::{entry_name, parse_entry_name, Layout};
use crate::local::LocalStore;
use crate::manifest::Manifest;
use crate::plan::{self, Decision, Intent, ServerView};
use crate::platform::{PathVars, Platform};
use crate::presence::{self, Hold, Mark};
use crate::remote::{ensure_dir, Precondition, Remote, RemoteEntry};
use crate::scan::{entry_of, refuse_case_twins, scan, FileEntry, SaveSet};
use crate::state::{LastSynced, ServerState, FORMAT};
use crate::{glob, retention, stamp, threeds, transfer};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// One command's connection and identity.
pub struct Session<'a> {
    pub remote: &'a dyn Remote,
    pub layout: Layout,
    /// This machine, `layout::device_slug` form.
    pub device: String,
    /// Seconds since the Unix epoch; passed in so tests fix the clock.
    pub now: u64,
}

/// The game a command works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub manifest: Manifest,
    pub saves_dir: PathBuf,
}

/// The player's answer to a conflict (M3). The side not chosen is kept as a history entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolve {
    /// Take the server's saves; upload the local ones as a backup entry first.
    KeepServer,
    /// Push the local saves; the server's current entry stays in history.
    KeepLocal,
}

/// How many safety copies of replaced saves a pull keeps per game (K6).
pub const SAFETY_KEEP: usize = 3;

/// Before Play (M1, M3, M5, M11). Read the server state, then the mark when reachable
/// (`read_mark`: no file, or one that does not parse, is no mark), then
/// `plan::decide_with_mark(Intent::Launch, ..)`: Noop; Adopt (record
/// only); Pull (download the current entry); Push (offline play caught up: upload as a new
/// revision); Offline (touch nothing, `Action::Offline`); Conflict (touch nothing,
/// `Action::Conflict`) unless `resolve` is given, which settles it as described on `Resolve`;
/// Held (another machine's mark and not `anyway`: touch nothing, `Action::Held`, `held` set).
/// After Noop, Adopt, Pull or Push, even a resolved conflict, this machine writes its mark
/// (`write_mark`) and starts its play session (`local::Session`, M14); offline and an unresolved
/// conflict write nothing. The report carries both sides' cards when there are two (M14).
pub fn pull(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    anyway: bool,
) -> Result<SyncReport> {
    sync(
        s,
        game,
        store,
        resolve,
        Intent::Launch,
        anyway,
        Ending::Quit,
    )
}

/// `pull` with the player's answer to the choice a waiting `wrap` asked. `resolve` holds even
/// when the server changed since the question (`Ending::holds_choice`).
pub(crate) fn pull_chosen(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    anyway: bool,
) -> Result<SyncReport> {
    sync(
        s,
        game,
        store,
        resolve,
        Intent::Launch,
        anyway,
        Ending::Chosen,
    )
}

/// `pull` (`Ending::Quit`), `pull_chosen` (`Ending::Chosen`) or `pull_for_answer`
/// (`Ending::Answered`) while the caller holds the game's lock across a larger mirrored operation.
pub(crate) fn pull_unlocked(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    anyway: bool,
    ending: Ending,
) -> Result<SyncReport> {
    sync_unlocked(s, game, store, resolve, Intent::Launch, anyway, ending)
}

/// After the game quits (M2, M3, M5, M11). `plan::decide(Intent::Exit, ..)`, then: Push (upload,
/// new revision with this device and time, then the record, then retention, best-effort);
/// unreachable is `Action::Deferred`; the rest as in `pull`. The mark is not read to decide: at exit `decide_with_mark` ignores it.
/// After Noop, Adopt, Pull (a resolved conflict) or Push, `clear_mark` removes `playing.json`, but
/// only when it names this device: another machine's mark stays. A `deferred` push and an
/// unresolved conflict leave it, since the saves are still only here.
///
/// Each new entry gets a card (`card::for_push`: the session start for playtime, the sidecar's
/// place and picture) through `transfer::put_card` after the MOVE and before `state.json`. After
/// a synced exit the session start is cleared; a `deferred` or unresolved push keeps it.
pub fn push(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
) -> Result<SyncReport> {
    sync(s, game, store, resolve, Intent::Exit, false, Ending::Quit)
}

/// Run `push` while the caller holds the game's lock across a larger mirrored operation.
pub(crate) fn push_unlocked(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
) -> Result<SyncReport> {
    sync_unlocked(s, game, store, resolve, Intent::Exit, false, Ending::Quit)
}

/// A push while the game keeps running (a phone app went to the background; owner ruling
/// 2026-12-05: "Keep the lock until quit"). It decides and uploads exactly as `push` does, but
/// after a sync this device keeps its open-elsewhere mark (M11) and its play session (M14):
/// another machine still sees the game as open here, and the quit's card counts the whole
/// session. A mark that is gone is written back for this device; another machine's mark is
/// never touched. A `deferred` or unresolved checkpoint changes nothing, as a push would.
/// Only `push` (the real quit) clears the mark.
pub fn checkpoint(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
) -> Result<SyncReport> {
    sync(
        s,
        game,
        store,
        resolve,
        Intent::Exit,
        false,
        Ending::Checkpoint,
    )
}

/// Run `checkpoint` while the caller holds the game's lock across a larger mirrored operation.
pub(crate) fn checkpoint_unlocked(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
) -> Result<SyncReport> {
    sync_unlocked(
        s,
        game,
        store,
        resolve,
        Intent::Exit,
        false,
        Ending::Checkpoint,
    )
}

/// `pull` for a late `answer`, given while no `wrap` runs the game: it decides and transfers as
/// `pull` does, but starts nothing, so no mark is written and no play session starts. The mark
/// and session an ended session of this device left from before the choice (`asked`, seconds
/// since the Unix epoch) are cleared; later ones stay. `resolve` holds even when the server
/// changed since the question (`Ending::holds_choice`).
pub(crate) fn pull_for_answer(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    anyway: bool,
    asked: u64,
) -> Result<SyncReport> {
    sync(
        s,
        game,
        store,
        resolve,
        Intent::Launch,
        anyway,
        Ending::Answered { asked },
    )
}

/// How an exit-side sync ends the play session: a quit clears the mark and the session start,
/// a checkpoint keeps both. A launch ignores it, except one that carries the answer to a pending
/// choice: `Chosen` before the game starts (`pull_chosen`), `Answered` when it is late and
/// starts no game (`pull_for_answer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    Quit,
    Checkpoint,
    Chosen,
    Answered { asked: u64 },
}

impl Ending {
    /// Whether `resolve` is the player's answer to a pending choice. The server can change
    /// between the question and the answer (a cloud that was down is back and the merge gave the
    /// other device's save a higher revision), and the table then finds a plain pull or push
    /// that would do the opposite of the answer (#852). Any other `resolve` only settles a
    /// conflict the table finds, so a script that always passes one never drops a newer save.
    fn holds_choice(self) -> bool {
        matches!(self, Ending::Chosen | Ending::Answered { .. })
    }
}

// The mark (M11) is read and written by `pull`, and cleared by `push`; the session start (M14)
// follows it; the cards (M14) travel with each new entry.
fn sync(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    intent: Intent,
    anyway: bool,
    ending: Ending,
) -> Result<SyncReport> {
    let id = &game.manifest.id;
    let _lock = crate::lock::acquire(&store.dirs().data, id)?;
    sync_unlocked(s, game, store, resolve, intent, anyway, ending)
}

fn sync_unlocked(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    resolve: Option<Resolve>,
    intent: Intent,
    anyway: bool,
    ending: Ending,
) -> Result<SyncReport> {
    let id = &game.manifest.id;
    // #365: the flag goes up before an exit-side push reads or sends anything, so a process that
    // ends mid-push leaves it; only a sync that leaves the saves in step lowers it (below).
    let flag_note = match intent {
        Intent::Exit => store
            .mark_push_waiting(id, s.now)
            .err()
            .map(|error| format!("Could not mark the push as waiting: {error}.")),
        Intent::Launch => None,
    };
    let (state, pre, reachable) = read_server(s, id)?;
    if let Some(state) = &state {
        check_strict_scope(game, &state.save_set())?;
    }
    // Offline is decided from this same state read: do not treat a failed mark read as free
    // and then retry state, which could recover and allow a launch to publish without a mark.
    let hold = match intent {
        Intent::Launch if reachable => launch_hold(s, id)?,
        _ => Hold::Free,
    };
    let (local, skipped_links) = crate::scan::scan_with_skipped_links(
        &game.saves_dir,
        &game.manifest.include,
        &game.manifest.exclude,
    )?;
    check_threeds_set(game, &local, "local")?;
    let last = store.load_last(id)?;
    let view = server_view(state.as_ref(), reachable);
    // The sidecar's place and picture for the cards, and a note for each part left out.
    let mut found = found_in(&game.saves_dir);
    if !skipped_links.is_empty() {
        found.notes.push(format!(
            "symbolic links skipped: {}",
            skipped_links.join(", ")
        ));
    }
    // S12: a file this manifest leaves out, but a revision holds, is part of the local set.
    let folder = canonical_saves_folder(&game.saves_dir);
    let synced_files = synced_files(last.as_ref(), &folder);
    let server_files = state
        .as_ref()
        .map(|state| transfer::without_reserved(&state.save_set()))
        .unwrap_or_default();
    let mut local = carry_left_out(local, &[&synced_files, &server_files], game)?;
    let mut left_out = missing_left_out(&local, &server_files, game);
    let has_local = !local.is_empty();
    let mut data = SyncData {
        game: id.clone(),
        action: Action::Noop,
        revision: state.as_ref().and(last.as_ref()).map(|last| last.revision),
        server: state.as_ref().map(server_side),
        local: local_side(s, &local, last.as_ref()),
        backup: None,
        counts: transfer::Counts::default(),
        message: "No saves transferred.".into(),
    };
    let mut held = None;
    let mut safety_copy = None;
    // The entry `state.json` names once this command is done; `None` without a server state.
    let mut server_entry = state.as_ref().map(|state| state.entry.clone());
    let mut decision = plan::decide_with_mark_for_folder(
        intent,
        &hold,
        anyway,
        &local,
        last.as_ref(),
        &folder,
        &view,
    );
    let mut resolve = resolve;
    if ending.holds_choice() {
        match (resolve, decision) {
            (Some(Resolve::KeepLocal), Decision::Pull) => {
                decision = Decision::Conflict;
                // Nothing here to keep (a folder that is not mounted): ask again rather than
                // take the server's saves or publish a deletion.
                if !has_local {
                    resolve = None;
                }
            }
            (Some(Resolve::KeepServer), Decision::Push) if state.is_some() => {
                decision = Decision::Conflict;
            }
            _ => {}
        }
    }
    if decision == Decision::Conflict {
        match resolve {
            Some(Resolve::KeepServer) => {
                let taken = history_names(s, id)?;
                let entry = fresh_entry(s.now, &s.device, &taken);
                data.counts = transfer::upload_entry(
                    s.remote,
                    &s.layout,
                    id,
                    &entry,
                    &game.saves_dir,
                    &local,
                )?;
                // The kept backup carries this machine's card too; it is no session's push, so no playtime.
                let card = card_of(s, &found, None);
                write_card(s, id, &entry, &card, &mut found);
                mark_conflict_loser(s, id, &entry)?;
                data.backup = Some(entry);
                decision = Decision::Pull;
            }
            Some(Resolve::KeepLocal) => {
                // The set to publish holds no two names that differ only in case, checked
                // before anything is marked, downloaded or uploaded.
                let mut kept = local.clone();
                kept.files.extend(left_out.iter().cloned());
                sort_by_path(&mut kept);
                refuse_case_twins(&kept.files)?;
                data.backup = state.as_ref().map(|state| state.entry.clone());
                if let Some(entry) = data.backup.as_deref() {
                    mark_conflict_loser(s, id, entry)?;
                }
                decision = Decision::Push;
                // A left-out file this machine does not have comes down from the current
                // revision first, so the new one keeps it (S12).
                if let Some(state) = state.as_ref().filter(|_| !left_out.is_empty()) {
                    let wanted = SaveSet {
                        files: std::mem::take(&mut left_out),
                    };
                    let root = store.safety_root(id);
                    let (counts, _, leftovers) = transfer::download_entry_guarded(
                        s.remote,
                        &s.layout,
                        id,
                        &state.entry,
                        &wanted,
                        &game.saves_dir,
                        &SaveSet::default(),
                        transfer::Safety {
                            root: &root,
                            now: s.now,
                        },
                    )?;
                    data.counts.downloaded = counts.downloaded;
                    found.notes.extend(leftovers);
                    local = kept;
                }
            }
            None => {}
        }
    }
    if decision == Decision::Push && !left_out.is_empty() {
        return Err(Error::Io(format!(
            "not pushed: this machine's manifest leaves out {} and it is not on this machine; restore the current history entry, or make the manifests agree (docs/manifest.md)",
            left_out
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    match decision {
        Decision::Noop => {}
        Decision::Adopt | Decision::Pull => {
            let state = state.as_ref().ok_or_else(|| {
                Error::StateInvalid("sync decision requires a server revision".into())
            })?;
            let files = if decision == Decision::Pull {
                let wanted = transfer::without_reserved(&state.save_set());
                // K6: the replaced files are kept first, and a save the game writes meanwhile
                // stops the pull with nothing replaced.
                let root = store.safety_root(id);
                let (counts, copy, leftovers) = transfer::download_entry_guarded(
                    s.remote,
                    &s.layout,
                    id,
                    &state.entry,
                    &wanted,
                    &game.saves_dir,
                    &local,
                    transfer::Safety {
                        root: &root,
                        now: s.now,
                    },
                )?;
                if copy.is_some() {
                    store.prune_safety(id, SAFETY_KEEP);
                }
                safety_copy = copy.map(|dir| dir.display().to_string());
                found.notes.extend(leftovers);
                data.counts.downloaded = counts.downloaded;
                data.counts.deleted = counts.deleted;
                data.action = Action::Pulled;
                wanted
            } else {
                data.action = Action::Adopted;
                local
            };
            let at = (state.revision, state.entry.as_str());
            record_sync(s, store, id, at, &files, &game.saves_dir)?;
            data.revision = Some(state.revision);
            let verb = if decision == Decision::Pull {
                "Pulled"
            } else {
                "Adopted"
            };
            data.message = format!(
                "{verb} revision {} from {} ({}).",
                state.revision, state.device, state.time
            );
        }
        Decision::Push => {
            let revision = state
                .as_ref()
                .map_or(0, |state| state.revision)
                .checked_add(1)
                .ok_or_else(|| Error::StateInvalid("revision overflow".into()))?;
            let taken = history_names(s, id)?;
            let entry = fresh_entry(s.now, &s.device, &taken);
            let downloaded = data.counts.downloaded;
            data.counts =
                transfer::upload_entry(s.remote, &s.layout, id, &entry, &game.saves_dir, &local)?;
            data.counts.downloaded = downloaded;
            // The playtime is the session's, and only an exit has one: a launch's push is no play.
            let started = match intent {
                Intent::Exit => session_start(store, id, &mut found.notes),
                Intent::Launch => None,
            };
            if found.picture.is_none() {
                if let Some(started) = started {
                    add_steam_screenshot(id, started, s.now, &mut found);
                }
            }
            let card = card_of(s, &found, started);
            write_card(s, id, &entry, &card, &mut found);
            let next = ServerState {
                format: FORMAT,
                game: id.clone(),
                revision,
                device: s.device.clone(),
                time: stamp::rfc3339(s.now),
                entry: entry.clone(),
                files: local.files.clone(),
            };
            if let Err(error) = write_state(s, Some(store), id, revision, &entry, &next, &pre) {
                if error == Error::Changed
                    && claim_looks_stranded(s, id, revision, &pre, state.as_ref())
                {
                    return Err(Error::ChangedRepair(format!(
                        "another machine changed the saves on the server meanwhile; if a revision claim was stranded, inspect it with `save-relay repair {id}`"
                    )));
                }
                return Err(error);
            }
            server_entry = Some(entry.clone());
            let at = (revision, entry.as_str());
            record_sync(s, store, id, at, &local, &game.saves_dir)?;
            prune_after_publish(s, id, data.backup.as_deref(), &entry, revision);
            data.action = Action::Pushed;
            data.revision = Some(revision);
            data.server = Some(server_side(&next));
            data.message = format!(
                "Pushed revision {revision} from {} ({}).",
                next.device, next.time
            );
        }
        Decision::Offline => {
            data.action = match intent {
                Intent::Launch => Action::Offline,
                Intent::Exit => Action::Deferred,
            };
            data.revision = None;
            data.message = "Playing offline: saves will upload next time.".into();
        }
        Decision::Conflict => {
            data.action = Action::Conflict;
            data.revision = None;
            data.message = "Local and server saves changed: choose which to keep.".into();
        }
        Decision::Held => match hold {
            Hold::Elsewhere { device, since } => {
                let by = Held { device, since };
                data.action = Action::Held;
                data.revision = None;
                data.message = held_message(&by);
                held = Some(by);
            }
            Hold::Free | Hold::Mine => {
                unreachable!("decide_with_mark answers Held only for another machine's mark")
            }
        },
    }
    if let Some(note) = flag_note {
        data.message = format!("{} {note}", data.message);
    }
    if synced(data.action) {
        // The saves are in step: a push that was waiting (this one, or an earlier one cut short)
        // is done. Not the command's error.
        if let Err(error) = store.clear_push_waiting(id) {
            data.message = format!(
                "{} Could not clear the push-waiting flag: {error}.",
                data.message
            );
        }
        let outcome = match (intent, ending) {
            (Intent::Launch, Ending::Answered { asked }) => clear_ended_mark(s, id, asked),
            (Intent::Launch, _) => write_mark(s, id, data.revision),
            (Intent::Exit, Ending::Quit) => clear_mark(s, id),
            (Intent::Exit, _) => keep_mark(s, store, id, data.revision),
        };
        if let Err(error) = outcome {
            let verb = match (intent, ending) {
                (Intent::Exit, Ending::Quit) | (_, Ending::Answered { .. }) => "clear",
                _ => "write",
            };
            // The saves are already in step; the mark is advice, so this is not the command's error.
            data.message = format!("{} Could not {verb} playing.json: {error}.", data.message);
        }
        // A quit ends the game, so a mark a checkpoint left waiting is no longer wanted (#490).
        if (intent, ending) == (Intent::Exit, Ending::Quit) {
            if let Err(error) = store.clear_mark_waiting(id) {
                data.message = format!(
                    "{} Could not clear the mark-waiting flag: {error}.",
                    data.message
                );
            }
        }
        // The playtime start follows the mark (M14): a launch that synced starts the session, an
        // exit that synced ends it. Not the command's error either.
        let session = match (intent, ending) {
            (Intent::Launch, Ending::Answered { asked }) => {
                store.load_session(id).and_then(|old| match old {
                    Some(old) if old.started <= asked => store.clear_session(id),
                    _ => Ok(()),
                })
            }
            (Intent::Launch, _) => store.save_session(&crate::local::Session {
                format: crate::local::FORMAT,
                game: id.clone(),
                started: s.now,
            }),
            (Intent::Exit, Ending::Quit) => store.clear_session(id),
            // The game goes on: its session goes on too.
            (Intent::Exit, _) => Ok(()),
        };
        if let Err(error) = session {
            data.message = format!(
                "{} Could not update the session start: {error}.",
                data.message
            );
        }
    }
    let server_card = match &server_entry {
        Some(entry) => match transfer::read_card(s.remote, &s.layout, id, entry) {
            Ok(card) => card,
            Err(error) => {
                found.notes.push(format!("card not read: {error}"));
                None
            }
        },
        None => None,
    };
    let local_card = has_local.then(|| card_of(s, &found, None));
    for note in &found.notes {
        data.message = format!("{} {}.", data.message, one_line(note));
    }
    Ok(SyncReport {
        sync: data,
        held,
        server_card,
        local_card,
        safety_copy,
    })
}

fn check_strict_scope(game: &Game, set: &SaveSet) -> Result<()> {
    if game.manifest.strict_scope {
        if let Some(file) = set.files.iter().find(|file| {
            !glob::selected(&game.manifest.include, &game.manifest.exclude, &file.path)
        }) {
            return Err(Error::StateInvalid(format!(
                "remote path outside strict manifest scope: {}",
                file.path
            )));
        }
    }
    check_threeds_set(game, set, "remote")
}

/// A 3DS game's save set must keep to the 3DS contract (`threeds::layout::check_set`): checked on
/// every remote read beside the strict scope, and on the local set before a sync.
fn check_threeds_set(game: &Game, set: &SaveSet, side: &str) -> Result<()> {
    if threeds::layout::is_title_game(&game.manifest.id) {
        threeds::layout::check_set(set)
            .map_err(|refused| Error::StateInvalid(format!("{side} 3DS save set: {refused}")))?;
    }
    Ok(())
}

/// What this machine's saves folder says about a card: the sidecar's place and checked picture,
/// and one note (a short line for `message`) for each part that was left out.
#[derive(Debug, Default)]
struct Found {
    /// The sidecar's place as written; `card::for_push` cleans it.
    place: Option<String>,
    picture: Option<(PictureKind, Vec<u8>)>,
    notes: Vec<String>,
}

/// A note as one line of `message`: each control character, a newline included, becomes a space.
/// A note can quote the sidecar's picture path, and that path is not checked for control characters.
fn one_line(note: &str) -> String {
    note.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Read the sidecar (`card::SIDECAR`) in `saves_dir` and the picture it names. Nothing there is
/// nothing found, with no note; a bad sidecar or picture is a note, never an error.
fn found_in(saves_dir: &Path) -> Found {
    let mut found = Found::default();
    let text = match fs::read_to_string(saves_dir.join(card::SIDECAR)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return found,
        Err(error) => {
            found.notes.push(format!("sidecar left out: {error}"));
            return found;
        }
    };
    let sidecar = match card::parse_sidecar(&text) {
        Ok(sidecar) => sidecar,
        Err(note) => {
            found.notes.push(note);
            return found;
        }
    };
    found.place = sidecar.place;
    if let Some(relative) = sidecar.picture {
        match read_picture(&saves_dir.join(&relative)) {
            Ok(bytes) => match card::check_picture(&bytes) {
                Ok(kind) => found.picture = Some((kind, bytes)),
                Err(note) => found.notes.push(note),
            },
            Err(note) => found.notes.push(note),
        }
    }
    found
}

/// The picture's bytes, read to one byte past the size limit, so a huge file is refused by
/// `card::check_picture` without being loaded whole.
fn read_picture(path: &Path) -> std::result::Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|error| format!("picture left out: {error}"))?;
    let mut bytes = Vec::new();
    file.take(card::MAX_PICTURE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("picture left out: {error}"))?;
    Ok(bytes)
}

/// The card for this machine's saves at `s.now`, with a playtime from `started` (`None` for no
/// playtime).
fn card_of(s: &Session, found: &Found, started: Option<u64>) -> Card {
    card::for_push(
        &s.device,
        s.now,
        started,
        found.place.as_deref(),
        found.picture.as_ref().map(|(kind, _)| *kind),
    )
}

/// For a wrapped Steam game, use its newest screenshot captured during this play session when
/// the port did not supply a checked sidecar picture. Any lookup or validation failure only
/// leaves the optional card picture out.
fn add_steam_screenshot(game: &str, started: u64, now: u64, found: &mut Found) {
    let Some(app_id) = game.strip_prefix("steam-").and_then(|id| id.parse().ok()) else {
        return;
    };
    let env = |name: &str| std::env::var(name).ok();
    let platform = Platform::current();
    let vars = match PathVars::from_env(platform, &env) {
        Ok(vars) => vars,
        Err(error) => {
            found
                .notes
                .push(format!("Steam screenshot left out: {error}"));
            return;
        }
    };
    let root = match crate::steam::find_root(platform, &vars, &env) {
        Ok(root) => root,
        Err(error) => {
            found
                .notes
                .push(format!("Steam screenshot left out: {error}"));
            return;
        }
    };
    let Some(path) = crate::steam::screenshot_file(&root, app_id, started, now) else {
        return;
    };
    match read_picture(&path)
        .and_then(|bytes| card::check_picture(&bytes).map(|kind| (kind, bytes)))
    {
        Ok(picture) => found.picture = Some(picture),
        Err(note) => found.notes.push(note),
    }
}

/// The session start (M14) for a push at exit. Unreadable is a note and no playtime, never an
/// error: the card is optional.
fn session_start(store: &LocalStore, game: &str, notes: &mut Vec<String>) -> Option<u64> {
    match store.load_session(game) {
        Ok(session) => session.map(|session| session.started),
        Err(error) => {
            notes.push(format!("playtime left out: {error}"));
            None
        }
    }
}

/// Write the card and picture of a new entry. A failure is a note, not an error: the entry is
/// complete, so the save still goes up (a crash in between also reads as `card: null`).
fn write_card(s: &Session, game: &str, entry: &str, card: &Card, found: &mut Found) {
    let picture = found
        .picture
        .as_ref()
        .map(|(kind, bytes)| (kind.file_name(), bytes.as_slice()));
    if let Err(error) = transfer::put_card(s.remote, &s.layout, game, entry, card, picture) {
        found.notes.push(format!("card left out: {error}"));
    }
}

/// The line `pull` and `status` give for another machine's mark (M11).
fn held_message(held: &Held) -> String {
    format!("{} has the game open since {}.", held.device, held.since)
}

/// The actions after which this machine's saves and the server's revision agree, so the mark is
/// written (launch) or cleared (exit). Not after `offline`, `deferred`, an unresolved `conflict`
/// or `held`: then the saves are still only here, or nothing was decided.
pub(crate) fn synced(action: Action) -> bool {
    matches!(
        action,
        Action::Noop | Action::Adopted | Action::Pulled | Action::Pushed
    )
}

/// This game's mark (M11). No file, and a file that is not a valid `Mark` (a broken mark is no
/// mark), are `None`. An unreachable server is an error: it is not "no mark".
fn read_mark(s: &Session, game: &str) -> Result<Option<Mark>> {
    fetch_mark(s, game)
}

/// The hold a reachable launch (or `status`) sees. A failed mark read is an error, even
/// when the state read succeeded: the other machine's mark may still be there.
fn launch_hold(s: &Session, game: &str) -> Result<Hold> {
    match read_mark(s, game) {
        Ok(mark) => Ok(presence::check(mark.as_ref(), &s.device)),
        Err(error) => Err(error),
    }
}

/// Writes this machine's mark after a launch that synced (M11). `Precondition::Any`: the mark is
/// advice and takes no part in the compare-and-swap of `state.json`. The game's folder is made
/// first, for a game nothing was ever pushed for.
fn write_mark(s: &Session, game: &str, revision_read: Option<u64>) -> Result<()> {
    let mark = Mark {
        format: presence::FORMAT,
        device: s.device.clone(),
        since: stamp::rfc3339(s.now),
        revision_read,
    };
    ensure_dir(s.remote, &s.layout.game_dir(game))?;
    s.remote.put(
        &s.layout.playing_path(game),
        mark.to_json().as_bytes(),
        &Precondition::Any,
    )?;
    Ok(())
}

/// Removes `playing.json` only when it names this device (M11): read, `presence::check` is `Mine`,
/// then delete. Another machine's mark, and a broken one, stay. A file already gone is fine.
fn clear_mark(s: &Session, game: &str) -> Result<()> {
    let mark = match read_mark(s, game) {
        Err(Error::Unreachable(_)) => return Ok(()),
        other => other?,
    };
    if presence::check(mark.as_ref(), &s.device) != Hold::Mine {
        return Ok(());
    }
    match s.remote.delete(&s.layout.playing_path(game)) {
        Err(Error::NotFound(_)) => Ok(()),
        other => other,
    }
}

/// `clear_mark` for a late answer: only a mark this device wrote no later than `asked`, when the
/// choice was written. A newer one belongs to a session started since, which may still run.
pub(crate) fn clear_ended_mark(s: &Session, game: &str, asked: u64) -> Result<()> {
    let mark = match read_mark(s, game) {
        Err(Error::Unreachable(_)) => return Ok(()),
        other => other?,
    };
    let newer = mark
        .as_ref()
        .is_some_and(|mark| stamp::parse_rfc3339(&mark.since).is_none_or(|since| since > asked));
    if newer {
        return Ok(());
    }
    clear_mark(s, game)
}

/// After a checkpoint that synced (#490): this device's mark stays as it is. When no mark is
/// there, this device's is written back with ACNH's conditional write (`Precondition::Absent`,
/// read and retry twice), unless another machine has pushed a newer revision (`moved_on`). Another
/// machine's mark is left alone. A settled outcome clears the mark-waiting flag; a failed write or
/// an unreachable server raises it for `remark`, but the push result itself is unchanged.
fn keep_mark(s: &Session, store: &LocalStore, game: &str, revision: Option<u64>) -> Result<()> {
    match keep_or_write_mark(s, store, game, revision) {
        Ok(_) => {
            let _ = store.clear_mark_waiting(game);
            Ok(())
        }
        Err(Error::Unreachable(_)) => {
            // Today this dropped the mark; the flag remembers it for `remark` (#490).
            let _ = store.mark_mark_waiting(game, s.now);
            Ok(())
        }
        Err(error) => {
            let _ = store.mark_mark_waiting(game, s.now);
            Err(error)
        }
    }
}

/// A delayed write of this machine's open-elsewhere mark, ported from ACNH's `remark()` and the
/// runtime's `resume()` (#490). It runs only when a checkpoint left the mark waiting: it writes
/// the mark with `write_mark_absent`, checks `moved_on` first, and clears the mark-waiting flag on
/// `Kept`, `Elsewhere` or `MovedOn`. An unreachable server or a failed write keeps the flag for the
/// next try.
pub fn remark(s: &Session, game: &str, store: &LocalStore) -> Result<RemarkOutcome> {
    if !store.mark_waiting(game) {
        return Ok(RemarkOutcome::NotWaiting);
    }
    let _lock = crate::lock::acquire(&store.dirs().data, game)?;
    if !store.mark_waiting(game) {
        return Ok(RemarkOutcome::NotWaiting);
    }
    let revision_read = store.load_last(game)?.map(|last| last.revision);
    let outcome = remark_on_unlocked(s, game, store, revision_read)?;
    store.clear_mark_waiting(game)?;
    Ok(outcome)
}

/// Settle a waiting open-elsewhere mark on one cloud while the caller holds the game's lock
/// (#776). Does not clear `mark_waiting` so `mirror::run::remark_mirrored` can try both clouds.
pub(crate) fn remark_on_unlocked(
    s: &Session,
    game: &str,
    store: &LocalStore,
    revision_read: Option<u64>,
) -> Result<RemarkOutcome> {
    Ok(match keep_or_write_mark(s, store, game, revision_read)? {
        MarkHold::Kept => RemarkOutcome::Kept,
        MarkHold::Elsewhere => RemarkOutcome::Elsewhere,
        MarkHold::MovedOn => RemarkOutcome::MovedOn,
    })
}

/// Remove this device's own `playing.json` on a best-effort basis when another cloud moved on.
pub(crate) fn clear_own_mark_best_effort(s: &Session, game: &str) {
    let _ = clear_mark(s, game);
}

/// Take back a launch that synced but whose game never starts (#865): this device's own mark on
/// each cloud in `clouds`, and the play session start. Best effort, under the game's lock; the
/// saves stay in step.
pub(crate) fn undo_launch(clouds: &[&Session], game: &str, store: &LocalStore) {
    let Ok(_lock) = crate::lock::acquire(&store.dirs().data, game) else {
        return;
    };
    for cloud in clouds {
        clear_own_mark_best_effort(cloud, game);
    }
    let _ = store.clear_session(game);
}

/// What happened to this machine's open-elsewhere mark in a delayed write (#490).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkHold {
    /// This machine's mark is on the server (written now, or already there).
    Kept,
    /// Another machine's mark is there; it was left alone.
    Elsewhere,
    /// Another machine pushed a newer revision; nothing was written.
    MovedOn,
}

/// The result of `remark` (#490).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemarkOutcome {
    /// The mark-waiting flag was not set: nothing to do.
    NotWaiting,
    /// This machine's mark is on the server.
    Kept,
    /// Another machine's mark is there; it was left alone.
    Elsewhere,
    /// Another machine pushed a newer revision; nothing was written.
    MovedOn,
}

/// The mark logic shared by `keep_mark` and `remark` (#490): leave another machine's mark, leave
/// this machine's own mark as it is, and only write a missing one when the server has not moved on.
fn keep_or_write_mark(
    s: &Session,
    store: &LocalStore,
    game: &str,
    revision_read: Option<u64>,
) -> Result<MarkHold> {
    match read_mark(s, game)? {
        Some(mark) => Ok(if presence::check(Some(&mark), &s.device) == Hold::Mine {
            MarkHold::Kept
        } else {
            MarkHold::Elsewhere
        }),
        None => {
            if moved_on(s, game, store)? {
                return Ok(MarkHold::MovedOn);
            }
            write_mark_absent(s, game, revision_read)
        }
    }
}

/// ACNH's moved-on check (#490): another machine has pushed a revision newer than the one this
/// machine last synced (or any revision when this machine has never synced), so a delayed mark
/// write must not happen. An unreachable server is an error, so the caller keeps the mark-waiting
/// flag.
fn moved_on(s: &Session, game: &str, store: &LocalStore) -> Result<bool> {
    let last_rev = store.load_last(game)?.map_or(0, |last| last.revision);
    let (state, _, reachable) = read_server(s, game)?;
    if !reachable {
        return Err(Error::Unreachable(format!(
            "cannot check whether {game} moved on"
        )));
    }
    Ok(state.is_some_and(|state| state.revision > last_rev))
}

/// ACNH's conditional write (#490): read `playing.json`, `ensure_dir`, then `put` with
/// `Precondition::Absent`, tried twice and re-reading each time, so a mark another machine writes
/// between the read and the write survives and two devices racing leave exactly one mark.
fn write_mark_absent(s: &Session, game: &str, revision_read: Option<u64>) -> Result<MarkHold> {
    let mark = Mark {
        format: presence::FORMAT,
        device: s.device.clone(),
        since: stamp::rfc3339(s.now),
        revision_read,
    };
    let path = s.layout.playing_path(game);
    for _ in 0..2 {
        match s.remote.get(&path) {
            Ok((bytes, _)) => {
                let parsed = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| Mark::from_json(text).ok());
                return Ok(
                    if presence::check(parsed.as_ref(), &s.device) == Hold::Mine {
                        MarkHold::Kept
                    } else {
                        MarkHold::Elsewhere
                    },
                );
            }
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        ensure_dir(s.remote, &s.layout.game_dir(game))?;
        match s
            .remote
            .put(&path, mark.to_json().as_bytes(), &Precondition::Absent)
        {
            Ok(_) => return Ok(MarkHold::Kept),
            Err(Error::Changed) => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(MarkHold::Elsewhere)
}

fn server_side(state: &ServerState) -> Side {
    Side {
        device: state.device.clone(),
        time: state.time.clone(),
        revision: Some(state.revision),
    }
}

/// The server's `state.json` as `pull`, `push` and `status` read it: the state (`None` when
/// there is none), the precondition a write must meet (`Match` on the etag read, `Absent` when
/// there is no state), and whether the server answered. Unreachable is not an error here.
fn read_server(s: &Session, id: &str) -> Result<(Option<ServerState>, Precondition, bool)> {
    match s.remote.get(&s.layout.state_path(id)) {
        Ok((bytes, etag)) => {
            let text = std::str::from_utf8(&bytes)
                .map_err(|error| Error::StateInvalid(error.to_string()))?;
            let state = ServerState::from_json(text)?;
            if state.game != *id {
                return Err(Error::StateInvalid("state belongs to another game".into()));
            }
            Ok((Some(state), Precondition::Match(etag), true))
        }
        Err(Error::NotFound(_)) => Ok((None, Precondition::Absent, true)),
        Err(Error::Unreachable(_)) => Ok((None, Precondition::Absent, false)),
        Err(error) => Err(error),
    }
}

/// The files of the last sync, when its record describes `folder` (`decide_for_folder`'s rule).
fn synced_files(last: Option<&LastSynced>, folder: &str) -> SaveSet {
    last.filter(|last| {
        last.saves_folder
            .as_deref()
            .is_none_or(|saved| saved == folder)
    })
    .map(|last| transfer::without_reserved(&last.save_set()))
    .unwrap_or_default()
}

/// S12: a revision can hold files this machine's manifest leaves out, because another machine's
/// include and exclude patterns are wider, and a pull writes them here. Each file of `records`
/// (the last sync, the current revision, an entry being restored) that the manifest leaves out
/// and that is on disk joins the local set with what is on disk, like a scanned save: unchanged,
/// it is not read as a change; edited here, it is (M3); replaced or deleted by a pull, it is
/// copied first (K6). A strict manifest never reads outside its patterns (ADR 0010). A set that
/// then holds two names that differ only in case is refused, as in a scan.
fn carry_left_out(mut local: SaveSet, records: &[&SaveSet], game: &Game) -> Result<SaveSet> {
    let manifest = &game.manifest;
    if manifest.strict_scope {
        return Ok(local);
    }
    // The first record to name a file wins the spelling on a case-folding file system, so the
    // last sync comes first: a file renamed elsewhere only in case is not a change made here.
    for file in records.iter().flat_map(|record| &record.files) {
        if holds(&local, &file.path)
            || glob::selected(&manifest.include, &manifest.exclude, &file.path)
        {
            continue;
        }
        // A record's path is not trusted: it must stay inside the saves folder, and no
        // symbolic link is followed. Such a file counts as not on this machine.
        let path = transfer::local_path(&game.saves_dir, &file.path);
        if transfer::check_save_path(&file.path).is_err()
            || transfer::check_no_link(&game.saves_dir, &path).is_err()
        {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file() {
            local
                .files
                .push(entry_of(&path, file.path.clone(), &metadata)?);
        }
    }
    sort_by_path(&mut local);
    refuse_case_twins(&local.files)?;
    Ok(local)
}

/// The files of the current revision that the manifest leaves out and this machine does not
/// have: a push refuses to go ahead without them. Names compare without case on every OS: a file
/// this machine has under another case is not missing, and both names in one revision would
/// collide on Dropbox, Windows and macOS.
fn missing_left_out(local: &SaveSet, server: &SaveSet, game: &Game) -> Vec<FileEntry> {
    let manifest = &game.manifest;
    server
        .files
        .iter()
        .filter(|file| {
            !local
                .files
                .iter()
                .any(|have| have.path.to_lowercase() == file.path.to_lowercase())
                && !glob::selected(&manifest.include, &manifest.exclude, &file.path)
        })
        .cloned()
        .collect()
}

/// Whether `set` names `path`, without case where the file system folds it.
fn holds(set: &SaveSet, path: &str) -> bool {
    set.files.iter().any(|file| {
        if transfer::FOLD_CASE {
            file.path.to_lowercase() == path.to_lowercase()
        } else {
            file.path == path
        }
    })
}

fn sort_by_path(set: &mut SaveSet) {
    set.files
        .sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
}

/// What `plan::decide_with_mark` gets as the server's side (reserved names left out).
fn server_view(state: Option<&ServerState>, reachable: bool) -> ServerView {
    match state {
        Some(state) => ServerView::At {
            revision: state.revision,
            entry: state.entry.clone(),
            files: transfer::without_reserved(&state.save_set()),
        },
        None if reachable => ServerView::Empty,
        None => ServerView::Unreachable,
    }
}

/// This machine's side: the newest save file's time, `None` when there are no saves.
fn local_side(s: &Session, local: &SaveSet, last: Option<&LastSynced>) -> Option<Side> {
    local.newest_mtime().map(|mtime| Side {
        device: s.device.clone(),
        time: stamp::rfc3339(mtime),
        revision: last.map(|last| last.revision),
    })
}

/// The local files differ from the last sync, or exist with no sync yet.
fn local_changed(local: &SaveSet, last: Option<&LastSynced>) -> bool {
    match last {
        Some(last) => !local.same_content(&last.save_set()),
        None => !local.is_empty(),
    }
}

/// The first entry name for this device at `now` or later that is not in `taken`: a copy made
/// in the same second as an existing entry moves one second on, so time order still holds.
fn fresh_entry(now: u64, device: &str, taken: &[String]) -> String {
    let mut at = now;
    loop {
        let name = entry_name(&stamp::entry_stamp(at), device);
        if !taken.contains(&name) {
            return name;
        }
        at += 1;
    }
}

/// Writes `state.json` for revision `revision`, which names `entry`, with `pre`. On a backend that
/// needs the revision claim (`Remote::needs_rev_marker`, #149) the write comes second: only the
/// write that creates `rev/<revision>` may write `state.json`. A refused claim or write is
/// `Error::Changed` (or Drive's confirmed missing-claim failure), and `entry` is removed: a
/// rejected conditional write cannot have published it. Other failures may be ambiguous, so
/// `entry` stays in history. A failed state write releases the claim only when this write created
/// it and it still names `entry`, on a best-effort basis; a claim another machine took is never
/// touched. A
/// crash, a dropped link or a failed cleanup can strand it: the same machine's next push releases
/// its own stranded claim (`claim_revision`, #242 S1), and `repair` releases the rest safely
/// (#159, ADR 0002). After a publish on WebDAV, an entry that `repair` set aside while this push
/// was paused is moved back into `history/`, so `state.json` never names a set-aside entry (S2).
fn write_state(
    s: &Session,
    store: Option<&LocalStore>,
    id: &str,
    revision: u64,
    entry: &str,
    next: &ServerState,
    pre: &Precondition,
) -> Result<()> {
    publish_state_bytes(
        s.remote,
        &s.layout,
        Some(&s.device),
        store,
        id,
        revision,
        entry,
        next.to_json().as_bytes(),
        pre,
        true,
    )
}

/// Guarded `state.json` publication shared by `write_state` and `mirror::reconcile` (#777):
/// claims `rev/<revision>` naming `entry` when `remote.needs_rev_marker()` is true, puts `bytes`
/// to `state.json` with `pre`, records `DriveClaimEvidence` on `Error::MissingDriveClaim`, removes
/// `history/<entry>` on a confirmed refusal only when `drop_entry_on_refusal` is true (a fresh
/// push/restore upload, never a copied or already-held mirror history entry), releases the
/// `rev/<revision>` claim when the state write fails and this call created it (never a claim a
/// reconcile found and went ahead under, #857), and moves back a set-aside entry on WebDAV.
/// A put that fails with anything but a refusal is checked by reading `state.json` again: when
/// it holds `bytes`, the write was made and the failure came after it, so this is a success and
/// the claim stays (#860).
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_state_bytes(
    remote: &dyn Remote,
    layout: &Layout,
    own_device: Option<&str>,
    store: Option<&LocalStore>,
    id: &str,
    revision: u64,
    entry: &str,
    bytes: &[u8],
    pre: &Precondition,
    drop_entry_on_refusal: bool,
) -> Result<()> {
    let name = revision.to_string();
    let claimed = match claim_revision(remote, layout, own_device, id, &name, entry) {
        Ok(claimed) => claimed,
        Err(error) => {
            if drop_entry_on_refusal
                && matches!(error, Error::Changed | Error::MissingDriveClaim { .. })
            {
                let _ = remote.delete(&layout.entry_dir(id, entry));
            }
            return Err(error);
        }
    };
    let put = remote.put(&layout.state_path(id), bytes, pre);
    // A put can store the bytes and still answer with an error: the work a backend does after
    // the write (reading the etag or the metadata back) failed, or the answer was lost. A
    // refusal cannot have stored them; for any other error `state.json` is read again, and
    // these exact bytes there mean the write was made (#860).
    let put = match put {
        Err(error)
            if !matches!(error, Error::Changed | Error::MissingDriveClaim { .. })
                && state_holds(remote, layout, id, bytes) =>
        {
            Ok(())
        }
        other => other.map(|_| ()),
    };
    if let Err(error) = put {
        if let Error::MissingDriveClaim {
            path,
            file_id,
            version,
            claim,
        } = &error
        {
            if let Some(store) = store {
                let _ = store.save_drive_claim_evidence(
                    id,
                    &crate::local::DriveClaimEvidence {
                        format: crate::local::FORMAT,
                        state_path: path.clone(),
                        file_id: file_id.clone(),
                        version: *version,
                        claim: claim.clone(),
                    },
                );
            }
        }
        if drop_entry_on_refusal
            && matches!(error, Error::Changed | Error::MissingDriveClaim { .. })
        {
            let _ = remote.delete(&layout.entry_dir(id, entry));
        }
        // Only a claim this call created is released. A reconcile that went ahead under a claim
        // it found leaves it: another reconcile may hold it, and its revision may be published.
        if claimed && claim_body(remote, layout, id, &name).as_deref() == Some(entry) {
            let _ = remote.delete(&layout.rev_path(id, &name));
        }
        return Err(error);
    }
    if remote.needs_rev_marker() {
        restore_set_aside_entry(remote, layout, id, revision, entry)?;
    }
    Ok(())
}

/// Whether `state.json` can be read and holds exactly `bytes`.
fn state_holds(remote: &dyn Remote, layout: &Layout, id: &str, bytes: &[u8]) -> bool {
    matches!(remote.get(&layout.state_path(id)), Ok((stored, _)) if stored == bytes)
}

/// The body of `rev/<name>` (the entry it names), when it can be read.
fn claim_body(remote: &dyn Remote, layout: &Layout, id: &str, name: &str) -> Option<String> {
    remote
        .get(&layout.rev_path(id, name))
        .ok()
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
}

/// Moves `entry` back from `set-aside/` into `history/` when `repair` moved it while this push
/// was paused (S2). `repair` checks `state.json` after its move and moves the entry back itself
/// when the state moved; this check covers the other order, a publish after that check. A move
/// that finds the entry already back is not an error. `state.json` is already published here, so
/// an error is returned only when `history/` was listed without the entry and the move failed:
/// a listing or move that fails with the entry's place unknown is not the push's failure (#860).
fn restore_set_aside_entry(
    remote: &dyn Remote,
    layout: &Layout,
    id: &str,
    revision: u64,
    entry: &str,
) -> Result<()> {
    // `None`: the listing failed, so the move is tried without knowing.
    let present = match remote.list(&layout.history_dir(id)) {
        Ok(children) => Some(children.iter().any(|child| child.name == entry)),
        Err(Error::NotFound(_)) => Some(false),
        Err(_) => None,
    };
    if present == Some(true) {
        return Ok(());
    }
    let from = layout.set_aside_path(id, revision, entry);
    match remote.move_to(&from, &layout.entry_dir(id, entry)) {
        Err(error) if present.is_some() && !matches!(error, Error::NotFound(_)) => Err(error),
        _ => Ok(()),
    }
}

/// Creates `rev/<name>` (its body: the entry it names) with `Precondition::Absent`, on a backend
/// that needs the claim (#149). Other backends: nothing. A refused create is `Error::Changed`,
/// unless the refusing claim names this machine's own device: a push that lost its link after
/// its claim left that claim behind, and no one else can release it, so this machine releases it
/// and claims again (#242 S1). Another machine's claim is never released here (`repair` does that).
/// A mirror reconcile (no `own_device`) goes ahead under a claim that already names `entry`.
///
/// `true` when this call created the claim. `false` when there is none to release: the backend
/// needs no claim, or the reconcile went ahead under a claim it found, which may be another
/// reconcile's and is not this call's to delete (#857).
fn claim_revision(
    remote: &dyn Remote,
    layout: &Layout,
    own_device: Option<&str>,
    id: &str,
    name: &str,
    entry: &str,
) -> Result<bool> {
    if !remote.needs_rev_marker() {
        return Ok(false);
    }
    ensure_dir(remote, &layout.rev_dir(id))?;
    let path = layout.rev_path(id, name);
    match remote.put(&path, entry.as_bytes(), &Precondition::Absent) {
        // A mirror merge or fast-forward (no device of its own) that lost its link left this
        // claim: the same revision naming the same entry is the same publication (#857).
        Err(Error::Changed)
            if own_device.is_none()
                && claim_body(remote, layout, id, name).as_deref() == Some(entry) =>
        {
            Ok(false)
        }
        Err(Error::Changed)
            if own_device
                .is_some_and(|device| own_stranded_claim(remote, layout, device, id, name)) =>
        {
            remote.delete(&path)?;
            remote
                .put(&path, entry.as_bytes(), &Precondition::Absent)
                .map(|_| true)
        }
        result => result.map(|_| true),
    }
}

/// True when `rev/<name>` names an entry of this machine's own device (#242 S1).
fn own_stranded_claim(
    remote: &dyn Remote,
    layout: &Layout,
    device: &str,
    id: &str,
    name: &str,
) -> bool {
    claim_body(remote, layout, id, name)
        .and_then(|body| parse_entry_name(&body))
        .is_some_and(|(_, owner)| owner == device)
}

/// Retention and marker pruning, run after `state.json` is published and `LastSynced` is saved
/// (S9). Best-effort: the push or restore has happened, so a failed DELETE leaves old entries or
/// claims for a later push to prune and does not fail the command.
fn prune_after_publish(s: &Session, id: &str, backup: Option<&str>, newest: &str, revision: u64) {
    let _ = retain_entries(s, id, backup, newest);
    let _ = prune_markers(s, id, revision);
}

/// Durable marker inside a history entry whose revision lost a conflict and must outlive normal
/// count-based retention.
const CONFLICT_LOSER: &str = ".save-relay-conflict-loser";

fn mark_conflict_loser(s: &Session, id: &str, entry: &str) -> Result<()> {
    s.remote.put(
        &format!("{}/{CONFLICT_LOSER}", s.layout.entry_dir(id, entry)),
        b"1",
        &Precondition::Any,
    )?;
    Ok(())
}

/// Drops the oldest history entries beyond `retention::KEEP`. The backup (the conflict's losing
/// side, or a restore's backup) takes a slot, even with an old clock.
fn retain_entries(s: &Session, id: &str, backup: Option<&str>, newest: &str) -> Result<()> {
    let entries = history_children(s, id)?
        .into_iter()
        .filter(|child| child.is_dir)
        .filter_map(|child| {
            let is_loser = match s.remote.get(&format!(
                "{}/{CONFLICT_LOSER}",
                s.layout.entry_dir(id, &child.name)
            )) {
                Ok(_) => true,
                Err(Error::NotFound(_)) => false,
                Err(_) => true,
            };
            if is_loser || backup == Some(child.name.as_str()) {
                None
            } else {
                Some(child.name)
            }
        })
        .collect::<Vec<_>>();
    let keep = retention::KEEP - usize::from(backup.is_some());
    for old in retention::to_drop(&entries, keep, newest) {
        s.remote.delete(&s.layout.entry_dir(id, &old))?;
    }
    Ok(())
}

/// Deletes the revision claims beyond the newest `retention::KEEP`, with the entries (#149). A
/// claim older than the current revision is never needed again: a push reads the current
/// revision and claims the next one. Other backends: nothing.
fn prune_markers(s: &Session, id: &str, revision: u64) -> Result<()> {
    if !s.remote.needs_rev_marker() {
        return Ok(());
    }
    let names: Vec<String> = match s.remote.list(&s.layout.rev_dir(id)) {
        Ok(children) => children
            .into_iter()
            .filter(|child| !child.is_dir)
            .map(|child| child.name)
            .collect(),
        Err(Error::NotFound(_)) => return Ok(()),
        Err(error) => return Err(error),
    };
    for old in retention::markers_to_drop(&names, retention::KEEP, revision) {
        s.remote.delete(&s.layout.rev_path(id, &old))?;
    }
    Ok(())
}

/// The entry names under `history/`; none yet is an empty list.
fn history_names(s: &Session, game: &str) -> Result<Vec<String>> {
    Ok(history_children(s, game)?
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

/// The folder names under `history/`. No folder yet (nothing pushed) is an empty list.
fn history_children(s: &Session, game: &str) -> Result<Vec<RemoteEntry>> {
    match s.remote.list(&s.layout.history_dir(game)) {
        Ok(children) => Ok(children),
        Err(Error::NotFound(_)) => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn status_message(would: Decision) -> String {
    match would {
        Decision::Noop => "In sync: nothing to do.".into(),
        Decision::Adopt => "Same files on both sides: a launch only records the revision.".into(),
        Decision::Pull => "The server has a newer revision: a launch would download it.".into(),
        Decision::Push => "Local saves changed: a push would upload them.".into(),
        Decision::Conflict => {
            "Local and server saves changed: a launch would ask which to keep.".into()
        }
        Decision::Offline => "The server is unreachable: play with the local saves.".into(),
        Decision::Held => "Another machine has the game open.".into(),
    }
}

fn record_sync(
    s: &Session,
    store: &LocalStore,
    game: &str,
    (revision, entry): (u64, &str),
    files: &SaveSet,
    saves_dir: &Path,
) -> Result<()> {
    store.save_last(&LastSynced {
        format: FORMAT,
        game: game.into(),
        revision,
        time: stamp::rfc3339(s.now),
        saves_folder: Some(canonical_saves_folder(saves_dir)),
        entry: Some(entry.into()),
        files: files.files.clone(),
    })
}

/// Stable folder identity for a last-sync record, including when the folder is not mounted yet.
fn canonical_saves_folder(folder: &Path) -> String {
    if let Ok(path) = fs::canonicalize(folder) {
        return path.to_string_lossy().into_owned();
    }
    let absolute = if folder.is_absolute() {
        folder.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(folder)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut ancestor = normalized.as_path();
    let mut missing = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let mut canonical = fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
    for component in missing.into_iter().rev() {
        canonical.push(component);
    }
    canonical.to_string_lossy().into_owned()
}

/// What `pull` would do, changing nothing. Unreachable is `reachable: false`, not an error.
/// `held` is another machine's mark; `pending` is this machine's pending choice, if any.
pub fn status(s: &Session, game: &Game, store: &LocalStore) -> Result<StatusData> {
    let id = &game.manifest.id;
    let (state, _, reachable) = read_server(s, id)?;
    if let Some(state) = &state {
        check_strict_scope(game, &state.save_set())?;
    }
    let hold = if reachable {
        launch_hold(s, id)?
    } else {
        Hold::Free
    };
    let (local, skipped_links) = crate::scan::scan_with_skipped_links(
        &game.saves_dir,
        &game.manifest.include,
        &game.manifest.exclude,
    )?;
    check_threeds_set(game, &local, "local")?;
    let last = store.load_last(id)?;
    let folder = canonical_saves_folder(&game.saves_dir);
    let server_files = state
        .as_ref()
        .map(|state| transfer::without_reserved(&state.save_set()))
        .unwrap_or_default();
    let synced_files = synced_files(last.as_ref(), &folder);
    let local = carry_left_out(local, &[&synced_files, &server_files], game)?;
    let view = server_view(state.as_ref(), reachable);
    let would = plan::decide_with_mark_for_folder(
        Intent::Launch,
        &hold,
        false,
        &local,
        last.as_ref(),
        &folder,
        &view,
    );
    let held = match hold {
        Hold::Elsewhere { device, since } if would == Decision::Held => {
            Some(Held { device, since })
        }
        _ => None,
    };
    let mut message = match &held {
        Some(by) => held_message(by),
        None => status_message(would),
    };
    if !skipped_links.is_empty() {
        message = format!(
            "{} Symbolic links skipped: {}.",
            message,
            skipped_links.join(", ")
        );
    }
    Ok(StatusData {
        game: id.clone(),
        // The service is the CLI's to name (it holds the config); `sync` does not know it.
        service: String::new(),
        reachable,
        would,
        server: state.as_ref().map(server_side),
        local: local_side(s, &local, last.as_ref()),
        last_synced_revision: last.as_ref().map(|last| last.revision),
        local_changed: local_changed(&local, last.as_ref()),
        message,
        // Another machine's mark (M11) and this machine's pending choice (M12).
        held,
        pending: store.load_pending(id)?,
        push_waiting: store.push_waiting(id),
        mark_waiting: store.mark_waiting(id),
    })
}

/// The game's history entries, newest first (M4), each with its card (`transfer::read_card`,
/// `null` for old entries). Unreachable is an error here.
pub fn history(s: &Session, game: &str) -> Result<HistoryData> {
    let (state, _, reachable) = read_server(s, game)?;
    if !reachable {
        return Err(Error::Unreachable(format!(
            "cannot list the history of {game}"
        )));
    }
    let current = state.as_ref().map(|state| state.entry.clone());
    let mut entries: Vec<HistoryEntry> = Vec::new();
    for child in history_children(s, game)?
        .into_iter()
        .filter(|child| child.is_dir)
    {
        let Some((stamp_text, device)) = parse_entry_name(&child.name) else {
            continue;
        };
        let Some(unix) = stamp::parse_entry_stamp(&stamp_text) else {
            continue;
        };
        let card = transfer::read_card(s.remote, &s.layout, game, &child.name)?;
        entries.push(HistoryEntry {
            current: current.as_deref() == Some(child.name.as_str()),
            device,
            time: stamp::rfc3339(unix),
            card,
            entry: child.name,
        });
    }
    entries.sort_by(|left, right| right.entry.cmp(&left.entry));
    Ok(HistoryData {
        game: game.to_string(),
        current,
        entries,
    })
}

/// Inspect and, when `release` is set, repair Nextcloud revision claims (#159) and, with this
/// machine's verified evidence, a missing Google Drive state claim. A Nextcloud claim is
/// eligible only when it is exactly the next revision, `n+1`, where `n` is the revision in
/// `state.json`. Its named history entry is either incomplete or missing, and then the claim is
/// released; or it is complete, and then the entry is moved to `set-aside/rev<n+1>-<entry>` (kept
/// for recovery by hand, never deleted) before the claim is released. Claims above `n+1` and
/// claims whose body is not an entry name are kept. A claim naming the entry `state.json` names
/// (a two-cloud merge left it) is released whatever its number, and that entry is never moved.
/// `state.json` is checked before each change
/// and again after a move, so a publication that races with repair is never overwritten.
pub fn repair(s: &Session, game: &str, release: bool) -> Result<RepairData> {
    repair_inner(s, game, release, None)
}

/// Repair with this machine's local Drive claim evidence available.
pub fn repair_with_store(
    s: &Session,
    game: &str,
    release: bool,
    store: &LocalStore,
) -> Result<RepairData> {
    repair_inner(s, game, release, Some(store))
}

fn repair_inner(
    s: &Session,
    game: &str,
    release: bool,
    store: Option<&LocalStore>,
) -> Result<RepairData> {
    let evidence = store
        .map(|store| store.load_drive_claim_evidence(game))
        .transpose()?
        .flatten();
    let claim_recovery = s.remote.repair_missing_state_claim(
        &s.layout.state_path(game),
        evidence.as_ref(),
        release,
    )?;
    if release
        && claim_recovery
            .as_deref()
            .is_some_and(|message| message.starts_with("rotated missing Drive claim "))
    {
        if let Some(store) = store {
            store.clear_drive_claim_evidence(game)?;
        }
    }
    if !s.remote.needs_rev_marker() {
        return Ok(RepairData {
            game: game.into(),
            revision: 0,
            markers: vec![],
            message: claim_recovery
                .clone()
                .unwrap_or_else(|| "nothing to repair".into()),
            claim_recovery,
        });
    }
    let (state, original_pre, reachable) = read_server(s, game)?;
    if !reachable {
        return Err(Error::Unreachable(format!(
            "cannot inspect claims for {game}"
        )));
    }
    let revision = state.as_ref().map_or(0, |state| state.revision);
    let children = match s.remote.list(&s.layout.rev_dir(game)) {
        Ok(children) => children,
        Err(Error::NotFound(_)) => vec![],
        Err(error) => return Err(error),
    };
    let mut markers = Vec::new();
    for child in children.into_iter().filter(|child| !child.is_dir) {
        let Some(number) = child
            .name
            .parse::<u64>()
            .ok()
            .filter(|n| *n > revision && n.to_string() == child.name)
        else {
            continue;
        };
        let entry = s
            .remote
            .get(&s.layout.rev_path(game, &child.name))
            .ok()
            .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
            .filter(|name| parse_entry_name(name).is_some());
        // A two-cloud merge claims a new revision for an entry that already exists, so a claim
        // can name the current one (#856): only the claim goes, at whatever number.
        let current = state
            .as_ref()
            .is_some_and(|state| entry.as_deref() == Some(state.entry.as_str()));
        let complete = !current
            && entry
                .as_deref()
                .is_some_and(|name| complete_entry(s, game, name));
        let mut status = if current {
            "releasable"
        } else if number != revision.saturating_add(1) {
            "kept_later"
        } else if entry.is_none() {
            "unreadable"
        } else if complete {
            "releasable_set_aside"
        } else {
            "releasable"
        };
        let mut set_aside = None;
        if let (true, Some(name)) = (
            release && (status == "releasable" || status == "releasable_set_aside"),
            entry.as_deref(),
        ) {
            (status, set_aside) =
                release_claim(s, game, number, name, complete, &state, &original_pre)?;
        }
        markers.push(RepairMarker {
            revision: number,
            entry,
            status: status.into(),
            set_aside,
        });
    }
    let message = if markers.is_empty() {
        "nothing to repair".into()
    } else {
        format!(
            "Found {} revision marker(s): {}.",
            markers.len(),
            markers
                .iter()
                .map(|m| format!(
                    "revision {}: {}{}{}",
                    m.revision,
                    m.status,
                    m.entry
                        .as_ref()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default(),
                    m.set_aside
                        .as_ref()
                        .map(|p| format!(", moved to {p}"))
                        .unwrap_or_default()
                ))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    Ok(RepairData {
        game: game.into(),
        revision,
        markers,
        claim_recovery,
        message,
    })
}

/// Releases the claim `rev/<number>` that names `entry`, once `state.json` is confirmed to be as
/// it was read. A complete entry is first moved to `set-aside/`; if `state.json` moved during
/// that move, the entry goes back to `history/` and nothing is released. Returns the status and
/// the set-aside path.
fn release_claim(
    s: &Session,
    game: &str,
    number: u64,
    entry: &str,
    complete: bool,
    state: &Option<ServerState>,
    pre: &Precondition,
) -> Result<(&'static str, Option<String>)> {
    if !state_unchanged(s, game, state, pre)? {
        return Ok(("skipped_state_moved", None));
    }
    let mut set_aside = None;
    if complete {
        let from = s.layout.entry_dir(game, entry);
        let to = s.layout.set_aside_path(game, number, entry);
        ensure_dir(s.remote, &s.layout.set_aside_dir(game))?;
        s.remote.move_to(&from, &to)?;
        if !state_unchanged(s, game, state, pre)? {
            // A paused push may have moved the entry back already (#242 S2): not an error.
            match s.remote.move_to(&to, &from) {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(error) => return Err(error),
            }
            return Ok(("skipped_state_moved", None));
        }
        set_aside = Some(to);
    }
    match s
        .remote
        .delete(&s.layout.rev_path(game, &number.to_string()))
    {
        Ok(()) | Err(Error::NotFound(_)) => {
            Ok((if complete { "set_aside" } else { "released" }, set_aside))
        }
        Err(error) => Err(error),
    }
}

/// True when `state.json` still reads as `state` with precondition `pre`.
fn state_unchanged(
    s: &Session,
    game: &str,
    state: &Option<ServerState>,
    pre: &Precondition,
) -> Result<bool> {
    let (latest, latest_pre, _) = read_server(s, game)?;
    Ok(latest == *state && latest_pre == *pre)
}

/// After a refused push, true when a claim names a revision that `state.json` did not reach, so
/// `repair` may be able to clear it. The state must not have moved since the push read it.
fn claim_looks_stranded(
    s: &Session,
    game: &str,
    number: u64,
    original_pre: &Precondition,
    original_state: Option<&ServerState>,
) -> bool {
    if !s.remote.needs_rev_marker() {
        return false;
    }
    let Ok((latest, latest_pre, _)) = read_server(s, game) else {
        return false;
    };
    if latest_pre != *original_pre || latest.as_ref() != original_state {
        return false;
    }
    s.remote
        .get(&s.layout.rev_path(game, &number.to_string()))
        .is_ok()
}

/// An entry is complete only when its file list parses and every listed file is present with
/// the recorded hash. A card is optional and does not determine publication.
fn complete_entry(s: &Session, game: &str, entry: &str) -> bool {
    let dir = s.layout.entry_dir(game, entry);
    let (record, _) = match s.remote.get(&format!("{dir}/{}", transfer::RECORD)) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let set: SaveSet = match serde_json::from_slice(&record) {
        Ok(set) => set,
        Err(_) => return false,
    };
    // Each file is hashed as a stream, bounded by its recorded size (K5).
    set.files.iter().all(|file| {
        transfer::remote_hash_matches(s.remote, &format!("{dir}/{}", file.path), file)
            .unwrap_or(false)
    })
}

/// Bring back history entry `entry` (M4): keep unsynced local changes as a backup entry first,
/// copy `entry` server-side to a new entry, write it as a new revision, download it, record it.
///
/// Order: the entry is checked against the listing (`Error::NoSuchEntry`, nothing written); its
/// file list is read; the backup (if the local files changed since the last sync) is uploaded;
/// the folder is copied; `state.json` moves to the copy with `Precondition::Match` (a `Changed`
/// removes the copy again, as `push` does); the files are downloaded; `LastSynced` is saved; then
/// retention and marker pruning run, best-effort, with the backup taking a slot as in `push`.
pub fn restore(s: &Session, game: &Game, store: &LocalStore, entry: &str) -> Result<RestoreData> {
    let id = &game.manifest.id;
    let _lock = crate::lock::acquire(&store.dirs().data, id)?;
    restore_unlocked(s, game, store, entry)
}

/// Run `restore` while the caller holds the game's lock across a larger mirrored operation (#776).
pub(crate) fn restore_unlocked(
    s: &Session,
    game: &Game,
    store: &LocalStore,
    entry: &str,
) -> Result<RestoreData> {
    let id = &game.manifest.id;
    let (state, pre, reachable) = read_server(s, id)?;
    if !reachable {
        return Err(Error::Unreachable(format!(
            "cannot restore {entry} of {id}"
        )));
    }
    if let Some(state) = &state {
        check_strict_scope(game, &state.save_set())?;
    }
    let listed: Vec<String> = history_children(s, id)?
        .into_iter()
        .filter(|child| child.is_dir)
        .map(|child| child.name)
        .collect();
    if !listed.iter().any(|name| name == entry) {
        return Err(Error::NoSuchEntry(entry.to_string()));
    }
    let record = transfer::read_record(s.remote, &s.layout, id, entry)?;
    check_strict_scope(game, &record)?;
    let wanted = transfer::without_reserved(&record);
    let local = scan(
        &game.saves_dir,
        &game.manifest.include,
        &game.manifest.exclude,
    )?;
    // Before the backup upload: a local 3DS set outside the contract is never uploaded.
    check_threeds_set(game, &local, "local")?;
    let last = store.load_last(id)?;
    // S12: the files the manifest leaves out that the restore would replace or remove.
    let folder = canonical_saves_folder(&game.saves_dir);
    let synced_files = synced_files(last.as_ref(), &folder);
    let local = carry_left_out(local, &[&synced_files, &wanted], game)?;
    // The entry's paths and file hashes are checked (the files downloaded into part files)
    // before the backup is uploaded or anything is published: a bad entry changes nothing.
    // Dropping `staged` on an error removes the part files.
    let staged = transfer::stage_entry(
        s.remote,
        &s.layout,
        id,
        entry,
        &wanted,
        &game.saves_dir,
        &local,
    )?;
    // K6: the safety copy and the game-write check run before the server is touched, so a
    // restore that would be refused leaves the server's state and history unchanged.
    let safety_root = store.safety_root(id);
    let guarded = transfer::preflight(
        &staged,
        transfer::Safety {
            root: &safety_root,
            now: s.now,
        },
    )?;
    let mut taken = listed;
    let mut counts = transfer::Counts::default();
    // Notes from the backup's card (sidecar, picture, a failed card write); never an error.
    let mut notes = Vec::new();
    let backup = if local_changed(&local, last.as_ref()) {
        let name = fresh_entry(s.now, &s.device, &taken);
        counts = transfer::upload_entry(s.remote, &s.layout, id, &name, &game.saves_dir, &local)?;
        // The backup carries this machine's card, as `pull`'s keep-server backup does; no playtime.
        let mut found = found_in(&game.saves_dir);
        let card = card_of(s, &found, None);
        write_card(s, id, &name, &card, &mut found);
        notes = found.notes;
        taken.push(name.clone());
        Some(name)
    } else {
        None
    };
    let new_entry = fresh_entry(s.now, &s.device, &taken);
    s.remote.copy(
        &s.layout.entry_dir(id, entry),
        &s.layout.entry_dir(id, &new_entry),
    )?;
    let revision = state
        .as_ref()
        .map_or(0, |state| state.revision)
        .checked_add(1)
        .ok_or_else(|| Error::StateInvalid("revision overflow".into()))?;
    let next = ServerState {
        format: FORMAT,
        game: id.clone(),
        revision,
        device: s.device.clone(),
        time: stamp::rfc3339(s.now),
        entry: new_entry.clone(),
        files: wanted.files.clone(),
    };
    write_state(s, Some(store), id, revision, &new_entry, &next, &pre)?;
    let (downloaded, copy, leftovers) = transfer::commit_staged_prepared(staged, guarded)?;
    if copy.is_some() {
        store.prune_safety(id, SAFETY_KEEP);
    }
    counts.downloaded = downloaded.downloaded;
    counts.deleted = downloaded.deleted;
    notes.extend(leftovers);
    let at = (revision, new_entry.as_str());
    record_sync(s, store, id, at, &wanted, &game.saves_dir)?;
    prune_after_publish(s, id, backup.as_deref(), &new_entry, revision);
    let mut message = format!("Restored {entry} as revision {revision}.");
    for note in &notes {
        message = format!("{message} {}.", one_line(note));
    }
    Ok(RestoreData {
        game: id.clone(),
        entry: entry.to_string(),
        revision,
        message,
        new_entry,
        backup,
        counts,
        safety_copy: copy.map(|dir| dir.display().to_string()),
    })
}

/// `save-relay where` (M11): for each game in `games` (`LocalStore::list_games`), its mark and
/// the server's current side. A missing or broken mark is no mark. Unreachable is an error.
pub fn where_open(s: &Session, games: &[String]) -> Result<WhereData> {
    let mut rows = Vec::with_capacity(games.len());
    for game in games {
        let held = fetch_mark(s, game)?.map(|mark| Held {
            device: mark.device,
            since: mark.since,
        });
        let (state, _, reachable) = read_server(s, game)?;
        if !reachable {
            return Err(Error::Unreachable(format!(
                "cannot read where {game} is open"
            )));
        }
        rows.push(WhereGame {
            game: game.clone(),
            held,
            server: state.as_ref().map(server_side),
            safety_copies: Vec::new(),
        });
    }
    Ok(WhereData { games: rows })
}

/// This game's mark: no file, or one that is not a valid `Mark`, is `None`.
/// Failed reads remain errors for every caller, including `where` and reachable launches.
fn fetch_mark(s: &Session, game: &str) -> Result<Option<Mark>> {
    match s.remote.get(&s.layout.playing_path(game)) {
        Ok((bytes, _)) => Ok(std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| Mark::from_json(text).ok())),
        Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// `save-relay picture <game> <entry> --out <file>` (M14): copy the entry's card picture to
/// `out` (through a part file). No card, or a card with no picture, is `Error::NotFound`.
pub fn picture(s: &Session, game: &str, entry: &str, out: &Path) -> Result<PictureData> {
    let missing = || Error::NotFound(format!("a picture for {game} {entry}"));
    // A name that is not an entry name has no card either.
    if parse_entry_name(entry).is_none() {
        return Err(missing());
    }
    let card = transfer::read_card(s.remote, &s.layout, game, entry)?.ok_or_else(missing)?;
    let (bytes, _mime) = transfer::get_picture(s.remote, &s.layout, game, entry, &card)?;
    write_through_part(out, &bytes)?;
    Ok(PictureData {
        path: out.display().to_string(),
        bytes: bytes.len() as u64,
    })
}

/// Write `bytes` to `out` through a part file beside it, renamed into place once complete.
fn write_through_part(out: &Path, bytes: &[u8]) -> Result<()> {
    let mut part_name = out.as_os_str().to_os_string();
    part_name.push(transfer::PART);
    let part = PathBuf::from(part_name);
    let written = fs::File::create(&part).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    let result = written
        .map_err(|error| Error::Io(format!("{}: {error}", part.display())))
        .and_then(|()| {
            transfer::rename_retrying(&part, out)
                .map_err(|error| Error::Io(format!("{}: {error}", out.display())))
        });
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod repair_tests {
    use super::*;
    use crate::remote::{MemoryRemote, RemoteEntry};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The entry the seeded claim `rev/2` names.
    const TAKEN: &str = "20261101T195100Z-device";
    /// The entry a racing writer publishes as revision 2.
    const LATER: &str = "20261102T195100Z-other";

    /// A WebDAV-like remote with the revision claim. When `publish_at` is `Some(k)`, the k-th read
    /// of `state.json` first publishes `LATER` as revision 2, as a racing writer would.
    struct MarkedRemote {
        inner: MemoryRemote,
        state_reads: AtomicUsize,
        publish_at: Option<usize>,
        /// Listing `history/` fails, as a dropped link would.
        history_list_fails: bool,
        /// Every move fails.
        moves_fail: bool,
        /// A put of `state.json` stores the bytes and then answers with an error, as a backend
        /// whose read-back after the write fails.
        state_put_lands_then_fails: bool,
        /// A put of `state.json` fails with nothing stored.
        state_put_fails: bool,
    }

    impl MarkedRemote {
        fn new() -> Self {
            Self {
                inner: MemoryRemote::new(),
                state_reads: AtomicUsize::new(0),
                publish_at: None,
                history_list_fails: false,
                moves_fail: false,
                state_put_lands_then_fails: false,
                state_put_fails: false,
            }
        }

        /// Revision 1 is published; `rev/2` names `TAKEN`; `TAKEN` is complete when `complete`.
        fn seed(&self, complete: bool) {
            for dir in ["root", "root/game", "root/game/history", "root/game/rev"] {
                self.inner.mkcol(dir).unwrap();
            }
            let state = ServerState {
                format: FORMAT,
                game: "game".into(),
                revision: 1,
                device: "device".into(),
                time: "2026-10-31T19:51:00Z".into(),
                entry: "20261031T195100Z-device".into(),
                files: vec![],
            };
            self.inner
                .put(
                    "root/game/state.json",
                    state.to_json().as_bytes(),
                    &Precondition::Absent,
                )
                .unwrap();
            self.inner
                .put("root/game/rev/2", TAKEN.as_bytes(), &Precondition::Absent)
                .unwrap();
            if complete {
                self.add_entry(TAKEN);
            }
        }

        /// Adds a complete history entry: a record with no files.
        fn add_entry(&self, entry: &str) {
            self.inner
                .mkcol(&format!("root/game/history/{entry}"))
                .unwrap();
            self.inner
                .put(
                    &format!("root/game/history/{entry}/{}", transfer::RECORD),
                    b"{\"files\":[]}",
                    &Precondition::Any,
                )
                .unwrap();
        }

        fn publish_later(&self) -> Result<()> {
            self.add_entry(LATER);
            let next = ServerState {
                format: FORMAT,
                game: "game".into(),
                revision: 2,
                device: "device".into(),
                time: "2026-11-02T19:51:00Z".into(),
                entry: LATER.into(),
                files: vec![],
            };
            self.inner.put(
                "root/game/state.json",
                next.to_json().as_bytes(),
                &Precondition::Any,
            )?;
            Ok(())
        }
    }

    impl Remote for MarkedRemote {
        fn list(&self, p: &str) -> Result<Vec<RemoteEntry>> {
            if self.history_list_fails && p == "root/game/history" {
                return Err(Error::Unreachable("cut".into()));
            }
            self.inner.list(p)
        }
        fn get(&self, p: &str) -> Result<(Vec<u8>, String)> {
            if p == "root/game/state.json" {
                let read = self.state_reads.fetch_add(1, Ordering::SeqCst) + 1;
                if self.publish_at == Some(read) {
                    self.publish_later()?;
                }
            }
            self.inner.get(p)
        }
        fn put(&self, p: &str, b: &[u8], c: &Precondition) -> Result<String> {
            if p == "root/game/state.json" {
                if self.state_put_fails {
                    return Err(Error::Unreachable("cut".into()));
                }
                if self.state_put_lands_then_fails {
                    self.inner.put(p, b, c)?;
                    return Err(Error::Unreachable("cut".into()));
                }
            }
            self.inner.put(p, b, c)
        }
        fn mkcol(&self, p: &str) -> Result<()> {
            self.inner.mkcol(p)
        }
        fn copy(&self, a: &str, b: &str) -> Result<()> {
            self.inner.copy(a, b)
        }
        fn move_to(&self, a: &str, b: &str) -> Result<()> {
            if self.moves_fail {
                return Err(Error::Unreachable("cut".into()));
            }
            self.inner.move_to(a, b)
        }
        fn delete(&self, p: &str) -> Result<()> {
            self.inner.delete(p)
        }
        fn needs_rev_marker(&self) -> bool {
            true
        }
    }

    fn session(remote: &dyn Remote) -> Session<'_> {
        Session {
            remote,
            layout: Layout::new("root").unwrap(),
            device: "repair-test".into(),
            now: 1_800_000_000,
        }
    }

    fn set_aside_path() -> String {
        format!("root/game/set-aside/rev2-{TAKEN}")
    }

    #[test]
    fn incomplete_entry_claim_is_released_and_the_next_write_can_claim() {
        let remote = MarkedRemote::new();
        remote.seed(false);
        let report = repair(&session(&remote), "game", true).unwrap();
        assert_eq!(report.markers[0].status, "released");
        assert_eq!(report.markers[0].set_aside, None);
        assert!(remote.inner.get("root/game/rev/2").is_err());
        let next = ServerState {
            format: FORMAT,
            game: "game".into(),
            revision: 2,
            device: "device".into(),
            time: "2026-11-02T19:51:00Z".into(),
            entry: "20261102T195100Z-device".into(),
            files: vec![],
        };
        let (_, pre, _) = read_server(&session(&remote), "game").unwrap();
        assert!(write_state(&session(&remote), None, "game", 2, &next.entry, &next, &pre).is_ok());
    }

    #[test]
    fn complete_entry_is_previewed_then_set_aside_and_its_claim_released() {
        let remote = MarkedRemote::new();
        remote.seed(true);
        let preview = repair(&session(&remote), "game", false).unwrap();
        assert_eq!(preview.markers[0].status, "releasable_set_aside");
        assert!(remote.inner.get("root/game/rev/2").is_ok());
        assert!(remote
            .inner
            .list(&format!("root/game/history/{TAKEN}"))
            .is_ok());

        let report = repair(&session(&remote), "game", true).unwrap();
        let marker = &report.markers[0];
        assert_eq!(marker.status, "set_aside");
        assert_eq!(marker.set_aside.as_deref(), Some(set_aside_path().as_str()));
        assert!(remote.inner.get("root/game/rev/2").is_err());
        assert!(remote
            .inner
            .list(&format!("root/game/history/{TAKEN}"))
            .is_err());
        assert_eq!(
            remote
                .inner
                .get(&format!("{}/{}", set_aside_path(), transfer::RECORD))
                .unwrap()
                .0,
            b"{\"files\":[]}"
        );
    }

    #[test]
    fn marker_above_next_revision_is_kept() {
        let remote = MarkedRemote::new();
        remote.seed(true);
        remote
            .inner
            .put("root/game/rev/3", b"incomplete", &Precondition::Absent)
            .unwrap();
        let report = repair(&session(&remote), "game", true).unwrap();
        let marker = report.markers.iter().find(|m| m.revision == 3).unwrap();
        assert_eq!(marker.status, "kept_later");
        assert!(remote.inner.get("root/game/rev/3").is_ok());
    }

    #[test]
    fn publish_between_read_and_release_skips_it_and_keeps_the_entry() {
        let mut remote = MarkedRemote::new();
        remote.seed(false);
        remote.publish_at = Some(2);
        let report = repair(&session(&remote), "game", true).unwrap();
        assert_eq!(report.markers[0].status, "skipped_state_moved");
        assert!(remote.inner.get("root/game/rev/2").is_ok());
        assert!(remote
            .inner
            .get(&format!("root/game/history/{LATER}/{}", transfer::RECORD))
            .is_ok());
    }

    #[test]
    fn publish_after_the_move_puts_the_entry_back_and_keeps_the_claim() {
        let mut remote = MarkedRemote::new();
        remote.seed(true);
        remote.publish_at = Some(3);
        let report = repair(&session(&remote), "game", true).unwrap();
        let marker = &report.markers[0];
        assert_eq!(marker.status, "skipped_state_moved");
        assert_eq!(marker.set_aside, None);
        assert!(remote
            .inner
            .get(&format!("root/game/history/{TAKEN}/{}", transfer::RECORD))
            .is_ok());
        assert!(remote.inner.get(&set_aside_path()).is_err());
        assert!(remote.inner.get("root/game/rev/2").is_ok());
    }

    /// Publishes revision 2 naming `TAKEN`, as a push whose entry is (or was) in `history/`.
    fn publish_taken(remote: &MarkedRemote) -> Result<()> {
        let next = ServerState {
            format: FORMAT,
            game: "game".into(),
            revision: 2,
            device: "device".into(),
            time: "2026-11-02T19:51:00Z".into(),
            entry: TAKEN.into(),
            files: vec![],
        };
        let (_, pre, _) = read_server(&session(remote), "game").unwrap();
        remote.inner.delete("root/game/rev/2").unwrap();
        write_state(&session(remote), None, "game", 2, TAKEN, &next, &pre)
    }

    /// #860: the check for a set-aside entry runs after `state.json` is published, so a
    /// failure to list `history/` there is not the push's failure.
    #[test]
    fn a_listing_failure_after_publish_does_not_fail_the_write() {
        let mut remote = MarkedRemote::new();
        remote.seed(true);
        remote.history_list_fails = true;
        assert_eq!(publish_taken(&remote), Ok(()));
    }

    #[test]
    fn a_set_aside_entry_is_moved_back_even_when_history_cannot_be_listed() {
        let mut remote = MarkedRemote::new();
        remote.seed(true);
        remote.inner.mkcol("root/game/set-aside").unwrap();
        remote
            .inner
            .move_to(&format!("root/game/history/{TAKEN}"), &set_aside_path())
            .unwrap();
        remote.history_list_fails = true;
        assert_eq!(publish_taken(&remote), Ok(()));
        assert!(remote
            .inner
            .get(&format!("root/game/history/{TAKEN}/{}", transfer::RECORD))
            .is_ok());
    }

    #[test]
    fn an_entry_known_to_be_missing_that_cannot_be_moved_back_fails_the_write() {
        let mut remote = MarkedRemote::new();
        remote.seed(false);
        remote.moves_fail = true;
        assert!(matches!(publish_taken(&remote), Err(Error::Unreachable(_))));
    }

    /// #860: a put of `state.json` that stored the bytes and then failed is a published write.
    /// The claim stays, as after any publish.
    #[test]
    fn a_state_put_that_landed_and_then_failed_is_a_published_write() {
        let mut remote = MarkedRemote::new();
        remote.seed(true);
        remote.state_put_lands_then_fails = true;
        assert_eq!(publish_taken(&remote), Ok(()));
        let (bytes, _) = remote.inner.get("root/game/state.json").unwrap();
        assert_eq!(
            ServerState::from_json(std::str::from_utf8(&bytes).unwrap())
                .unwrap()
                .revision,
            2
        );
        assert_eq!(
            remote.inner.get("root/game/rev/2").unwrap().0,
            TAKEN.as_bytes()
        );
    }

    /// The other side: a put that failed with nothing stored is still a failure, the claim is
    /// released and the entry stays (the failure may be ambiguous).
    #[test]
    fn a_state_put_that_failed_with_nothing_stored_still_fails() {
        let mut remote = MarkedRemote::new();
        remote.seed(true);
        remote.state_put_fails = true;
        assert!(matches!(publish_taken(&remote), Err(Error::Unreachable(_))));
        let (bytes, _) = remote.inner.get("root/game/state.json").unwrap();
        assert_eq!(
            ServerState::from_json(std::str::from_utf8(&bytes).unwrap())
                .unwrap()
                .revision,
            1
        );
        assert!(remote.inner.get("root/game/rev/2").is_err());
        assert!(remote
            .inner
            .get(&format!("root/game/history/{TAKEN}/{}", transfer::RECORD))
            .is_ok());
    }

    /// A WebDAV server that keeps files in memory, sends no `ETag` on the PUT of `state.json`
    /// and cuts every PROPFIND.
    struct NoEtagServer {
        files: std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
        log: std::sync::Mutex<Vec<String>>,
    }

    impl crate::http::Transport for NoEtagServer {
        fn send(&self, request: &crate::http::Request) -> Result<crate::http::Response> {
            use crate::http::Response;
            let path = request
                .url
                .strip_prefix("https://cloud.test/dav/")
                .unwrap()
                .to_string();
            self.log
                .lock()
                .unwrap()
                .push(format!("{} {path}", request.method));
            let mut files = self.files.lock().unwrap();
            Ok(match request.method.as_str() {
                "PROPFIND" => return Err(Error::Unreachable("cut".into())),
                // Every folder is already there.
                "MKCOL" => Response::new(405, ""),
                "GET" => match files.get(&path) {
                    Some(body) => Response::new(200, body.clone()).header("ETag", "\"e\""),
                    None => Response::new(404, ""),
                },
                "PUT" => {
                    files.insert(path.clone(), request.body.clone());
                    let response = Response::new(201, "");
                    if path.ends_with("state.json") {
                        response
                    } else {
                        response.header("ETag", "\"e\"")
                    }
                }
                "DELETE" => match files.remove(&path) {
                    Some(_) => Response::new(204, ""),
                    None => Response::new(404, ""),
                },
                _ => Response::new(404, ""),
            })
        }
    }

    /// #860 on WebDAV itself: the server stores `state.json` but sends no `ETag`, and the
    /// PROPFIND that would read the etag back fails. The write is published, so the push
    /// succeeds and its claim stays.
    #[test]
    fn webdav_put_without_etag_and_a_failed_propfind_is_a_published_write() {
        let server = std::sync::Arc::new(NoEtagServer {
            files: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            log: std::sync::Mutex::new(Vec::new()),
        });
        server
            .files
            .lock()
            .unwrap()
            .insert("root/game/state.json".into(), b"old".to_vec());
        let dav = crate::webdav::WebDav::new(
            "https://cloud.test/dav/",
            "user",
            crate::creds::Secret::new("password"),
            server.clone(),
        );
        let layout = Layout::new("root").unwrap();
        let result = publish_state_bytes(
            &dav,
            &layout,
            Some("device"),
            None,
            "game",
            2,
            TAKEN,
            b"new state",
            &Precondition::Match("\"e\"".into()),
            true,
        );
        let log = server.log.lock().unwrap().join(", ");
        assert_eq!(result, Ok(()), "requests: {log}");
        let files = server.files.lock().unwrap();
        assert_eq!(files["root/game/state.json"], b"new state");
        assert_eq!(
            files["root/game/rev/2"],
            TAKEN.as_bytes(),
            "requests: {log}"
        );
    }

    #[test]
    fn memory_remote_reports_nothing_to_repair() {
        let remote = MemoryRemote::new();
        let result = repair(&session(&remote), "game", true).unwrap();
        assert_eq!(result.message, "nothing to repair");
        assert!(result.markers.is_empty());
    }
}
