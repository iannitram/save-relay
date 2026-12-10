//! The 3DS route's conflict rule (#300, Q9; PM ruling on #428), the one rule the console app
//! (#341) and the Azahar-Universal fork call when `pull` or `push` reports a `Conflict`:
//!
//! - **First sync** (this device has no last-synced record for the title): the service's copy
//!   wins and the local save goes to the backups (`docs/3ds-layouts.md`, rule 5).
//! - Otherwise **the newer copy wins**, each copy's time as its own device's clock wrote it.
//! - **A tie goes to the service's copy**, so the local copy is kept as a backup.
//!
//! The losing copy is never lost: `Resolve::KeepServer` uploads the local save as a history
//! entry before it pulls, and `Resolve::KeepLocal` leaves the service's copy in the history.
//! A clock that runs fast or slow can pick the "wrong" side; the loser is still kept.
//! Pure: numbers or the engine's report in, a choice out.

use crate::api::SyncData;
use crate::stamp;
use crate::sync::Resolve;

/// Which copy wins a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Winner {
    /// This device's copy: push it (`Resolve::KeepLocal`).
    Local,
    /// The service's copy: pull it, the local one goes to the backups (`Resolve::KeepServer`).
    Service,
}

impl Winner {
    /// The engine's answer for this winner.
    pub fn resolve(self) -> Resolve {
        match self {
            Winner::Local => Resolve::KeepLocal,
            Winner::Service => Resolve::KeepServer,
        }
    }
}

/// Newest wins, by the two copies' times (seconds since the Unix epoch); a tie goes to the
/// service's copy.
pub fn newest_wins(local: u64, service: u64) -> Winner {
    if local > service {
        Winner::Local
    } else {
        Winner::Service
    }
}

/// The rule applied to a `Conflict` report from `pull`, `push` or `checkpoint`: the service's
/// copy on a first sync (the local side has no revision, so no last-synced record), else
/// [`newest_wins`] on the two sides' times. `None` when the report is not a conflict with both
/// sides, or a time does not parse; then ask the player.
pub fn resolve_conflict(report: &SyncData) -> Option<Resolve> {
    if report.action != crate::api::Action::Conflict {
        return None;
    }
    let (local, service) = (report.local.as_ref()?, report.server.as_ref()?);
    if local.revision.is_none() {
        return Some(Resolve::KeepServer);
    }
    let local = stamp::parse_rfc3339(&local.time)?;
    let service = stamp::parse_rfc3339(&service.time)?;
    Some(newest_wins(local, service).resolve())
}
