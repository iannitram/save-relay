//! Push to both clouds, pull from either (X7): the engine runs on the primary (the secondary when
//! the primary cannot be reached) and the two clouds are reconciled around it. Invented saves only.
#[path = "support/mirror_machine.rs"]
mod mirror_machine;
use mirror_machine::{history_of, layout, state_of, Machine, GAME, START};
use save_relay::api::Action;
use save_relay::layout::Layout;
use save_relay::mirror::run::{
    pull_mirrored, push_mirrored, retry_each_pending, retry_pending, Ctx, Pair,
};
use save_relay::mirror::Which::{Primary, Secondary};
use save_relay::pending::{ChoiceKind, ANSWER_WAIT_SECS};
use save_relay::remote::{MemoryRemote, Remote};
use save_relay::sync::Resolve;
use save_relay::wrap::Engine as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "save-relay-run-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn ctx<'a>(m: &'a Machine, lay: &'a Layout, scratch: &'a Path) -> Ctx<'a> {
    Ctx {
        layout: lay,
        device: m.device,
        now: m.tick(),
        game: &m.game,
        store: &m.store,
        scratch,
    }
}

fn pair<'a>(a: &'a MemoryRemote, b: &'a MemoryRemote) -> Pair<'a> {
    Pair {
        primary: a,
        secondary: b,
    }
}

#[test]
fn a_push_lands_on_both_clouds_with_the_same_state() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    let out = push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.served_by, Primary);
    assert!(out.pending.is_empty() && one.store.mirror_pending().unwrap().is_empty());
    assert_eq!(state_of(&a), state_of(&b));
    assert_eq!(history_of(&a), history_of(&b));
}

#[test]
fn a_secondary_that_is_down_is_remembered_and_caught_up_later() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    b.set_reachable(false);
    let out = push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(one.store.mirror_pending().unwrap(), vec![GAME.to_string()]);
    b.set_reachable(true);
    let retried = retry_each_pending(&pair(&a, &b), &ctx(&one, &lay, &s)).unwrap();
    assert_eq!(retried.done.len(), 1);
    assert!(retried.failed.is_empty());
    assert!(one.store.mirror_pending().unwrap().is_empty());
    assert_eq!(state_of(&b), state_of(&a));
    let v = save_relay::mirror::tree::verify_tree(&a, &b, "save-relay").unwrap();
    assert!(v.ok(), "byte for byte, cards and marks included: {v:?}");
}

#[test]
fn a_primary_that_is_down_lets_the_push_land_on_the_secondary() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    a.set_reachable(false);
    let out = push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(
        (out.report.sync.action, out.served_by),
        (Action::Pushed, Secondary)
    );
    assert!(state_of(&b).is_some());
    assert_eq!(one.store.mirror_pending().unwrap(), vec![GAME.to_string()]);
    a.set_reachable(true);
    retry_pending(&pair(&a, &b), &ctx(&one, &lay, &s)).unwrap();
    assert_eq!(state_of(&a), state_of(&b));
}

#[test]
fn both_clouds_down_defers_the_push_and_writes_nothing() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    a.set_reachable(false);
    b.set_reachable(false);
    let out = push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(out.report.sync.action, Action::Deferred);
    assert!(a.file_paths().is_empty() && b.file_paths().is_empty());
}

#[test]
fn a_pull_comes_from_the_secondary_when_the_primary_is_down() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    one.write("first");
    push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    a.set_reachable(false);
    let out = pull_mirrored(&pair(&a, &b), &ctx(&two, &lay, &s), None, false).unwrap();
    assert_eq!(
        (out.report.sync.action, out.served_by),
        (Action::Pulled, Secondary)
    );
    assert_eq!(out.pending, vec![Primary]);
    assert_eq!(two.store.mirror_pending().unwrap(), vec![GAME.to_string()]);
    assert_eq!(two.saves(), "first");

    b.set_reachable(false);
    let one_offline = pull_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(one_offline.report.sync.action, Action::Offline);
    assert!(one_offline.pending.is_empty());
    assert!(one.store.mirror_pending().unwrap().is_empty());
}

#[test]
fn a_secondary_mark_from_another_device_holds_a_pull_after_primary_recovers() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    one.write("first");
    push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    let mark = save_relay::presence::Mark {
        format: save_relay::presence::FORMAT,
        device: "device-one".into(),
        since: save_relay::stamp::rfc3339(one.tick()),
        revision_read: Some(1),
    };
    b.put(
        &lay.playing_path(GAME),
        mark.to_json().as_bytes(),
        &save_relay::remote::Precondition::Absent,
    )
    .unwrap();

    let out = pull_mirrored(&pair(&a, &b), &ctx(&two, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Held);
    assert_eq!(
        save_relay::presence::Mark::from_json(
            std::str::from_utf8(&a.read(&lay.playing_path(GAME)).unwrap()).unwrap()
        )
        .unwrap(),
        mark
    );
}

#[test]
fn the_open_elsewhere_mark_is_on_both_clouds_after_a_pull_and_off_both_after_the_push() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    one.write("first");
    push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    pull_mirrored(&pair(&a, &b), &ctx(&two, &lay, &s), None, false).unwrap();
    let mark = lay.playing_path(GAME);
    assert!(
        a.read(&mark).is_some() && b.read(&mark).is_some(),
        "{:?} {:?}",
        a.file_paths(),
        b.file_paths()
    );
    push_mirrored(&pair(&a, &b), &ctx(&two, &lay, &s), None).unwrap();
    assert!(a.read(&mark).is_none() && b.read(&mark).is_none());
}

#[test]
fn clouds_that_diverged_while_apart_settle_on_the_newer_save_and_the_pull_gets_it() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    one.write("from-one");
    one.push_to(&a);
    two.write("from-two");
    two.clock.set(two.clock.get() + 3_600);
    two.push_to(&b);
    let out = pull_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Pulled);
    assert_eq!(one.saves(), "from-two");
    assert_eq!(state_of(&a), state_of(&b));
    assert_eq!(history_of(&a).len(), 2);
    assert_eq!(history_of(&b).len(), 2);
}

#[test]
fn a_pull_that_uploads_play_not_yet_synced_brings_the_other_cloud_level() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();

    one.write("played offline");
    let out = pull_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert!(out.pending.is_empty() && one.store.mirror_pending().unwrap().is_empty());
    assert_eq!(state_of(&a), state_of(&b), "both clouds hold the upload");
    assert_eq!(history_of(&a), history_of(&b));

    // With the primary gone, the second cloud must not hand back the older save.
    a.set_reachable(false);
    let out = pull_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(
        (out.report.sync.action, out.served_by),
        (Action::Noop, Secondary)
    );
    assert_eq!(one.saves(), "played offline");
}

#[test]
fn a_pull_that_uploads_while_the_other_cloud_is_down_records_it_as_behind() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one.write("first");
    push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();

    one.write("played offline");
    b.set_reachable(false);
    let out = pull_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.pending, vec![Secondary]);
    assert_eq!(one.store.mirror_pending().unwrap(), vec![GAME.to_string()]);
}

/// #852: each cloud counts revisions on its own, so two machines that each reach only one cloud
/// both make revision 2. Without the entry name the first machine took the other's save for its
/// own, pulled nothing and pushed over it.
#[test]
fn the_same_revision_number_from_another_cloud_is_a_conflict_not_a_save_already_synced() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    let p = pair(&a, &b);
    one.write("base");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    pull_mirrored(&p, &ctx(&two, &lay, &s), None, true).unwrap();
    b.set_reachable(false);
    one.write("from-one");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    a.set_reachable(false);
    b.set_reachable(true);
    two.write("from-two");
    push_mirrored(&p, &ctx(&two, &lay, &s), None).unwrap();
    let theirs = state_of(&b).unwrap();
    assert_eq!(theirs.revision, 2);

    let out = pull_mirrored(&p, &ctx(&one, &lay, &s), None, true).unwrap();
    assert_eq!(out.report.sync.action, Action::Conflict);
    assert_eq!(one.saves(), "from-one");
    one.write("from-one, more");
    let out = push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(out.report.sync.action, Action::Conflict);
    assert_eq!(state_of(&b).unwrap(), theirs);
}

/// `wrap`'s engine on two clouds, as `cli` builds it: every call gets the machine's next time.
struct Wrapped<'a> {
    pair: Pair<'a>,
    machine: &'a Machine,
    layout: &'a Layout,
    scratch: &'a Path,
}

impl save_relay::wrap::Engine for Wrapped<'_> {
    fn game(&self) -> &str {
        GAME
    }
    fn pull(
        &self,
        resolve: Option<Resolve>,
        anyway: bool,
    ) -> Result<save_relay::api::SyncReport, save_relay::Error> {
        let ctx = ctx(self.machine, self.layout, self.scratch);
        Ok(pull_mirrored(&self.pair, &ctx, resolve, anyway)?.report)
    }
    fn push(
        &self,
        resolve: Option<Resolve>,
    ) -> Result<save_relay::api::SyncReport, save_relay::Error> {
        let ctx = ctx(self.machine, self.layout, self.scratch);
        Ok(push_mirrored(&self.pair, &ctx, resolve)?.report)
    }
}

static WRAP_CLOCK: AtomicU64 = AtomicU64::new(START);

fn wrap_clock() -> u64 {
    WRAP_CLOCK.load(Ordering::SeqCst)
}

const CHILD_GATE: &str = "SAVE_RELAY_MIRROR_RUN_TEST_CHILD";

/// The game `wrap` runs below: this test binary again, changing no save. Ignored, and gated by
/// a variable only that test sets, so `cargo test -- --ignored` does nothing here.
#[test]
#[ignore = "run as a child process by the wrap test in this file"]
fn child_changes_no_save() {
    if std::env::var_os(CHILD_GATE).is_some() {
        std::process::exit(0);
    }
}

/// #852 under `wrap`: the other cloud's revision 2 is a conflict at launch and nothing to do at
/// exit. With no answer, and a game that changed no save, the choice is still there afterwards,
/// and a late keep-server takes the other device's save.
#[test]
fn a_wrapped_game_leaves_the_other_clouds_conflict_pending_when_nobody_answers() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    let p = pair(&a, &b);
    one.write("base");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    pull_mirrored(&p, &ctx(&two, &lay, &s), None, true).unwrap();
    b.set_reachable(false);
    one.write("from-one");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    a.set_reachable(false);
    b.set_reachable(true);
    two.write("from-two");
    push_mirrored(&p, &ctx(&two, &lay, &s), None).unwrap();
    let theirs = state_of(&b).unwrap();

    std::env::set_var(CHILD_GATE, "1");
    let game = vec![
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        "--exact".into(),
        "child_changes_no_save".into(),
        "--ignored".into(),
    ];
    let engine = Wrapped {
        pair: pair(&a, &b),
        machine: &one,
        layout: &lay,
        scratch: &s,
    };
    let code = save_relay::wrap::run(&engine, &one.store, &game, wrap_clock, &|secs| {
        WRAP_CLOCK.fetch_add(secs, Ordering::SeqCst);
    });
    assert_eq!(code, 0);
    assert!(wrap_clock() - START >= ANSWER_WAIT_SECS, "the wait ran out");
    assert_eq!(one.saves(), "from-one");
    assert_eq!(state_of(&b).unwrap(), theirs);
    let choice = one
        .store
        .load_pending(GAME)
        .unwrap()
        .expect("the conflict nobody answered is still pending");
    assert_eq!(choice.kind, ChoiceKind::Conflict);
    assert_eq!(choice.answer, None);
    assert_eq!(choice.server.unwrap().device, "device-two");

    let out = engine.pull(Some(Resolve::KeepServer), false).unwrap();
    assert_eq!(out.sync.action, Action::Pulled);
    assert_eq!(one.saves(), "from-two");
}

/// #852: with the primary down, a secondary that never got this machine's last push answers with
/// an older revision. That save is not pulled over the newer one unasked, and once both clouds
/// are back the newer save is the one they agree on.
#[test]
fn a_cloud_that_is_behind_does_not_replace_the_newer_synced_save_unasked() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    let p = pair(&a, &b);
    one.write("base");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    b.set_reachable(false);
    one.write("newer");
    push_mirrored(&p, &ctx(&one, &lay, &s), None).unwrap();
    let newer = state_of(&a).unwrap();
    assert_eq!(newer.revision, 2);
    a.set_reachable(false);
    b.set_reachable(true);
    assert_eq!(state_of(&b).unwrap().revision, 1);

    let out = pull_mirrored(&p, &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Conflict);
    assert_eq!(one.saves(), "newer");

    a.set_reachable(true);
    let out = pull_mirrored(&p, &ctx(&one, &lay, &s), None, false).unwrap();
    assert_eq!(out.report.sync.action, Action::Noop);
    assert_eq!(one.saves(), "newer");
    assert_eq!(state_of(&a), Some(newer));
    assert_eq!(state_of(&a), state_of(&b));
}

/// #852: a merge gives the entry a machine already has a new revision number, on both clouds.
/// That is not a server change: the machine's next edit is a plain push.
#[test]
fn a_merge_that_keeps_this_machines_entry_raises_no_conflict() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, two, lay, s) = (
        Machine::new("device-one"),
        Machine::new("device-two"),
        layout(),
        scratch(),
    );
    two.write("older");
    two.push_to(&b);
    one.clock.set(two.clock.get() + 3_600);
    one.write("newer");
    one.push_to(&a);
    let report = save_relay::mirror::reconcile::reconcile_game(&a, &b, &lay, GAME, &s).unwrap();
    assert!(report.kept_loser.is_some());
    assert_eq!(state_of(&a).unwrap().revision, 2);

    one.write("newest");
    let out = push_mirrored(&pair(&a, &b), &ctx(&one, &lay, &s), None).unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(state_of(&a), state_of(&b));
}

/// Two games pending on `one`: "another", whose state on the primary does not parse, recorded
/// before the good game, which the secondary missed.
fn one_bad_and_one_good_pending(a: &MemoryRemote, b: &MemoryRemote, one: &Machine, s: &Path) {
    let lay = layout();
    one.write("first");
    b.set_reachable(false);
    push_mirrored(&pair(a, b), &ctx(one, &lay, s), None).unwrap();
    b.set_reachable(true);
    save_relay::remote::ensure_dir(a, &lay.game_dir("another")).unwrap();
    a.put(
        &lay.state_path("another"),
        b"not json",
        &save_relay::remote::Precondition::Absent,
    )
    .unwrap();
    // "another" sorts, and is recorded, before the good game.
    one.store.clear_mirror_pending(GAME).unwrap();
    one.store.mark_mirror_pending("another").unwrap();
    one.store.mark_mirror_pending(GAME).unwrap();
}

/// #861: a game that cannot be reconciled does not keep the others behind.
#[test]
fn retry_each_pending_catches_up_the_other_games_when_one_fails() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one_bad_and_one_good_pending(&a, &b, &one, &s);

    let retried = retry_each_pending(&pair(&a, &b), &ctx(&one, &lay, &s)).unwrap();

    // The good game's report is handed back, so its caller can finish it; the bad one is named.
    assert_eq!(retried.done.len(), 1);
    assert_eq!(retried.done[0].game, GAME);
    assert_eq!(retried.failed.len(), 1);
    let (game, error) = &retried.failed[0];
    assert_eq!(game, "another");
    assert!(
        matches!(error, save_relay::Error::StateInvalid(_)),
        "{error}"
    );
    assert_eq!(
        one.store.mirror_pending().unwrap(),
        vec!["another".to_string()]
    );
    assert_eq!(state_of(&a), state_of(&b));
}

/// #861: the plain form tries every game too, and answers with the failure.
#[test]
fn retry_pending_catches_up_the_other_games_before_it_reports_the_failure() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let (one, lay, s) = (Machine::new("device-one"), layout(), scratch());
    one_bad_and_one_good_pending(&a, &b, &one, &s);

    let error = retry_pending(&pair(&a, &b), &ctx(&one, &lay, &s)).unwrap_err();

    assert!(
        matches!(error, save_relay::Error::StateInvalid(_)),
        "{error}"
    );
    assert_eq!(
        one.store.mirror_pending().unwrap(),
        vec!["another".to_string()]
    );
    assert_eq!(state_of(&a), state_of(&b));
}
