//! Running the engine with the mirror around it (X7, ADR 0012): a push goes to both clouds and a
//! pull comes from whichever is reachable, with a reconcile (X6) around it, the open-elsewhere
//! mark kept on both clouds, and a record of games whose second cloud is behind so the next run
//! catches them up. The engine (`sync`) is unchanged.

use crate::api::{Action, SyncReport};
use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::local::LocalStore;
use crate::mirror::reconcile::{reconcile_game, MirrorReport};
use crate::mirror::Which;
use crate::presence::{self, Hold, Mark};
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::sync::{self, Game, Resolve, Session};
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

/// What a mirrored command did: the engine's report, which cloud served it, the reconcile when
/// one ran, and the clouds still behind (empty when none).
pub struct Mirrored {
    pub report: SyncReport,
    pub served_by: Which,
    pub mirror: Option<MirrorReport>,
    pub pending: Vec<Which>,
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
    let report = if checkpoint {
        sync::checkpoint_unlocked(&primary, c.game, c.store, resolve)?
    } else {
        sync::push_unlocked(&primary, c.game, c.store, resolve)?
    };
    if report.sync.action != Action::Deferred {
        return Ok((report, Which::Primary));
    }
    let secondary = session(p.secondary, c);
    let report = if checkpoint {
        sync::checkpoint_unlocked(&secondary, c.game, c.store, resolve)?
    } else {
        sync::push_unlocked(&secondary, c.game, c.store, resolve)?
    };
    Ok((report, Which::Secondary))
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
    let (mirror, pending) = match reconcile_game(p.primary, p.secondary, c.layout, id, c.scratch) {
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
/// primary, or the secondary when the primary is offline; after a pull the served cloud's
/// open-elsewhere mark is copied to the other cloud.
pub fn pull_mirrored(
    p: &Pair,
    c: &Ctx,
    resolve: Option<Resolve>,
    anyway: bool,
) -> Result<Mirrored> {
    let id = &c.game.manifest.id;
    let _lock = crate::lock::acquire(&c.store.dirs().data, id)?;
    // Bring the clouds level first so the pull reads the newer save. A failure only records the
    // game for the next run once at least one cloud answers; the pull itself still goes ahead.
    let (mirror, reconciled) = match reconcile_game(p.primary, p.secondary, c.layout, id, c.scratch)
    {
        Ok(report) => {
            let _ = c.store.clear_mirror_pending(id);
            (Some(report), true)
        }
        Err(_) => (None, false),
    };
    preserve_other_mark_on_primary(p, c, id);
    let primary = session(p.primary, c);
    let report = sync::pull_unlocked(&primary, c.game, c.store, resolve, anyway)?;
    let (report, served_by) = if report.sync.action == Action::Offline {
        let secondary = session(p.secondary, c);
        let report = sync::pull_unlocked(&secondary, c.game, c.store, resolve, anyway)?;
        (report, Which::Secondary)
    } else {
        (report, Which::Primary)
    };
    if synced(report.sync.action) {
        copy_mark(p, c, id, served_by);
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

/// Catch up every game whose second cloud is behind: reconcile each, and clear the record when it
/// worked. An unreachable cloud leaves the record for the next run; another error is returned.
pub fn retry_pending(p: &Pair, c: &Ctx) -> Result<Vec<MirrorReport>> {
    let mut done = Vec::new();
    for game in c.store.mirror_pending()? {
        match reconcile_game(p.primary, p.secondary, c.layout, &game, c.scratch) {
            Ok(report) => {
                c.store.clear_mirror_pending(&game)?;
                remove_stale_mark_both(p, c, &game);
                done.push(report);
            }
            Err(Error::Unreachable(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(done)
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

/// Whether these `playing.json` bytes name this device.
fn names_device(bytes: &[u8], device: &str) -> bool {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| Mark::from_json(text).ok())
        .is_some_and(|mark| presence::check(Some(&mark), device) == Hold::Mine)
}
