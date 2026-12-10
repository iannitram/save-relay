//! Bringing one game's two clouds back together (X6): seed, fast-forward, diverged (newest wins,
//! the loser kept in history on both), and a cloud that cannot be reached. Invented saves only.
#[path = "support/mirror_machine.rs"]
mod mirror_machine;
use mirror_machine::{history_of, layout, state_of, Machine, GAME};
use save_relay::mirror::reconcile::reconcile_game;
use save_relay::mirror::Verdict;
use save_relay::mirror::Which::{Primary, Secondary};
use save_relay::remote::MemoryRemote;

fn scratch() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("save-relay-reconcile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every file under the game's folder is byte for byte the same on both clouds, state.json included.
fn assert_same_bytes(a: &MemoryRemote, b: &MemoryRemote) {
    let v = save_relay::mirror::tree::verify_tree(a, b, "save-relay").unwrap();
    assert!(v.ok(), "{v:?}");
}

fn run(
    a: &MemoryRemote,
    b: &MemoryRemote,
) -> save_relay::Result<save_relay::mirror::reconcile::MirrorReport> {
    reconcile_game(a, b, &layout(), GAME, &scratch())
}

#[test]
fn two_empty_clouds_stay_empty() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let report = run(&a, &b).unwrap();
    assert_eq!(report.verdict, Verdict::Empty);
    assert!(a.file_paths().is_empty() && b.file_paths().is_empty());
}

#[test]
fn a_game_on_the_primary_only_is_seeded_to_the_secondary() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&a);
    let entry = state_of(&a).unwrap().entry;
    let report = run(&a, &b).unwrap();
    assert_eq!(
        report.verdict,
        Verdict::Seed {
            from: Primary,
            to: Secondary
        }
    );
    assert_eq!(report.copied_entries, vec![entry.clone()]);
    assert_eq!(report.state_written, vec![Secondary]);
    assert_eq!(state_of(&b), state_of(&a));
    assert_eq!(history_of(&b), vec![entry]);
    assert_same_bytes(&a, &b);
}

#[test]
fn a_cloud_that_is_behind_catches_up_and_a_second_run_does_nothing() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&a);
    run(&a, &b).unwrap();
    one.write("second");
    one.push_to(&a);
    let report = run(&a, &b).unwrap();
    assert_eq!(
        report.verdict,
        Verdict::FastForward {
            from: Primary,
            to: Secondary
        }
    );
    assert_eq!(state_of(&b).unwrap().revision, 2);
    assert_eq!(state_of(&b), state_of(&a));
    assert_eq!(history_of(&b), history_of(&a));
    assert_same_bytes(&a, &b);
    let again = run(&a, &b).unwrap();
    assert_eq!(again.verdict, Verdict::InSync);
    assert!(again.copied_entries.is_empty() && again.state_written.is_empty());
}

#[test]
fn the_secondary_ahead_of_the_primary_fast_forwards_the_primary() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&b);
    let report = run(&a, &b).unwrap();
    assert_eq!(
        report.verdict,
        Verdict::Seed {
            from: Secondary,
            to: Primary
        }
    );
    assert_eq!(state_of(&a), state_of(&b));
}

#[test]
fn diverged_clouds_take_the_newer_save_and_keep_the_other_in_history_on_both() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let one = Machine::new("device-one");
    let two = Machine::new("device-two");
    one.write("from-one");
    one.push_to(&a);
    two.write("from-two");
    two.clock.set(two.clock.get() + 3_600); // device two pushed an hour later
    two.push_to(&b);
    let loser = state_of(&a).unwrap().entry;
    let winner = state_of(&b).unwrap().entry;
    let report = run(&a, &b).unwrap();
    assert_eq!(report.verdict, Verdict::Diverged { winner: Secondary });
    assert_eq!(report.kept_loser, Some(loser.clone()));
    let (sa, sb) = (state_of(&a).unwrap(), state_of(&b).unwrap());
    assert_eq!(sa, sb);
    assert_eq!(sa.entry, winner);
    assert_eq!(
        sa.revision, 2,
        "one more than the highest revision either cloud had"
    );
    for history in [history_of(&a), history_of(&b)] {
        assert!(
            history.contains(&winner) && history.contains(&loser),
            "{history:?}"
        );
    }
    assert_eq!(run(&a, &b).unwrap().verdict, Verdict::InSync);
}

#[test]
fn an_unreachable_cloud_is_an_error_and_nothing_is_written_to_the_other() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&a);
    let before = a.file_paths();
    b.set_reachable(false);
    let error = run(&a, &b).unwrap_err();
    assert!(
        matches!(error, save_relay::Error::Unreachable(_)),
        "{error:?}"
    );
    assert_eq!(a.file_paths(), before);
}
