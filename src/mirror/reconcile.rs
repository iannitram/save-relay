//! Bringing one game's two clouds back together (X6, ADR 0012): read each cloud's `state.json`
//! and history, ask `compare` (X4) what to do, and do it with `copy_entry` (X5). A seed or a
//! fast-forward copies the ahead cloud's current entry to the other and writes that cloud's
//! `state.json` bytes unchanged; a divergence copies each side's current entry to the other and
//! writes one merged `state.json` (the newer side's state, one revision past the highest either
//! held) to both, so the loser survives in history on both clouds. Idempotent: a second run finds
//! the clouds in sync. The open-elsewhere mark and the pending marker are outside this function.

use crate::error::{Error, Result};
use crate::layout::Layout;
use crate::local::LocalStore;
use crate::mirror::copy::copy_entry;
use crate::mirror::{compare, Side, Verdict, Which};
use crate::remote::{ensure_dir, Precondition, Remote};
use crate::state::ServerState;
use crate::sync::publish_state_bytes;
use std::collections::BTreeSet;
use std::path::Path;

/// What `reconcile_game` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorReport {
    pub game: String,
    pub verdict: Verdict,
    /// Entries copied this run, in the order copied.
    pub copied_entries: Vec<String>,
    /// Clouds whose `state.json` was written.
    pub state_written: Vec<Which>,
    /// `Diverged`: the losing side's current entry.
    pub kept_loser: Option<String>,
}

/// One cloud as this pass reads it: the compare `Side` plus the raw `state.json` bytes and etag
/// (`None` when the cloud has no state), which a write needs to keep its precondition.
struct Cloud {
    side: Side,
    state_bytes: Option<Vec<u8>>,
    state_etag: Option<String>,
}

/// Read one cloud for `game`: its `state.json` (raw bytes and etag kept, `NotFound` means none)
/// and the entry folder names under `history/` (`NotFound` means none). Any other error,
/// `Unreachable` first of all, returns at once with nothing read from or written to the other.
fn read_cloud(remote: &dyn Remote, layout: &Layout, game: &str) -> Result<Cloud> {
    let (state_bytes, state_etag, state) = match remote.get(&layout.state_path(game)) {
        Ok((bytes, etag)) => {
            let text = std::str::from_utf8(&bytes)
                .map_err(|error| Error::StateInvalid(error.to_string()))?;
            let state = ServerState::from_json(text)?;
            if state.game != *game {
                return Err(Error::StateInvalid("state belongs to another game".into()));
            }
            (Some(bytes), Some(etag), Some(state))
        }
        Err(Error::NotFound(_)) => (None, None, None),
        Err(error) => return Err(error),
    };
    let entries = match remote.list(&layout.history_dir(game)) {
        Ok(entries) => entries
            .into_iter()
            .filter(|entry| entry.is_dir)
            .map(|entry| entry.name)
            .collect::<BTreeSet<_>>(),
        Err(Error::NotFound(_)) => BTreeSet::new(),
        Err(error) => return Err(error),
    };
    Ok(Cloud {
        side: Side { state, entries },
        state_bytes,
        state_etag,
    })
}

/// The state a cloud that the compare has decided must hold one. `None` is a state file that
/// changed underneath this pass, so it stops before writing anything.
fn state_ref(cloud: &Cloud) -> Result<&ServerState> {
    cloud.side.state.as_ref().ok_or_else(|| {
        Error::StateInvalid("reconcile: a cloud that should hold a state has none".into())
    })
}

/// The etag a guarded write must match. A missing state here means the same stop as `state_ref`.
fn etag_ref(cloud: &Cloud) -> Result<&str> {
    cloud.state_etag.as_deref().ok_or_else(|| {
        Error::StateInvalid("reconcile: a cloud that should hold a state has no etag".into())
    })
}

/// Bring `game`'s two clouds back together, returning what was copied and written.
///
/// Both clouds are read first, so an unreachable cloud writes nothing. `Empty` and `InSync` do
/// nothing. A seed or a fast-forward (also the rest of a merge that reached one cloud only) copies the ahead cloud's current entry to the other, makes
/// the game folder, and writes the source `state.json` bytes unchanged with `Absent` (no state
/// there) or `Match` (its own etag). A divergence copies each side's current entry to the other,
/// then writes the same merged state (the newer side's, `revision = max + 1`) to both with each
/// cloud's etag. On WebDAV remotes, `<game>/rev/<n>` is claimed first (#777). A refused
/// precondition is `Error::Changed`; entries already copied stay as harmless history.
pub fn reconcile_game(
    primary: &dyn Remote,
    secondary: &dyn Remote,
    layout: &Layout,
    game: &str,
    scratch: &Path,
) -> Result<MirrorReport> {
    reconcile_game_with_store(primary, secondary, layout, game, scratch, None)
}

/// `reconcile_game` with an optional `LocalStore` so `DriveClaimEvidence` is saved when a guarded
/// `state.json` write fails with `Error::MissingDriveClaim` (#777).
pub fn reconcile_game_with_store(
    primary: &dyn Remote,
    secondary: &dyn Remote,
    layout: &Layout,
    game: &str,
    scratch: &Path,
    store: Option<&LocalStore>,
) -> Result<MirrorReport> {
    let primary_cloud = read_cloud(primary, layout, game)?;
    let secondary_cloud = read_cloud(secondary, layout, game)?;
    let verdict = compare(&primary_cloud.side, &secondary_cloud.side);
    let mut report = MirrorReport {
        game: game.to_string(),
        verdict,
        copied_entries: Vec::new(),
        state_written: Vec::new(),
        kept_loser: None,
    };
    match verdict {
        Verdict::Empty | Verdict::InSync => {}
        Verdict::Seed { from, to } | Verdict::FastForward { from, to } => {
            let (from_cloud, to_cloud, from_remote, to_remote) = match from {
                Which::Primary => (&primary_cloud, &secondary_cloud, primary, secondary),
                Which::Secondary => (&secondary_cloud, &primary_cloud, secondary, primary),
            };
            let source_state = state_ref(from_cloud)?;
            let entry = source_state.entry.clone();
            let target_rev = source_state.revision;
            let bytes = from_cloud.state_bytes.as_deref().ok_or_else(|| {
                Error::StateInvalid("reconcile: the source cloud has no state".into())
            })?;
            ensure_dir(to_remote, &layout.game_dir(game))?;
            copy_entry(from_remote, to_remote, layout, game, &entry, scratch)?;
            report.copied_entries.push(entry.clone());
            let pre = match &to_cloud.state_etag {
                Some(etag) => Precondition::Match(etag.clone()),
                None => Precondition::Absent,
            };
            publish_state_bytes(
                to_remote, layout, None, store, game, target_rev, &entry, bytes, &pre, false,
            )?;
            report.state_written.push(to);
        }
        Verdict::Diverged { winner } => {
            let primary_entry = state_ref(&primary_cloud)?.entry.clone();
            let secondary_entry = state_ref(&secondary_cloud)?.entry.clone();
            copy_entry(primary, secondary, layout, game, &primary_entry, scratch)?;
            report.copied_entries.push(primary_entry.clone());
            copy_entry(secondary, primary, layout, game, &secondary_entry, scratch)?;
            report.copied_entries.push(secondary_entry.clone());

            let winner_state = match winner {
                Which::Primary => state_ref(&primary_cloud)?,
                Which::Secondary => state_ref(&secondary_cloud)?,
            };
            let highest = state_ref(&primary_cloud)?
                .revision
                .max(state_ref(&secondary_cloud)?.revision);
            let mut merged = winner_state.clone();
            merged.revision = highest
                .checked_add(1)
                .ok_or_else(|| Error::StateInvalid("revision overflow".into()))?;
            let bytes = serde_json::to_vec_pretty(&merged).map_err(|error| {
                Error::StateInvalid(format!("cannot serialize the merged state: {error}"))
            })?;
            let primary_pre = Precondition::Match(etag_ref(&primary_cloud)?.to_string());
            publish_state_bytes(
                primary,
                layout,
                None,
                store,
                game,
                merged.revision,
                &merged.entry,
                &bytes,
                &primary_pre,
                false,
            )?;
            report.state_written.push(Which::Primary);
            let secondary_pre = Precondition::Match(etag_ref(&secondary_cloud)?.to_string());
            publish_state_bytes(
                secondary,
                layout,
                None,
                store,
                game,
                merged.revision,
                &merged.entry,
                &bytes,
                &secondary_pre,
                false,
            )?;
            report.state_written.push(Which::Secondary);
            report.kept_loser = Some(match winner {
                Which::Primary => secondary_entry,
                Which::Secondary => primary_entry,
            });
        }
    }
    Ok(report)
}
