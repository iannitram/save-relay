//! Running the engine with the mirror around it (X7, ADR 0012, #776): a push or restore goes to
//! both clouds and a pull comes from whichever is reachable, with a reconcile (X6) around it, the
//! open-elsewhere mark kept on both clouds, and a record of games whose second cloud is behind so
//! the next run catches them up. The engine (`sync`) is unchanged.

use crate::api::{Action, RestoreData, SyncReport};
use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::local::LocalStore;
use crate::mirror::copy::copy_entry;
use crate::mirror::reconcile::{reconcile_game_with_store, MirrorReport};
use crate::mirror::Which;
use crate::presence::{self, Hold, Mark};
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::sync::{self, Ending, Game, RemarkOutcome, Resolve, Session};
use std::path::Path;

/// The two clouds a mirrored command works on.
pub struct Pair<'a> {
    pub primary: &'a dyn Remote,
    pub secondary: &'a dyn Remote,
}

/// Everything one mirrored command needs besides the clouds.
pub struct Ctx<'a> {
    pub layout: &'a Layout,
    pub device: &'a str,
    pub now: u64,
    pub game: &'a Game,
    pub store: &'a LocalStore,
    pub scratch: &'a Path,
}

/// What a mirrored sync command did: the engine's report, which cloud served it, the reconcile
/// when one ran, and the clouds still behind (empty when none).
pub struct Mirrored {
    pub report: SyncReport,
    pub served_by: Which,
    pub mirror: Option<MirrorReport>,
    pub pending: Vec<Which>,
}

/// What a mirrored `restore` did (#776).
pub struct MirroredRestore {
    pub report: RestoreData,
    pub served_by: Which,
    pub mirror: Option<MirrorReport>,
    pub pending: Vec<Which>,
}

/// True when the second cloud cannot be opened or used because its stored credential is missing,
/// unreadable, or rejected (#776). Normal sync and read commands degrade gracefully to the
/// primary cloud rather than failing; explicit `save-relay mirror` commands still surface it.
pub(crate) fn secondary_cred_unavailable(error: &Error) -> bool {
    matches!(
        error,
        Error::NotSetUp | Error::Credentials(_) | Error::ReauthNeeded(_) | Error::AuthFailed
    )
}

/// The engine session for one cloud, built from the command's layout, device and clock.
fn session<'a>(remote: &'a dyn Remote, c: &Ctx) -> Session<'a> {
    Session {
        remote,
        layout: c.layout.clone(),
        device: c.device.to_string(),
        now: c.now,
    }
}

/// The actions after which the saves and the server agree, so the mirror reconciles and the mark
/// is settled.
fn synced(action: Action) -> bool {
    matches!(
        action,
        Action::Noop | Action::Adopted | Action::Pulled | Action::Pushed
    )
}

/// The other cloud.
fn other_cloud(which: Which) -> Which {
    match which {
        Which::Primary => Which::Secondary,
        Which::Secondary => Which::Primary,
    }
}

/// Run the engine on the primary, and on the secondary when the primary is unreachable. Returns
/// the report and which cloud served it.
fn run_engine(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    checkpoint: bool,
) -> Result<(SyncReport, Which)> {
    let primary = session(p.primary, c);
    let primary_report = if checkpoint {
        sync::checkpoint_unlocked(&primary, c.game, c.store, resolve)?
    } else {
        sync::push_unlocked(&primary, c.game, c.store, resolve)?
    };
    if primary_report.sync.action != Action::Deferred {
        return Ok((primary_report, Which::Primary));
    }
    let secondary = session(p.secondary, c);
    let secondary_result = if checkpoint {
        sync::checkpoint_unlocked(&secondary, c.game, c.store, resolve)
    } else {
        sync::push_unlocked(&secondary, c.game, c.store, resolve)
    };
    match secondary_result {
        Ok(report) => Ok((report, Which::Secondary)),
        Err(error) if secondary_cred_unavailable(&error) => Ok((primary_report, Which::Primary)),
        Err(error) => Err(error),
    }
}

/// After the engine ran on `served_by`: when the saves are in step, reconcile the two clouds
/// (X6), clearing or raising the pending record, and (for a real push) remove this device's stale
/// mark from the other cloud when the served cloud has none. A reconcile error is not the
/// command's error: the engine's result stands.
fn finish_push(
    p: &Pair,
    c: &Ctx,
    report: SyncReport,
    served_by: Which,
    real_push: bool,
) -> Mirrored {
    if !synced(report.sync.action) {
        return Mirrored {
            report,
            served_by,
            mirror: None,
            pending: Vec::new(),
        };
    }
    let id = &c.game.manifest.id;
    let (mirror, pending) = match reconcile_game_with_store(
        p.primary,
        p.secondary,
        c.layout,
        id,
        c.scratch,
        Some(c.store),
    ) {
        Ok(report) => {
            let _ = c.store.clear_mirror_pending(id);
            (Some(report), Vec::new())
        }
        Err(_) => {
            let _ = c.store.mark_mirror_pending(id);
            (None, vec![other_cloud(served_by)])
        }
    };
    if real_push {
        remove_stale_mark(p, c, id, served_by);
    } else {
        copy_own_mark_if_absent(p, c, id, served_by);
    }
    Mirrored {
        report,
        served_by,
        mirror,
        pending,
    }
}

/// Push to both clouds (X7): the engine runs on the primary, or the secondary when the primary
/// cannot be reached, and the two clouds are reconciled around it.
pub fn push_mirrored(p: &Pair, c: &Ctx, resolve: Option<Resolve>) -> Result<Mirrored> {
    let _lock = crate::lock::acquire(&c.store.dirs().data, &c.game.manifest.id)?;
    let (report, served_by) = run_engine(p, c, resolve, false)?;
    Ok(finish_push(p, c, report, served_by, true))
}

/// A checkpoint to both clouds (X7): as `push_mirrored`, but the mark is left as the engine left
/// it (a checkpoint keeps this device's open-elsewhere mark).
pub fn checkpoint_mirrored(p: &Pair, c: &Ctx, resolve: Option<Resolve>) -> Result<Mirrored> {
    let _lock = crate::lock::acquire(&c.store.dirs().data, &c.game.manifest.id)?;
    let (report, served_by) = run_engine(p, c, resolve, true)?;
    Ok(finish_push(p, c, report, served_by, false))
}

/// Pull from either cloud (X7): reconcile first (best effort), then the engine runs on the
/// primary, or the secondary when the primary is offline; when the engine uploaded, the clouds
/// are reconciled again, and a cloud that could not be brought level is recorded as behind. After
/// a pull the served cloud's open-elsewhere mark is copied to the other cloud.
pub fn pull_mirrored(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    anyway: bool,
) -> Result<Mirrored> {
    pull_both(p, c, resolve, anyway, Ending::Quit)
}

/// `pull_mirrored` with the player's answer to the choice a waiting `wrap` asked
/// (`sync::pull_chosen`).
pub(crate) fn pull_mirrored_chosen(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    anyway: bool,
) -> Result<Mirrored> {
    pull_both(p, c, resolve, anyway, Ending::Chosen)
}

/// `pull_mirrored` for a late `answer` (`sync::pull_for_answer`): no mark is written or copied,
/// and an ended session's mark is cleared on both clouds.
pub(crate) fn pull_mirrored_for_answer(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    anyway: bool,
    asked: u64,
) -> Result<Mirrored> {
    pull_both(p, c, resolve, anyway, Ending::Answered { asked })
}

fn pull_both(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    anyway: bool,
    ending: Ending,
) -> Result<Mirrored> {
    let pull = |s: &sync::Session| sync::pull_unlocked(s, c.game, c.store, resolve, anyway, ending);
    let id = &c.game.manifest.id;
    let _lock = crate::lock::acquire(&c.store.dirs().data, id)?;
    // Bring the clouds level first so the pull reads the newer save. A failure only records the
    // game for the next run once at least one cloud answers; the pull itself still goes ahead.
    let (mirror, reconciled) = match reconcile_game_with_store(
        p.primary,
        p.secondary,
        c.layout,
        id,
        c.scratch,
        Some(c.store),
    ) {
        Ok(report) => {
            let _ = c.store.clear_mirror_pending(id);
            (Some(report), true)
        }
        Err(_) => (None, false),
    };
    preserve_other_mark_on_primary(p, c, id);
    let primary = session(p.primary, c);
    let primary_report = pull(&primary)?;
    let (report, served_by) = if primary_report.sync.action == Action::Offline {
        let secondary = session(p.secondary, c);
        match pull(&secondary) {
            Ok(report) => (report, Which::Secondary),
            Err(error) if secondary_cred_unavailable(&error) => (primary_report, Which::Primary),
            Err(error) => return Err(error),
        }
    } else {
        (primary_report, Which::Primary)
    };
    // A pull that uploaded (play not yet synced, or a conflict this device's copy won) put a new
    // revision on the served cloud only: bring the other cloud level, as a push does.
    let (mirror, reconciled) = if report.sync.action == Action::Pushed {
        match reconcile_game_with_store(
            p.primary,
            p.secondary,
            c.layout,
            id,
            c.scratch,
            Some(c.store),
        ) {
            Ok(after) => {
                let _ = c.store.clear_mirror_pending(id);
                (Some(after), true)
            }
            Err(_) => (mirror, false),
        }
    } else {
        (mirror, reconciled)
    };
    if synced(report.sync.action) {
        match ending {
            // Best effort, as `copy_mark`: the engine cleared the served cloud's.
            Ending::Answered { asked } => {
                for remote in [p.primary, p.secondary] {
                    let _ = sync::clear_ended_mark(&session(remote, c), id, asked);
                }
            }
            _ => copy_mark(p, c, id, served_by),
        }
    }
    let pending = if !reconciled && report.sync.action != Action::Offline {
        let _ = c.store.mark_mirror_pending(id);
        vec![other_cloud(served_by)]
    } else {
        Vec::new()
    };
    Ok(Mirrored {
        report,
        served_by,
        mirror,
        pending,
    })
}

/// Restore a history entry across both clouds (#776): under one per-game lock, reconcile first
/// (best effort), run `restore_unlocked` on the primary (or the secondary when the primary is
/// unreachable or does not hold that older entry), copy any local-changes backup entry, and
/// reconcile both clouds afterwards.
pub fn restore_mirrored(p: &Pair, c: &Ctx, entry: &str) -> Result<MirroredRestore> {
    let id = &c.game.manifest.id;
    let _lock = crate::lock::acquire(&c.store.dirs().data, id)?;
    let _ = reconcile_game_with_store(
        p.primary,
        p.secondary,
        c.layout,
        id,
        c.scratch,
        Some(c.store),
    );
    let primary = session(p.primary, c);
    let (report, served_by) = match sync::restore_unlocked(&primary, c.game, c.store, entry) {
        Ok(report) => (report, Which::Primary),
        Err(primary_err @ (Error::Unreachable(_) | Error::NoSuchEntry(_))) => {
            let secondary = session(p.secondary, c);
            match sync::restore_unlocked(&secondary, c.game, c.store, entry) {
                Ok(report) => (report, Which::Secondary),
                Err(sec_err)
                    if secondary_cred_unavailable(&sec_err)
                        || matches!(primary_err, Error::NoSuchEntry(_)) =>
                {
                    return Err(primary_err);
                }
                Err(sec_err) => return Err(sec_err),
            }
        }
        Err(other) => return Err(other),
    };
    if let Some(backup) = report.backup.as_deref() {
        let (from_remote, to_remote) = match served_by {
            Which::Primary => (p.primary, p.secondary),
            Which::Secondary => (p.secondary, p.primary),
        };
        let _ = copy_entry(from_remote, to_remote, c.layout, id, backup, c.scratch);
    }
    let (mirror, pending) = match reconcile_game_with_store(
        p.primary,
        p.secondary,
        c.layout,
        id,
        c.scratch,
        Some(c.store),
    ) {
        Ok(m) => {
            let _ = c.store.clear_mirror_pending(id);
            (Some(m), Vec::new())
        }
        Err(_) => {
            let _ = c.store.mark_mirror_pending(id);
            (None, vec![other_cloud(served_by)])
        }
    };
    Ok(MirroredRestore {
        report,
        served_by,
        mirror,
        pending,
    })
}

/// Settle a delayed open-elsewhere mark across both clouds (#776): when `mark_waiting` is set,
/// acquire the per-game lock once, attempt the conditional mark write on both clouds best-effort,
/// and clear `mark_waiting` once at least one reachable cloud settles it.
pub fn remark_mirrored(
    p: &Pair,
    layout: &Layout,
    device: &str,
    now: u64,
    game: &str,
    store: &LocalStore,
) -> Result<RemarkOutcome> {
    if !store.mark_waiting(game) {
        return Ok(RemarkOutcome::NotWaiting);
    }
    let _lock = crate::lock::acquire(&store.dirs().data, game)?;
    if !store.mark_waiting(game) {
        return Ok(RemarkOutcome::NotWaiting);
    }
    let revision_read = store.load_last(game)?.map(|last| last.revision);
    let primary_session = Session {
        remote: p.primary,
        layout: layout.clone(),
        device: device.to_string(),
        now,
    };
    let secondary_session = Session {
        remote: p.secondary,
        layout: layout.clone(),
        device: device.to_string(),
        now,
    };
    let primary_res = sync::remark_on_unlocked(&primary_session, game, store, revision_read);
    let secondary_res =
        match sync::remark_on_unlocked(&secondary_session, game, store, revision_read) {
            Err(error) if secondary_cred_unavailable(&error) => Err(Error::Unreachable(
                "secondary credential unavailable".into(),
            )),
            other => other,
        };
    match (primary_res, secondary_res) {
        (Ok(p_out), Ok(s_out)) => {
            if p_out == RemarkOutcome::MovedOn || s_out == RemarkOutcome::MovedOn {
                if p_out == RemarkOutcome::Kept {
                    sync::clear_own_mark_best_effort(&primary_session, game);
                }
                if s_out == RemarkOutcome::Kept {
                    sync::clear_own_mark_best_effort(&secondary_session, game);
                }
                store.clear_mark_waiting(game)?;
                return Ok(RemarkOutcome::MovedOn);
            }
            store.clear_mark_waiting(game)?;
            if p_out == RemarkOutcome::Elsewhere || s_out == RemarkOutcome::Elsewhere {
                Ok(RemarkOutcome::Elsewhere)
            } else {
                Ok(p_out)
            }
        }
        (Ok(p_out), Err(_)) => {
            store.clear_mark_waiting(game)?;
            Ok(p_out)
        }
        (Err(Error::Unreachable(_)), Ok(s_out)) => {
            store.clear_mark_waiting(game)?;
            Ok(s_out)
        }
        (Err(primary_err), _) => Err(primary_err),
    }
}

/// Preserve another device's secondary-cloud mark when the primary has no mark of its own.
/// Best effort: a transient write failure or concurrent mark write never aborts `pull_mirrored`.
fn preserve_other_mark_on_primary(p: &Pair, c: &Ctx, game: &str) {
    let path = c.layout.playing_path(game);
    if !matches!(p.primary.get(&path), Err(Error::NotFound(_))) {
        return;
    }
    let Ok((bytes, _)) = p.secondary.get(&path) else {
        return;
    };
    let Ok(mark) = Mark::from_json(std::str::from_utf8(&bytes).unwrap_or_default()) else {
        return;
    };
    if !matches!(
        presence::check(Some(&mark), c.device),
        Hold::Elsewhere { .. }
    ) {
        return;
    }
    if ensure_dir(p.primary, &c.layout.game_dir(game)).is_ok() {
        let _ = p.primary.put(&path, &bytes, &Precondition::Absent);
    }
}

/// What `retry_each_pending` did: the games it caught up, and the games it could not, each with
/// its error. A caller gives every game in `done` its follow-up step whatever `failed` holds
/// (#861).
#[derive(Debug)]
pub struct Retried {
    pub done: Vec<MirrorReport>,
    pub failed: Vec<(String, Error)>,
}

/// Catch up every game whose second cloud is behind: reconcile each, and clear the record when it
/// worked. An unreachable cloud leaves the record for the next run. Another error leaves it too,
/// and is reported with its game after every game was tried (#861). `Err` is only a pending list
/// that could not be read or written.
pub fn retry_each_pending(p: &Pair, c: &Ctx) -> Result<Retried> {
    let mut done = Vec::new();
    let mut failed = Vec::new();
    for game in c.store.mirror_pending()? {
        match reconcile_game_with_store(
            p.primary,
            p.secondary,
            c.layout,
            &game,
            c.scratch,
            Some(c.store),
        ) {
            Ok(report) => {
                c.store.clear_mirror_pending(&game)?;
                remove_stale_mark_both(p, c, &game);
                done.push(report);
            }
            Err(Error::Unreachable(_)) => {}
            Err(error) => failed.push((game, error)),
        }
    }
    Ok(Retried { done, failed })
}

/// `retry_each_pending` for a caller that has nothing to do per game: every game is tried, and
/// the first failure is the error. On an error the reports of the games caught up are not handed
/// back, so a caller with a follow-up step per game calls `retry_each_pending` instead (#861).
pub fn retry_pending(p: &Pair, c: &Ctx) -> Result<Vec<MirrorReport>> {
    let Retried { done, failed } = retry_each_pending(p, c)?;
    match failed.into_iter().next() {
        Some((_, error)) => Err(error),
        None => Ok(done),
    }
}

/// Remove this device's stale `playing.json` from the other cloud when the served cloud has none
/// (the engine cleared that one). Best effort: a failed read or delete is left for the next run.
fn remove_stale_mark(p: &Pair, c: &Ctx, game: &str, served_by: Which) {
    let (served, far) = match served_by {
        Which::Primary => (p.primary, p.secondary),
        Which::Secondary => (p.secondary, p.primary),
    };
    let path = c.layout.playing_path(game);
    match served.get(&path) {
        Err(Error::NotFound(_)) => {}
        _ => return,
    }
    if let Ok((bytes, _)) = far.get(&path) {
        if names_device(&bytes, c.device) {
            let _ = far.delete(&path);
        }
    }
}

/// After a retry: remove this device's stale `playing.json` from whichever cloud holds it while
/// the other has none. Best effort, never an error.
pub(crate) fn remove_stale_mark_both(p: &Pair, c: &Ctx, game: &str) {
    let path = c.layout.playing_path(game);
    let primary = p.primary.get(&path);
    let secondary = p.secondary.get(&path);
    match (&primary, &secondary) {
        (Err(Error::NotFound(_)), Ok((bytes, _))) if names_device(bytes, c.device) => {
            let _ = p.secondary.delete(&path);
        }
        (Ok((bytes, _)), Err(Error::NotFound(_))) if names_device(bytes, c.device) => {
            let _ = p.primary.delete(&path);
        }
        _ => {}
    }
}

/// Copy the served cloud's `playing.json` bytes to the other cloud, so a device on either cloud
/// sees the mark. Best effort, never an error.
fn copy_mark(p: &Pair, c: &Ctx, game: &str, served_by: Which) {
    let (from, to) = match served_by {
        Which::Primary => (p.primary, p.secondary),
        Which::Secondary => (p.secondary, p.primary),
    };
    let path = c.layout.playing_path(game);
    if let Ok((bytes, _)) = from.get(&path) {
        if ensure_dir(to, &c.layout.game_dir(game)).is_ok() {
            let _ = to.put(&path, &bytes, &Precondition::Any);
        }
    }
}

/// After a checkpoint: copy this device's `playing.json` to the other cloud only when the other
/// cloud has no mark yet (`Precondition::Absent`), never replacing another device's mark.
fn copy_own_mark_if_absent(p: &Pair, c: &Ctx, game: &str, served_by: Which) {
    let (from, to) = match served_by {
        Which::Primary => (p.primary, p.secondary),
        Which::Secondary => (p.secondary, p.primary),
    };
    let path = c.layout.playing_path(game);
    let Ok((bytes, _)) = from.get(&path) else {
        return;
    };
    if !names_device(&bytes, c.device) {
        return;
    }
    if !matches!(to.get(&path), Err(Error::NotFound(_))) {
        return;
    }
    if ensure_dir(to, &c.layout.game_dir(game)).is_ok() {
        let _ = to.put(&path, &bytes, &Precondition::Absent);
    }
}

/// Whether these `playing.json` bytes name this device.
fn names_device(bytes: &[u8], device: &str) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| Mark::from_json(text).ok())
        .is_some_and(|mark| presence::check(Some(&mark), device) == Hold::Mine)
}
