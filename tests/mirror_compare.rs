//! The pure decision of the two-cloud mirror (X4): given what each cloud holds for one game,
//! say what to do. Invented ids only.
use save_relay::mirror::{
    compare, Side, Verdict,
    Which::{Primary, Secondary},
};
use save_relay::state::ServerState;
use std::collections::BTreeSet;

fn state(revision: u64, entry: &str, time: &str) -> ServerState {
    ServerState {
        format: 1,
        game: "fixture".into(),
        revision,
        device: "device-one".into(),
        time: time.into(),
        entry: entry.into(),
        files: vec![],
    }
}

fn side(revision: u64, entry: &str, time: &str, entries: &[&str]) -> Side {
    Side {
        state: Some(state(revision, entry, time)),
        entries: entries
            .iter()
            .map(|e| e.to_string())
            .collect::<BTreeSet<_>>(),
    }
}

fn none() -> Side {
    Side {
        state: None,
        entries: BTreeSet::new(),
    }
}

const T1: &str = "2026-12-09T10:00:00Z";
const T2: &str = "2026-12-09T11:00:00Z";

#[test]
fn nothing_on_either_cloud_is_empty() {
    assert_eq!(compare(&none(), &none()), Verdict::Empty);
}

#[test]
fn a_game_on_one_cloud_only_is_seeded_to_the_other() {
    let a = side(1, "e1", T1, &["e1"]);
    assert_eq!(
        compare(&a, &none()),
        Verdict::Seed {
            from: Primary,
            to: Secondary
        }
    );
    assert_eq!(
        compare(&none(), &a),
        Verdict::Seed {
            from: Secondary,
            to: Primary
        }
    );
}

#[test]
fn the_same_current_entry_is_in_sync_whatever_else_each_holds() {
    let a = side(2, "e2", T2, &["e1", "e2"]);
    let b = side(2, "e2", T2, &["e2"]);
    assert_eq!(compare(&a, &b), Verdict::InSync);
}

#[test]
fn a_cloud_whose_current_entry_is_in_the_others_history_is_behind() {
    let ahead = side(3, "e3", T2, &["e1", "e2", "e3"]);
    let behind = side(2, "e2", T1, &["e1", "e2"]);
    assert_eq!(
        compare(&ahead, &behind),
        Verdict::FastForward {
            from: Primary,
            to: Secondary
        }
    );
    assert_eq!(
        compare(&behind, &ahead),
        Verdict::FastForward {
            from: Secondary,
            to: Primary
        }
    );
}

#[test]
fn two_different_new_entries_diverged_and_the_newer_state_time_wins() {
    let a = side(2, "ea", T1, &["e1", "ea"]);
    let b = side(2, "eb", T2, &["e1", "eb"]);
    assert_eq!(compare(&a, &b), Verdict::Diverged { winner: Secondary });
    assert_eq!(compare(&b, &a), Verdict::Diverged { winner: Primary });
}

#[test]
fn a_tie_on_state_time_goes_to_the_primary() {
    let a = side(2, "ea", T1, &["ea"]);
    let b = side(2, "eb", T1, &["eb"]);
    assert_eq!(compare(&a, &b), Verdict::Diverged { winner: Primary });
}

#[test]
fn a_higher_revision_whose_history_lost_the_others_entry_is_diverged_not_ahead() {
    // Retention pruned e2 from the primary, so e2 cannot be shown to be an ancestor.
    let a = side(5, "e5", T2, &["e5"]);
    let b = side(2, "e2", T1, &["e1", "e2"]);
    assert_eq!(compare(&a, &b), Verdict::Diverged { winner: Primary });
}

#[test]
fn compare_does_not_change_its_inputs() {
    let a = side(2, "ea", T1, &["ea"]);
    let b = side(2, "eb", T2, &["eb"]);
    let (a0, b0) = (a.clone(), b.clone());
    let _ = compare(&a, &b);
    assert_eq!((a, b), (a0, b0));
}

#[test]
fn the_same_entry_at_different_revisions_is_brought_level_from_the_higher_one() {
    // A merge that reached only one cloud (#857).
    let merged = side(3, "eb", T2, &["ea", "eb"]);
    let behind = side(1, "eb", T2, &["ea", "eb"]);
    assert_eq!(
        compare(&merged, &behind),
        Verdict::FastForward {
            from: Primary,
            to: Secondary
        }
    );
    assert_eq!(
        compare(&behind, &merged),
        Verdict::FastForward {
            from: Secondary,
            to: Primary
        }
    );
}
