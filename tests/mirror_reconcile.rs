//! Bringing one game's two clouds back together (X6, #777): seed, fast-forward, diverged (newest
//! wins, the loser kept in history on both), a cloud that cannot be reached, WebDAV `rev/<n>`
//! markers, and Drive claim evidence. Invented saves only.
#[path = "support/mirror_machine.rs"]
mod mirror_machine;
use mirror_machine::{history_of, layout, state_of, Machine, GAME};
use save_relay::local::DriveClaimEvidence;
use save_relay::mirror::reconcile::{reconcile_game, reconcile_game_with_store, MirrorReport};
use save_relay::mirror::Verdict;
use save_relay::mirror::Which::{Primary, Secondary};
use save_relay::remote::{ensure_dir, MemoryRemote, Precondition, Remote, RemoteEntry};
use save_relay::{Error, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "save-relay-reconcile-{}-{}",
            std::process::id(),
            NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every file under the game's folder is byte for byte the same on both clouds, state.json included.
fn assert_same_bytes(a: &dyn Remote, b: &dyn Remote) {
    let v = save_relay::mirror::tree::verify_tree(a, b, "save-relay").unwrap();
    assert!(v.ok(), "{v:?}");
}

fn run(a: &dyn Remote, b: &dyn Remote) -> Result<MirrorReport> {
    let s = Scratch::new();
    reconcile_game(a, b, &layout(), GAME, s.path())
}

/// A WebDAV-like remote (`needs_rev_marker() == true`) with optional failure injection on
/// `state.json` puts.
struct MarkedRemote {
    inner: MemoryRemote,
    rev_marker: bool,
    fail_state_put: Option<Error>,
    set_aside_before_state_put: Option<(u64, String)>,
    /// The link drops at the `state.json` put and stays down until `set_reachable(true)`.
    drop_at_state_put: bool,
}

impl MarkedRemote {
    fn webdav() -> Self {
        Self {
            inner: MemoryRemote::new(),
            rev_marker: true,
            fail_state_put: None,
            set_aside_before_state_put: None,
            drop_at_state_put: false,
        }
    }

    fn drive_missing_claim(error: Error) -> Self {
        Self {
            inner: MemoryRemote::new(),
            rev_marker: false,
            fail_state_put: Some(error),
            set_aside_before_state_put: None,
            drop_at_state_put: false,
        }
    }
}

impl Remote for MarkedRemote {
    fn list(&self, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.inner.list(dir)
    }

    fn get(&self, path: &str) -> Result<(Vec<u8>, String)> {
        self.inner.get(path)
    }

    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> Result<String> {
        if path == layout().state_path(GAME) {
            if let Some((rev, entry)) = &self.set_aside_before_state_put {
                ensure_dir(&self.inner, &layout().set_aside_dir(GAME))?;
                self.inner.move_to(
                    &layout().entry_dir(GAME, entry),
                    &layout().set_aside_path(GAME, *rev, entry),
                )?;
            }
            if let Some(error) = &self.fail_state_put {
                return Err(error.clone());
            }
            if self.drop_at_state_put {
                self.inner.set_reachable(false);
            }
        }
        self.inner.put(path, bytes, pre)
    }

    fn mkcol(&self, dir: &str) -> Result<()> {
        self.inner.mkcol(dir)
    }

    fn copy(&self, from: &str, to: &str) -> Result<()> {
        self.inner.copy(from, to)
    }

    fn move_to(&self, from: &str, to: &str) -> Result<()> {
        self.inner.move_to(from, to)
    }

    fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path)
    }

    fn needs_rev_marker(&self) -> bool {
        self.rev_marker
    }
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
    assert!(matches!(error, Error::Unreachable(_)), "{error:?}");
    assert_eq!(a.file_paths(), before);
}

#[test]
fn webdav_remotes_claim_rev_markers_on_seed_fast_forward_and_diverged_keeping_raw_state_bytes() {
    let (a, b) = (MarkedRemote::webdav(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&b);
    let rev1_entry = state_of(&b).unwrap().entry;

    // Custom whitespace on the ahead cloud's state.json must survive Seed byte-for-byte (X6).
    let (mut raw_rev1, _) = b.get(&layout().state_path(GAME)).unwrap();
    raw_rev1.extend_from_slice(b"\n\n");
    b.put(&layout().state_path(GAME), &raw_rev1, &Precondition::Any)
        .unwrap();

    let seeded = run(&a, &b).unwrap();
    assert_eq!(
        seeded.verdict,
        Verdict::Seed {
            from: Secondary,
            to: Primary
        }
    );
    assert_eq!(
        a.get(&layout().rev_path(GAME, "1")).unwrap().0,
        rev1_entry.as_bytes()
    );
    assert_eq!(a.get(&layout().state_path(GAME)).unwrap().0, raw_rev1);

    // FastForward from secondary to WebDAV primary claims rev/2 and preserves raw bytes.
    one.write("second");
    one.push_to(&b);
    let rev2_entry = state_of(&b).unwrap().entry;
    let (mut raw_rev2, _) = b.get(&layout().state_path(GAME)).unwrap();
    raw_rev2.push(b'\n');
    b.put(&layout().state_path(GAME), &raw_rev2, &Precondition::Any)
        .unwrap();

    let ff = run(&a, &b).unwrap();
    assert_eq!(
        ff.verdict,
        Verdict::FastForward {
            from: Secondary,
            to: Primary
        }
    );
    assert_eq!(
        a.get(&layout().rev_path(GAME, "2")).unwrap().0,
        rev2_entry.as_bytes()
    );
    assert_eq!(a.get(&layout().state_path(GAME)).unwrap().0, raw_rev2);

    // Diverged: primary and secondary each advance on their own; merged revision 4 claims rev/4
    // on the WebDAV primary (and not on the non-WebDAV secondary).
    let two = Machine::new("device-two");
    two.clock.set(one.clock.get() + 600);
    save_relay::sync::pull(&two.session(&a), &two.game, &two.store, None, false).unwrap();
    two.write("from-primary");
    assert_eq!(two.push_to(&a), save_relay::api::Action::Pushed); // rev 3 on WebDAV primary

    one.clock.set(two.clock.get() + 3_600);
    one.write("from-secondary");
    assert_eq!(one.push_to(&b), save_relay::api::Action::Pushed); // rev 3 on non-WebDAV secondary, newer timestamp
    let winner_entry = state_of(&b).unwrap().entry;

    let div = run(&a, &b).unwrap();
    assert_eq!(div.verdict, Verdict::Diverged { winner: Secondary });
    assert_eq!(state_of(&a).unwrap().revision, 4);
    assert_eq!(state_of(&b).unwrap().revision, 4);
    assert_eq!(
        a.get(&layout().rev_path(GAME, "4")).unwrap().0,
        winner_entry.as_bytes()
    );
    assert!(b.get(&layout().rev_path(GAME, "4")).is_err());
}

#[test]
fn conflicting_rev_marker_returns_changed_without_overwriting_state_or_deleting_history() {
    let (a, b) = (MarkedRemote::webdav(), MemoryRemote::new());
    let one = Machine::new("device-one");
    one.write("v1");
    one.push_to(&a);
    run(&a, &b).unwrap();
    let v1_state = a.get(&layout().state_path(GAME)).unwrap().0;

    // Secondary advances to rev 2, while another writer already claimed rev/2 on WebDAV primary.
    one.write("v2");
    one.push_to(&b);
    let v2_entry = state_of(&b).unwrap().entry;
    a.put(
        &layout().rev_path(GAME, "2"),
        b"20261101T195100Z-other",
        &Precondition::Absent,
    )
    .unwrap();

    let err = run(&a, &b).unwrap_err();
    assert_eq!(err, Error::Changed);
    assert_eq!(a.get(&layout().state_path(GAME)).unwrap().0, v1_state);
    assert_eq!(
        a.get(&layout().rev_path(GAME, "2")).unwrap().0,
        b"20261101T195100Z-other"
    );
    assert!(
        history_of(&a).contains(&v2_entry),
        "copied history entry must not be deleted on Changed"
    );
}

#[test]
fn failed_state_put_releases_own_rev_claim_keeps_history_and_success_restores_set_aside_entry() {
    let mut a = MarkedRemote::webdav();
    let b = MemoryRemote::new();
    let one = Machine::new("device-one");
    one.write("v1");
    one.push_to(&b);
    let v1_entry = state_of(&b).unwrap().entry;

    a.fail_state_put = Some(Error::Changed);
    let err = run(&a, &b).unwrap_err();
    assert_eq!(err, Error::Changed);
    assert!(
        a.get(&layout().rev_path(GAME, "1")).is_err(),
        "reconcile must release its own rev/1 claim when state.json put fails"
    );
    assert!(
        history_of(&a).contains(&v1_entry),
        "copied entry stays as harmless history"
    );

    // If repair moved the entry to set-aside right before state.json put succeeded, reconcile
    // restores it back into history/.
    a.fail_state_put = None;
    a.set_aside_before_state_put = Some((1, v1_entry.clone()));
    let report = run(&a, &b).unwrap();
    assert_eq!(
        report.verdict,
        Verdict::Seed {
            from: Secondary,
            to: Primary
        }
    );
    assert!(history_of(&a).contains(&v1_entry));
    assert!(a.get(&layout().set_aside_path(GAME, 1, &v1_entry)).is_err());
}

#[test]
fn missing_drive_claim_records_drive_claim_evidence_when_store_is_passed() {
    let primary = MemoryRemote::new();
    let one = Machine::new("device-one");
    one.write("v1");
    one.push_to(&primary);

    let secondary = MarkedRemote::drive_missing_claim(Error::MissingDriveClaim {
        path: layout().state_path(GAME),
        file_id: "drive-file-42".into(),
        version: 7,
        claim: "claim-abc".into(),
    });
    let s = Scratch::new();
    let err = reconcile_game_with_store(
        &primary,
        &secondary,
        &layout(),
        GAME,
        s.path(),
        Some(&one.store),
    )
    .unwrap_err();
    assert!(matches!(err, Error::MissingDriveClaim { .. }), "{err:?}");
    assert_eq!(
        one.store.load_drive_claim_evidence(GAME).unwrap(),
        Some(DriveClaimEvidence {
            format: save_relay::local::FORMAT,
            state_path: layout().state_path(GAME),
            file_id: "drive-file-42".into(),
            version: 7,
            claim: "claim-abc".into(),
        })
    );
}

/// A merge of two diverged clouds whose link to the primary drops after the revision is claimed
/// there and before `state.json` is written: the claim stays. `winner_on_primary` says whose save
/// is the newer one; the primary is at revision 1 and the secondary at `secondary_revision`.
fn interrupted_merge(
    winner_on_primary: bool,
    secondary_revision: u64,
) -> (MarkedRemote, MemoryRemote) {
    let (mut a, b) = (MarkedRemote::webdav(), MemoryRemote::new());
    let (one, two) = (Machine::new("device-one"), Machine::new("device-two"));
    let newer = if winner_on_primary { &one } else { &two };
    newer.clock.set(newer.clock.get() + 86_400);
    one.write("from-one");
    one.push_to(&a);
    for revision in 1..=secondary_revision {
        two.write(&format!("from-two {revision}"));
        two.push_to(&b);
    }
    a.drop_at_state_put = true;
    assert!(matches!(run(&a, &b), Err(Error::Unreachable(_))));
    a.drop_at_state_put = false;
    a.inner.set_reachable(true);
    let claim = layout().rev_path(GAME, &(secondary_revision.max(1) + 1).to_string());
    assert!(a.get(&claim).is_ok(), "the claim is stranded");
    (a, b)
}

/// #856: the stranded claim of a merge names the winner's existing entry, which may be the very
/// entry `state.json` names. `repair` releases that claim and leaves the entry where it is.
#[test]
fn repair_after_an_interrupted_merge_keeps_the_current_entry_pullable() {
    for (winner_on_primary, secondary_revision) in [(true, 1), (false, 1), (true, 2)] {
        let case = format!("{winner_on_primary} {secondary_revision}");
        let (a, b) = interrupted_merge(winner_on_primary, secondary_revision);
        let current = state_of(&a).unwrap().entry;
        let fresh = Machine::new("device-three");

        let report = save_relay::sync::repair(&fresh.session(&a), GAME, true).unwrap();

        assert_eq!(report.markers.len(), 1, "{case}");
        let expected = if winner_on_primary {
            "released"
        } else {
            // The claim names the other cloud's save, a copy here: set aside as before.
            "set_aside"
        };
        assert_eq!(report.markers[0].status, expected, "{case}");
        assert!(history_of(&a).contains(&current), "{case}");
        let pulled =
            save_relay::sync::pull(&fresh.session(&a), &fresh.game, &fresh.store, None, false)
                .unwrap();
        assert_eq!(
            pulled.sync.action,
            save_relay::api::Action::Pulled,
            "{case}"
        );
        assert_eq!(fresh.saves(), "from-one", "{case}");
        // The merge can then finish.
        run(&a, &b).unwrap();
        assert_eq!(state_of(&a), state_of(&b), "{case}");
    }
}

/// #857: the link to the second cloud drops after the merged state reached the first. The next run
/// finishes the merge, whichever save won and whether or not that cloud had claimed the revision.
#[test]
fn a_merge_written_to_one_cloud_only_is_finished_by_the_next_run() {
    for (winner_on_primary, rev_marker) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let case = format!("{winner_on_primary} {rev_marker}");
        let a = MemoryRemote::new();
        let mut b = MarkedRemote::webdav();
        b.rev_marker = rev_marker;
        let (one, two) = (Machine::new("device-one"), Machine::new("device-two"));
        let newer = if winner_on_primary { &one } else { &two };
        newer.clock.set(newer.clock.get() + 86_400);
        one.write("from-one 1");
        one.push_to(&a);
        one.write("from-one 2");
        one.push_to(&a);
        two.write("from-two");
        two.push_to(&b);

        b.drop_at_state_put = true;
        assert!(matches!(run(&a, &b), Err(Error::Unreachable(_))), "{case}");
        b.drop_at_state_put = false;
        b.inner.set_reachable(true);
        let (merged, behind) = (state_of(&a).unwrap(), state_of(&b).unwrap());
        assert_eq!((merged.revision, behind.revision), (3, 1), "{case}");

        let report = run(&a, &b).unwrap();

        assert_eq!(report.state_written, vec![Secondary], "{case}");
        assert_eq!(state_of(&a), Some(merged), "{case}");
        assert_eq!(state_of(&b), state_of(&a), "{case}");
        assert_eq!(run(&a, &b).unwrap().verdict, Verdict::InSync, "{case}");
    }
}

/// #857: a run that goes ahead under a claim it found did not create it. When its state write is
/// refused (another run of the same merge may have published first) the claim stays, so no third
/// writer can claim that revision. `repair`, or the next run, deals with a claim left behind.
#[test]
fn a_claim_found_by_the_next_run_survives_a_refused_state_write() {
    let (mut a, b) = interrupted_merge(true, 1);
    let claim = layout().rev_path(GAME, "2");
    let named = a.get(&claim).unwrap().0;
    let before = a.get(&layout().state_path(GAME)).unwrap().0;

    a.fail_state_put = Some(Error::Changed);
    assert_eq!(run(&a, &b).unwrap_err(), Error::Changed);

    assert_eq!(a.get(&claim).unwrap().0, named, "the claim is kept");
    assert_eq!(
        a.put(&claim, b"20261101T195100Z-other", &Precondition::Absent),
        Err(Error::Changed),
        "no other writer can claim the revision"
    );
    assert_eq!(a.get(&layout().state_path(GAME)).unwrap().0, before);

    // The next run goes ahead under the same claim and finishes the merge.
    a.fail_state_put = None;
    run(&a, &b).unwrap();
    assert_eq!(state_of(&a), state_of(&b));
    assert_eq!(state_of(&a).unwrap().revision, 2);
    assert_eq!(a.get(&claim).unwrap().0, named);
}
