use save_relay::plan::{decide, Decision, Intent, ServerView};
use save_relay::scan::{FileEntry, SaveSet};
use save_relay::state::LastSynced;
use Decision::*;
use Intent::*;

const H1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn set(files: &[(&str, &str, u64)]) -> SaveSet {
    let files = files
        .iter()
        .map(|&(path, sha, mtime)| FileEntry {
            path: path.into(),
            size: 4,
            mtime,
            sha256: sha.into(),
        })
        .collect();
    SaveSet { files }
}

fn v1() -> SaveSet {
    set(&[("s/0.sav", H1, 100)])
}

fn v2() -> SaveSet {
    set(&[("s/0.sav", H2, 200)])
}

fn last(revision: u64, files: SaveSet) -> LastSynced {
    LastSynced {
        format: 1,
        game: "g".into(),
        revision,
        time: "2026-10-31T19:51:00Z".into(),
        saves_folder: None,
        entry: None,
        files: files.files,
    }
}

/// The entry name the server's revision `revision` holds in these tables.
fn entry_of(revision: u64) -> String {
    format!("entry-{revision}")
}

fn at(revision: u64, files: SaveSet) -> ServerView {
    ServerView::At {
        revision,
        entry: entry_of(revision),
        files,
    }
}

fn both(local: &SaveSet, last: Option<&LastSynced>, server: &ServerView) -> (Decision, Decision) {
    (
        decide(Launch, local, last, server),
        decide(Exit, local, last, server),
    )
}

#[test]
fn unreachable_is_offline_whatever_else() {
    let l = last(3, v1());
    assert_eq!(
        both(&v1(), Some(&l), &ServerView::Unreachable),
        (Offline, Offline)
    );
    assert_eq!(
        both(&SaveSet::default(), None, &ServerView::Unreachable),
        (Offline, Offline)
    );
}

#[test]
fn empty_server_and_no_local_saves_is_noop() {
    assert_eq!(
        both(&SaveSet::default(), None, &ServerView::Empty),
        (Noop, Noop)
    );
    let l = last(2, v1());
    assert_eq!(
        both(&SaveSet::default(), Some(&l), &ServerView::Empty),
        (Noop, Noop)
    );
}

#[test]
fn empty_server_with_local_saves_is_push() {
    assert_eq!(both(&v1(), None, &ServerView::Empty), (Push, Push));
    let l = last(2, v1());
    assert_eq!(both(&v1(), Some(&l), &ServerView::Empty), (Push, Push));
}

#[test]
fn never_synced_with_same_content_is_adopt_even_if_mtime_differs() {
    let local = set(&[("s/0.sav", H1, 999)]);
    assert_eq!(both(&local, None, &at(5, v1())), (Adopt, Adopt));
    assert_eq!(
        both(&SaveSet::default(), None, &at(5, SaveSet::default())),
        (Adopt, Adopt)
    );
}

#[test]
fn never_synced_with_no_local_saves_is_pull() {
    assert_eq!(both(&SaveSet::default(), None, &at(5, v1())), (Pull, Pull));
}

#[test]
fn never_synced_with_different_saves_is_conflict() {
    assert_eq!(both(&v2(), None, &at(5, v1())), (Conflict, Conflict));
}

#[test]
fn changed_saves_folder_uses_first_sync_decisions() {
    let mut previous = last(5, v1());
    previous.saves_folder = Some("/slot-a".into());
    let server = at(5, v1());
    // Empty newly selected slot pulls its matching server state, never the other folder's baseline.
    assert_eq!(
        save_relay::plan::decide_for_folder(
            Launch,
            &SaveSet::default(),
            Some(&previous),
            "/slot-b",
            &server
        ),
        Pull
    );
    // A different populated slot conflicts instead of being uploaded over this id.
    assert_eq!(
        save_relay::plan::decide_for_folder(Exit, &v2(), Some(&previous), "/slot-b", &server),
        Conflict
    );
    // An unchanged folder keeps the ordinary no-op result.
    assert_eq!(
        save_relay::plan::decide_for_folder(Launch, &v1(), Some(&previous), "/slot-a", &server),
        Noop
    );
}

#[test]
fn nothing_changed_is_noop() {
    let l = last(5, v1());
    let local = set(&[("s/0.sav", H1, 12345)]);
    assert_eq!(both(&local, Some(&l), &at(5, v1())), (Noop, Noop));
}

#[test]
fn only_local_changed_is_push() {
    let l = last(5, v1());
    assert_eq!(both(&v2(), Some(&l), &at(5, v1())), (Push, Push));
    let extra = set(&[("s/0.sav", H1, 100), ("s/1.sav", H2, 100)]);
    assert_eq!(both(&extra, Some(&l), &at(5, v1())), (Push, Push));
}

#[test]
fn empty_local_set_with_nonempty_server_is_pulled_on_launch_and_exit() {
    let l = last(5, v1());
    assert_eq!(
        both(&SaveSet::default(), Some(&l), &at(5, v1())),
        (Pull, Pull)
    );
    // Also protect saves if the server advanced while this folder was unavailable.
    assert_eq!(
        both(&SaveSet::default(), Some(&l), &at(6, v2())),
        (Pull, Pull)
    );
}

#[test]
fn only_server_changed_is_pull_at_launch_and_noop_at_exit() {
    let l = last(5, v1());
    assert_eq!(both(&v1(), Some(&l), &at(6, v2())), (Pull, Noop));
    assert_eq!(both(&v1(), Some(&l), &at(4, v2())), (Pull, Noop));
}

#[test]
fn both_changed_to_the_same_files_is_adopt() {
    let l = last(5, v1());
    assert_eq!(both(&v2(), Some(&l), &at(6, v2())), (Adopt, Adopt));
}

#[test]
fn both_changed_differently_is_conflict() {
    let l = last(5, v1());
    let other = set(&[("s/0.sav", H1, 100), ("s/1.sav", H1, 100)]);
    assert_eq!(both(&v2(), Some(&l), &at(6, other)), (Conflict, Conflict));
}

fn synced(revision: u64, entry: &str, files: SaveSet) -> LastSynced {
    LastSynced {
        entry: Some(entry.into()),
        ..last(revision, files)
    }
}

#[test]
fn another_entry_under_the_same_revision_number_is_not_taken_unasked() {
    // #852: each cloud counts on its own, so two revisions 2 are two different saves.
    let l = synced(2, "mine", v1());
    assert_eq!(both(&v1(), Some(&l), &at(2, v2())), (Conflict, Noop));
    assert_eq!(both(&v2(), Some(&l), &at(2, v2())), (Adopt, Adopt));
    let edited = set(&[("s/0.sav", H1, 100), ("s/1.sav", H2, 1)]);
    assert_eq!(both(&edited, Some(&l), &at(2, v2())), (Conflict, Conflict));
    assert_eq!(
        both(&SaveSet::default(), Some(&l), &at(2, v2())),
        (Pull, Pull)
    );
}

#[test]
fn the_same_entry_under_a_new_revision_number_is_not_a_server_change() {
    // A two-cloud merge renumbers an entry this machine already has (#852).
    let l = synced(2, &entry_of(3), v1());
    assert_eq!(both(&v1(), Some(&l), &at(3, v1())), (Adopt, Adopt));
    assert_eq!(both(&v2(), Some(&l), &at(3, v1())), (Push, Push));
    let l = synced(2, &entry_of(2), v1());
    assert_eq!(both(&v1(), Some(&l), &at(2, v1())), (Noop, Noop));
}

#[test]
fn a_newer_entry_is_still_pulled_and_an_old_record_compares_revisions() {
    let l = synced(2, "mine", v1());
    assert_eq!(both(&v1(), Some(&l), &at(3, v2())), (Pull, Noop));
    let old = last(2, v1());
    assert_eq!(both(&v1(), Some(&old), &at(2, v2())), (Noop, Noop));
}

#[test]
fn another_entry_under_a_lower_revision_number_is_not_taken_unasked() {
    // #852: the cloud that answers is behind (the other one is down), or it forked earlier.
    let l = synced(3, "mine", v1());
    assert_eq!(both(&v1(), Some(&l), &at(2, v2())), (Conflict, Noop));
    assert_eq!(both(&v1(), Some(&l), &at(1, v2())), (Conflict, Noop));
    // The same files under another entry are no question.
    assert_eq!(both(&v1(), Some(&l), &at(2, v1())), (Pull, Noop));
    // An old record without an entry behaves as before.
    let old = last(3, v1());
    assert_eq!(both(&v1(), Some(&old), &at(2, v2())), (Pull, Noop));
}
