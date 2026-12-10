//! The 3DS conflict rule (`threeds::tie`; PM ruling on #428): first sync and ties go to the
//! service's copy, else the newer copy wins by its own device's clock. The whole trips through
//! the engine are in `tests/threeds_fixtures.rs`.
use save_relay::api::{Action, Side, SyncData};
use save_relay::stamp::rfc3339;
use save_relay::sync::Resolve;
use save_relay::threeds::tie::{newest_wins, resolve_conflict, Winner};
use save_relay::transfer::Counts;

const T: u64 = 1_793_476_260;

#[test]
fn newer_wins_and_a_tie_goes_to_the_service() {
    assert_eq!(newest_wins(T + 1, T), Winner::Local);
    assert_eq!(newest_wins(T, T + 1), Winner::Service);
    assert_eq!(newest_wins(T, T), Winner::Service);
    assert_eq!(newest_wins(0, 0), Winner::Service);
    assert_eq!(newest_wins(u64::MAX, 0), Winner::Local);
    // A clock a day fast or slow decides by what it wrote: the rule compares the times as given.
    assert_eq!(newest_wins(T + 86_400, T + 100), Winner::Local);
    assert_eq!(newest_wins(T - 86_400, T + 100), Winner::Service);
    assert_eq!(Winner::Local.resolve(), Resolve::KeepLocal);
    assert_eq!(Winner::Service.resolve(), Resolve::KeepServer);
}

fn side(time: u64, revision: Option<u64>) -> Side {
    Side {
        device: "example-device".into(),
        time: rfc3339(time),
        revision,
    }
}

fn report(action: Action, local: Option<Side>, server: Option<Side>) -> SyncData {
    SyncData {
        game: "3ds-00040000e0000100".into(),
        action,
        revision: None,
        server,
        local,
        backup: None,
        counts: Counts::default(),
        message: String::new(),
    }
}

#[test]
fn a_conflict_report_resolves_by_the_rule() {
    let conflict = |local, server| report(Action::Conflict, Some(local), Some(server));
    // Synced before (the local side has a revision): newest wins, ties to the service.
    assert_eq!(
        resolve_conflict(&conflict(side(T + 5, Some(3)), side(T, Some(4)))),
        Some(Resolve::KeepLocal)
    );
    assert_eq!(
        resolve_conflict(&conflict(side(T, Some(3)), side(T + 5, Some(4)))),
        Some(Resolve::KeepServer)
    );
    assert_eq!(
        resolve_conflict(&conflict(side(T, Some(3)), side(T, Some(4)))),
        Some(Resolve::KeepServer)
    );
    // First sync on this device (no record, so no revision): the service's copy, even when the
    // local one is newer.
    assert_eq!(
        resolve_conflict(&conflict(side(T + 9_999, None), side(T, Some(4)))),
        Some(Resolve::KeepServer)
    );
}

#[test]
fn anything_but_a_conflict_with_two_timed_sides_is_left_to_the_player() {
    let (l, s) = (side(T, Some(1)), side(T, Some(2)));
    for action in [
        Action::Noop,
        Action::Pulled,
        Action::Pushed,
        Action::Offline,
        Action::Held,
    ] {
        assert_eq!(
            resolve_conflict(&report(action, Some(l.clone()), Some(s.clone()))),
            None
        );
    }
    assert_eq!(
        resolve_conflict(&report(Action::Conflict, None, Some(s.clone()))),
        None
    );
    assert_eq!(
        resolve_conflict(&report(Action::Conflict, Some(l.clone()), None)),
        None
    );
    let mut bad = l.clone();
    bad.time = "yesterday".into();
    assert_eq!(
        resolve_conflict(&report(Action::Conflict, Some(bad), Some(s))),
        None
    );
}
