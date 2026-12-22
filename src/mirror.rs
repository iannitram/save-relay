//! The pure decision of the two-cloud mirror (X4, ADR 0012): given what each cloud holds for one
//! game, say what to do. No I/O.

pub mod copy;
pub mod reconcile;
pub mod run;
pub mod tree;

use crate::stamp;
use crate::state::ServerState;
use std::cmp::Ordering;
use std::collections::BTreeSet;

/// Which of the two clouds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Primary,
    Secondary,
}

/// What one cloud holds for one game: its `state.json` (None when it has none) and the names of
/// the entries under `history/`, which include the current entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub state: Option<ServerState>,
    pub entries: BTreeSet<String>,
}

/// What to do, given what each side holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Empty,
    InSync,
    Seed { from: Which, to: Which },
    FastForward { from: Which, to: Which },
    Diverged { winner: Which },
}

/// The decision for one game across the two clouds. Pure: takes both sides by reference and
/// changes nothing.
pub fn compare(primary: &Side, secondary: &Side) -> Verdict {
    match (&primary.state, &secondary.state) {
        (None, None) => Verdict::Empty,
        (Some(_), None) => Verdict::Seed {
            from: Which::Primary,
            to: Which::Secondary,
        },
        (None, Some(_)) => Verdict::Seed {
            from: Which::Secondary,
            to: Which::Primary,
        },
        (Some(p), Some(s)) => {
            if p.entry == s.entry {
                // Only a merge renumbers an entry: the lower cloud never got its state (#857).
                return match p.revision.cmp(&s.revision) {
                    Ordering::Equal => Verdict::InSync,
                    Ordering::Greater => Verdict::FastForward {
                        from: Which::Primary,
                        to: Which::Secondary,
                    },
                    Ordering::Less => Verdict::FastForward {
                        from: Which::Secondary,
                        to: Which::Primary,
                    },
                };
            }
            if primary.entries.contains(&s.entry) && p.revision > s.revision {
                return Verdict::FastForward {
                    from: Which::Primary,
                    to: Which::Secondary,
                };
            }
            if secondary.entries.contains(&p.entry) && s.revision > p.revision {
                return Verdict::FastForward {
                    from: Which::Secondary,
                    to: Which::Primary,
                };
            }
            Verdict::Diverged {
                winner: later_side(&p.time, &s.time),
            }
        }
    }
}

/// The later `state.time` wins; equal times, or a time that does not parse (treated as 0), go to
/// the primary.
fn later_side(primary_time: &str, secondary_time: &str) -> Which {
    let primary_secs = stamp::parse_rfc3339(primary_time).unwrap_or(0);
    let secondary_secs = stamp::parse_rfc3339(secondary_time).unwrap_or(0);
    if secondary_secs > primary_secs {
        Which::Secondary
    } else {
        Which::Primary
    }
}
