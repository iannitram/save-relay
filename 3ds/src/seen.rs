//! When a title's save on this console last changed (#850). The console keeps no time for a save,
//! so the app remembers, per title, the hash of the save it last saw and when it saw it
//! (`<store_data>/3ds-save-seen.json`).
//!
//! A save that differs from the remembered one changed some time after that last sight, and only
//! that earlier bound is certain. It is the time the conflict rule gets, so an old save never wins
//! on a time it cannot stand behind. With no bound (first sight of a title, or a console clock
//! that is unset or was set back) the time is `0`, which loses to any copy on the service.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// A console clock before this (2025-01-01) is unset.
const EARLIEST_CLOCK: u64 = 1_735_689_600;

/// What is remembered of one title.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Seen {
    hash: String,
    /// The last time the app saw this save; `0` when the clock could not say.
    seen_at: u64,
    /// The save changed after this; `0` when unknown.
    changed_after: u64,
}

/// The remembered saves of every title, by game id.
#[derive(Debug, Default)]
pub struct SeenSaves(BTreeMap<String, Seen>);

impl SeenSaves {
    /// Reads the record at `path`. A missing or unreadable one is empty: every time is unknown.
    pub fn load(path: &Path) -> Self {
        let titles = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self(titles)
    }

    /// Records that `game_id`'s save hashes to `hash` at `now`, and answers the time it is known
    /// to have changed after (seconds since the Unix epoch, `0` when unknown).
    pub fn observe(&mut self, game_id: &str, hash: &str, now: u64) -> u64 {
        let clock = (now >= EARLIEST_CLOCK).then_some(now);
        let Some(seen) = self.0.get_mut(game_id) else {
            self.0.insert(
                game_id.to_string(),
                Seen {
                    hash: hash.to_string(),
                    seen_at: clock.unwrap_or(0),
                    changed_after: 0,
                },
            );
            return 0;
        };
        // A time later than the clock says it is now means the clock was set back.
        if let Some(now) = clock {
            if seen.seen_at > now {
                seen.seen_at = 0;
            }
            if seen.changed_after > now {
                seen.changed_after = 0;
            }
        }
        if seen.hash != hash {
            seen.changed_after = seen.seen_at;
            seen.hash = hash.to_string();
        }
        if let Some(now) = clock {
            seen.seen_at = now;
        }
        seen.changed_after
    }

    /// Writes the record to `path`. Best effort: a lost write leaves an older sight, which only
    /// makes a later time earlier or unknown.
    pub fn save(&self, path: &Path) {
        let Ok(json) = serde_json::to_string_pretty(&self.0) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, format!("{json}\n")).is_err()
            || crate::sync::rename_atomic(&tmp, path).is_err()
        {
            let _ = fs::remove_file(&tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_793_476_260;

    #[test]
    fn a_first_sight_has_no_time_and_a_change_is_dated_to_the_sight_before_it() {
        let mut seen = SeenSaves::default();
        assert_eq!(seen.observe("g", "a", T), 0);
        assert_eq!(seen.observe("g", "a", T + 10), 0);
        assert_eq!(seen.observe("g", "b", T + 100), T + 10);
        assert_eq!(seen.observe("g", "b", T + 200), T + 10);
        assert_eq!(seen.observe("g", "c", T + 300), T + 200);
        assert_eq!(seen.observe("other", "c", T + 300), 0);
    }

    #[test]
    fn an_unset_clock_records_no_time() {
        let mut seen = SeenSaves::default();
        assert_eq!(seen.observe("g", "a", 1_000), 0);
        assert_eq!(seen.observe("g", "b", 2_000), 0);
        assert_eq!(seen.observe("g", "b", T), 0);
        // The last sight with a set clock stays the bound while the clock is unset.
        assert_eq!(seen.observe("g", "c", 3_000), T);
        assert_eq!(seen.observe("g", "d", T + 100), T);
    }

    #[test]
    fn a_clock_set_back_forgets_the_later_times() {
        let mut seen = SeenSaves::default();
        seen.observe("g", "a", T + 1_000);
        assert_eq!(seen.observe("g", "b", T + 2_000), T + 1_000);
        assert_eq!(seen.observe("g", "b", T), 0);
        assert_eq!(seen.observe("g", "c", T + 10), T);
    }

    /// A scratch folder, removed when the test ends or panics.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_record_survives_a_restart_and_a_damaged_one_is_empty() {
        let dir = Scratch(
            std::env::temp_dir().join(format!("save-relay-3ds-seen-{}", std::process::id())),
        );
        let path = dir.0.join("data").join("seen.json");
        let mut seen = SeenSaves::load(&path);
        seen.observe("g", "a", T);
        seen.save(&path);
        seen.observe("g", "a", T + 5);
        seen.save(&path);
        assert_eq!(SeenSaves::load(&path).observe("g", "b", T + 50), T + 5);
        fs::write(&path, "not json").unwrap();
        assert_eq!(SeenSaves::load(&path).observe("g", "b", T + 50), 0);
    }
}
