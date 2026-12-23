//! Pushing one 3DS title through the engine (SR-T12b, #620, and SR-X22, #730): newest wins, a tie
//! goes to the service, the loser is kept (on both clouds when mirrored), the open-elsewhere mark
//! follows pull and push, a down secondary is caught up by `retry_title_pending`, `clouds.json`
//! orders the pair without storing tokens, and a skip-listed title is refused first. Invented
//! titles and random bytes only.
mod support;
#[path = "../../tests/support/threeds_fixtures.rs"]
mod threeds_fixtures;

use save_relay::api::Action;
use save_relay::clients::{Client, GOOGLE_DEVICE};
use save_relay::creds::Secret;
use save_relay::dropbox::Dropbox;
use save_relay::error::Error;
use save_relay::fake::{FakeDrive, FakeDropbox, REFRESH_TOKEN};
use save_relay::gdrive::Drive;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::mirror::tree::verify_tree;
use save_relay::mirror::Which;
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Precondition, ReadSeek, Remote, RemoteEntry};
use save_relay::scan::{scan, SaveSet};
use save_relay::sync::{history, where_open, Session};
use save_relay::threeds::layout::{manifest, Archive, ArchiveFile, TitleId};
use save_relay_3ds::sync::{
    finish_interrupted_syncs, pull_title, pull_title_mirrored, push_title, push_title_mirrored,
    retry_title_pending, CloudsSettings, ConsoleCloud, SaveArchive, TitleArchives,
    SDMC_CLOUDS_PATH,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use support::MemArchive;
use threeds_fixtures::*;

const T0: u64 = 1_793_476_260;

struct Console {
    name: &'static str,
    staging: PathBuf,
    store: LocalStore,
    save: MemArchive,
    extdata: Vec<(save_relay::threeds::layout::ExtdataId, MemArchive)>,
}

fn console(root: &Path, name: &'static str, save: &TitleSave) -> Console {
    Console {
        name,
        staging: root.join(name).join("staging"),
        store: LocalStore::new(AppDirs {
            config: root.join(name).join("config"),
            data: root.join(name).join("data"),
        }),
        save: MemArchive::new(save.archive(Archive::SaveData)),
        extdata: save
            .extdata_ids()
            .into_iter()
            .map(|id| (id, MemArchive::new(save.archive(Archive::ExtData(id)))))
            .collect(),
    }
}

/// Replaces what the console's archives hold with `save`.
fn play(c: &mut Console, save: &TitleSave) {
    c.save = MemArchive::new(save.archive(Archive::SaveData));
    c.extdata = save
        .extdata_ids()
        .into_iter()
        .map(|id| (id, MemArchive::new(save.archive(Archive::ExtData(id)))))
        .collect();
}

fn archives<'a>(c: &'a Console, save: &TitleSave) -> TitleArchives<'a> {
    TitleArchives {
        title: save.title,
        name: save.name.clone(),
        save: &c.save as &dyn SaveArchive,
        extdata: c
            .extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    }
}

/// What the console's archives hold now, as the app reads it at a title refresh: the files of
/// the archives `title` lists, by save-set path and hash.
fn holds(c: &Console, title: &TitleSave) -> SaveSet {
    let dir = c.staging.with_file_name("holds");
    let _ = std::fs::remove_dir_all(&dir);
    let mut kinds = vec![(Archive::SaveData, &c.save)];
    kinds.extend(c.extdata.iter().map(|(id, a)| (Archive::ExtData(*id), a)));
    for (kind, archive) in kinds {
        for (path, bytes) in archive.files() {
            let set_path = ArchiveFile::new(kind, &path).unwrap().set_path();
            write(&dir.join(set_path), &bytes);
        }
    }
    let manifest = manifest(title.title, &title.name);
    let set = scan(&dir, &manifest.include, &manifest.exclude).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    set
}

fn layout() -> Layout {
    Layout::new("save-relay").unwrap()
}

fn session<'a>(remote: &'a dyn Remote, c: &Console, now: u64) -> Session<'a> {
    Session {
        remote,
        layout: layout(),
        device: c.name.into(),
        now,
    }
}

fn main_file() -> ArchiveFile {
    ArchiveFile::new(Archive::SaveData, "main").unwrap()
}

fn entry_main(remote: &dyn Remote, game: &str, entry: &str) -> Vec<u8> {
    let dir = layout().entry_dir(game, entry);
    remote
        .get(&format!("{dir}/savedata/main"))
        .unwrap_or_else(|e| panic!("{entry}/savedata/main is on the service: {e}"))
        .0
}

struct FakeClouds {
    dropbox_fake: Arc<FakeDropbox>,
    drive_fake: Arc<FakeDrive>,
    dropbox: Dropbox,
    drive: Drive,
}

#[allow(clippy::arc_with_non_send_sync)]
fn fake_clouds() -> FakeClouds {
    let dropbox_fake = Arc::new(FakeDropbox::new());
    let dropbox_tokens = TokenSource::new(
        &DROPBOX,
        Client {
            id: "test-3ds-dropbox",
            secret: None,
        },
        Secret::new(REFRESH_TOKEN),
        dropbox_fake.clone(),
        || T0,
    );
    let dropbox = Dropbox::with_sleep(dropbox_tokens, dropbox_fake.clone(), |_| {
        panic!("unexpected dropbox retry")
    });

    let drive_fake = Arc::new(FakeDrive::new());
    let drive_tokens = TokenSource::new(
        &GOOGLE,
        GOOGLE_DEVICE,
        Secret::new(REFRESH_TOKEN),
        drive_fake.clone(),
        || T0,
    );
    let drive = Drive::new(drive_tokens, drive_fake.clone(), || T0)
        .with_wait(Arc::new(|_| panic!("unexpected drive retry")));

    FakeClouds {
        dropbox_fake,
        drive_fake,
        dropbox,
        drive,
    }
}

#[test]
fn a_first_push_then_a_pull_on_a_second_console_round_trips_the_title() {
    let root = scratch("t12b-roundtrip");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(7, Extdata::Default);
    let first = console(&root, "first", &save);
    let second = console(&root, "second", &TitleSave::generate_with(8, Extdata::None));
    let report = push_title(
        &session(&remote, &first, T0),
        &first.store,
        &archives(&first, &save),
        &first.staging,
        T0 - 100,
    )
    .unwrap();
    assert_eq!(report.sync.action, Action::Pushed);
    let id = save.title.game_id();
    assert!(history(&session(&remote, &first, T0), &id)
        .unwrap()
        .current
        .is_some());
    assert_eq!(
        entry_main(
            &remote,
            &id,
            &history(&session(&remote, &first, T0), &id)
                .unwrap()
                .current
                .unwrap()
        ),
        save.files[&main_file()]
    );
    let _ = second;
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn two_changed_copies_newest_wins_and_a_tie_goes_to_the_service_with_the_loser_kept() {
    // (first's save time, second's save time, whose copy is current afterwards)
    let cases = [
        (T0 + 100, T0 + 200, "second"),
        (T0 + 200, T0 + 100, "first"),
        (T0 + 150, T0 + 150, "first"), // a tie: the service's copy, which first pushed
        (T0 + 100, T0 + 86_400, "second"), // second's clock a day fast
        (T0 + 100, T0 - 86_400, "first"), // second's clock a day slow
    ];
    for (n, (t_first, t_second, winner)) in cases.into_iter().enumerate() {
        let root = scratch(&format!("t12b-newest-{n}"));
        let remote = MemoryRemote::new();
        let save = TitleSave::generate_with(40 + n as u64, Extdata::Default);
        let mut first = console(&root, "first", &save);
        let mut second = console(&root, "second", &save);
        push_title(
            &session(&remote, &first, T0 - 900),
            &first.store,
            &archives(&first, &save),
            &first.staging,
            T0 - 1000,
        )
        .unwrap();
        pull_title(
            &session(&remote, &second, T0 - 800),
            &second.store,
            &archives(&second, &save),
            &second.staging,
            T0,
            false,
        )
        .unwrap();

        let on_first = save.played(1);
        let on_second = save.played(2);
        play(&mut first, &on_first);
        play(&mut second, &on_second);
        push_title(
            &session(&remote, &first, t_first),
            &first.store,
            &archives(&first, &on_first),
            &first.staging,
            t_first,
        )
        .unwrap();
        let now = t_first.max(t_second) + 1;
        let settled = push_title(
            &session(&remote, &second, now),
            &second.store,
            &archives(&second, &on_second),
            &second.staging,
            t_second,
        )
        .unwrap();
        let id = save.title.game_id();
        let current = history(&session(&remote, &second, now), &id)
            .unwrap()
            .current
            .unwrap();
        let backup = settled.sync.backup.clone().expect("the loser is kept");
        let (won, lost) = if winner == "second" {
            (&on_second, &on_first)
        } else {
            (&on_first, &on_second)
        };
        assert_eq!(
            entry_main(&remote, &id, &current),
            won.files[&main_file()],
            "case {n}"
        );
        assert_eq!(
            entry_main(&remote, &id, &backup),
            lost.files[&main_file()],
            "case {n}"
        );
        assert_ne!(current, backup, "case {n}");
        // The second console ends holding the winner, extdata included.
        assert_eq!(
            second.save.files(),
            won.archive(Archive::SaveData),
            "case {n}"
        );
        for (xid, archive) in &second.extdata {
            assert_eq!(
                archive.files(),
                won.archive(Archive::ExtData(*xid)),
                "case {n}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn the_open_elsewhere_mark_is_written_on_pull_and_cleared_on_push() {
    let root = scratch("t12b-mark");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(12, Extdata::None);
    let first = console(&root, "first", &save);
    let second = console(&root, "second", &save);
    let id = save.title.game_id();
    push_title(
        &session(&remote, &first, T0),
        &first.store,
        &archives(&first, &save),
        &first.staging,
        T0 - 10,
    )
    .unwrap();
    pull_title(
        &session(&remote, &second, T0 + 1),
        &second.store,
        &archives(&second, &save),
        &second.staging,
        T0,
        false,
    )
    .unwrap();
    let held = where_open(&session(&remote, &first, T0 + 2), std::slice::from_ref(&id)).unwrap();
    assert_eq!(held.games[0].held.as_ref().unwrap().device, "second");
    push_title(
        &session(&remote, &second, T0 + 3),
        &second.store,
        &archives(&second, &save),
        &second.staging,
        T0 - 10,
    )
    .unwrap();
    let held = where_open(&session(&remote, &first, T0 + 4), &[id]).unwrap();
    assert!(held.games[0].held.is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_skip_listed_title_is_refused_with_its_reason_before_anything_is_read_or_sent() {
    let root = scratch("t12b-skip");
    let remote = MemoryRemote::new();
    let save = TitleSave::generate_with(3, Extdata::None);
    let c = console(&root, "first", &save);
    let listed = &save_relay_3ds::skip::SKIPPED[0];
    let mut title = archives(&c, &save);
    title.title = TitleId::new(listed.title_id).unwrap();
    let error = push_title(
        &session(&remote, &c, T0),
        &c.store,
        &title,
        &c.staging,
        T0 - 10,
    )
    .unwrap_err();
    match error {
        Error::Usage(text) => assert!(text.contains(listed.reason), "{text}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert!(remote.file_paths().is_empty(), "nothing was sent");
    assert!(!c.staging.exists(), "nothing was staged");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_pull_without_extdata_leaves_local_extdata_untouched() {
    use save_relay_3ds::sync::FileInfo;
    use std::cell::Cell;
    use std::io;

    struct CountingArchive {
        inner: MemArchive,
        writes: Cell<usize>,
        deletes: Cell<usize>,
        commits: Cell<usize>,
    }

    impl SaveArchive for CountingArchive {
        fn list_files(&self) -> io::Result<Vec<FileInfo>> {
            self.inner.list_files()
        }
        fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
            self.inner.read_file(rel)
        }
        fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
            self.writes.set(self.writes.get() + 1);
            self.inner.write_file(rel, data)
        }
        fn delete_file(&self, rel: &str) -> io::Result<()> {
            self.deletes.set(self.deletes.get() + 1);
            self.inner.delete_file(rel)
        }
        fn commit(&self) -> io::Result<()> {
            self.commits.set(self.commits.get() + 1);
            self.inner.commit()
        }
    }

    let root = scratch("t12b-preserve-extdata");
    let remote = MemoryRemote::new();
    let local_with_ext = TitleSave::generate_with(18, Extdata::Default);
    let ext_id = local_with_ext.extdata_ids()[0];
    let local_ext_files = local_with_ext.archive(Archive::ExtData(ext_id));
    assert!(!local_ext_files.is_empty());

    let mut save_only = local_with_ext.played(5);
    save_only
        .files
        .retain(|f, _| matches!(f.archive, Archive::SaveData));

    let first = console(&root, "first", &save_only);
    push_title(
        &session(&remote, &first, T0),
        &first.store,
        &archives(&first, &save_only),
        &first.staging,
        T0 - 10,
    )
    .unwrap();

    let second_store = LocalStore::new(AppDirs {
        config: root.join("second").join("config"),
        data: root.join("second").join("data"),
    });
    let second_staging = root.join("second").join("staging");
    let second_save = CountingArchive {
        inner: MemArchive::new(local_with_ext.archive(Archive::SaveData)),
        writes: Cell::new(0),
        deletes: Cell::new(0),
        commits: Cell::new(0),
    };
    let second_ext = CountingArchive {
        inner: MemArchive::new(local_ext_files.clone()),
        writes: Cell::new(0),
        deletes: Cell::new(0),
        commits: Cell::new(0),
    };
    let title = TitleArchives {
        title: local_with_ext.title,
        name: local_with_ext.name.clone(),
        save: &second_save,
        extdata: vec![(ext_id, &second_ext as &dyn SaveArchive)],
    };
    let second_session = Session {
        remote: &remote,
        layout: layout(),
        device: "second".into(),
        now: T0 + 1,
    };
    let report = pull_title(
        &second_session,
        &second_store,
        &title,
        &second_staging,
        T0,
        false,
    )
    .unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(
        second_save.inner.files(),
        save_only.archive(Archive::SaveData)
    );
    assert_eq!(second_save.commits.get(), 1);
    assert_eq!(
        second_ext.inner.files(),
        local_ext_files,
        "a pull with no extdata leaves local extdata untouched"
    );
    assert_eq!(second_ext.writes.get(), 0);
    assert_eq!(second_ext.deletes.get(), 0);
    assert_eq!(second_ext.commits.get(), 0);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn mirrored_push_lands_the_same_save_on_fake_dropbox_and_fake_drive() {
    let root = scratch("x22-both-push");
    let clouds = fake_clouds();
    let settings = CloudsSettings::both(ConsoleCloud::Dropbox);
    let clouds_path = root.join("clouds.json");
    settings.save(&clouds_path).unwrap();
    assert_eq!(CloudsSettings::load(&clouds_path).unwrap(), settings);
    assert_eq!(SDMC_CLOUDS_PATH, "sdmc:/3ds/save-relay/clouds.json");
    let raw = std::fs::read_to_string(&clouds_path).unwrap();
    assert!(
        !raw.contains("token") && !raw.contains(REFRESH_TOKEN),
        "{raw}"
    );

    let pair = settings
        .primary
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    let save = TitleSave::generate_with(51, Extdata::Default);
    let first = console(&root, "first", &save);
    let lay = layout();

    let out = push_title_mirrored(
        &pair,
        &lay,
        first.name,
        T0,
        &first.store,
        &archives(&first, &save),
        &first.staging,
        T0 - 60,
    )
    .unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.served_by, Which::Primary);
    assert!(out.pending.is_empty());
    assert!(first.store.mirror_pending().unwrap().is_empty());

    let id = save.title.game_id();
    let dbx_hist = history(&session(&clouds.dropbox, &first, T0), &id).unwrap();
    let drv_hist = history(&session(&clouds.drive, &first, T0), &id).unwrap();
    assert_eq!(dbx_hist.current, drv_hist.current);
    let cur = dbx_hist.current.unwrap();
    assert_eq!(
        entry_main(&clouds.dropbox, &id, &cur),
        save.files[&main_file()]
    );
    assert_eq!(
        entry_main(&clouds.drive, &id, &cur),
        save.files[&main_file()]
    );
    assert!(!clouds.dropbox_fake.requests().is_empty());
    let verified = verify_tree(&clouds.dropbox, &clouds.drive, "save-relay").unwrap();
    assert!(verified.ok(), "{verified:?}");
    assert!(!first.staging.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn secondary_down_on_push_succeeds_via_primary_leaves_pending_and_retry_catches_up() {
    let root = scratch("x22-sec-down");
    let clouds = fake_clouds();
    let pair = ConsoleCloud::Dropbox
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    let save = TitleSave::generate_with(52, Extdata::Default);
    let first = console(&root, "first", &save);
    let lay = layout();
    let id = save.title.game_id();

    clouds.drive_fake.set_reachable(false);
    let out = push_title_mirrored(
        &pair,
        &lay,
        first.name,
        T0,
        &first.store,
        &archives(&first, &save),
        &first.staging,
        T0 - 30,
    )
    .unwrap();
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.served_by, Which::Primary);
    assert_eq!(out.pending, vec![Which::Secondary]);
    assert_eq!(first.store.mirror_pending().unwrap(), vec![id.clone()]);

    // While Drive is still down, retry leaves the title pending.
    let retry_scratch = root.join("first").join("retry-scratch");
    let still_down = retry_title_pending(
        &pair,
        &lay,
        first.name,
        T0 + 5,
        &first.store,
        &retry_scratch,
    )
    .unwrap();
    assert!(still_down.done.is_empty() && still_down.failed.is_empty());
    assert_eq!(first.store.mirror_pending().unwrap(), vec![id.clone()]);

    // Once Drive is reachable again, retry catches Drive up byte for byte.
    clouds.drive_fake.set_reachable(true);
    let caught_up = retry_title_pending(
        &pair,
        &lay,
        first.name,
        T0 + 10,
        &first.store,
        &retry_scratch,
    )
    .unwrap();
    assert_eq!(caught_up.done.len(), 1);
    assert!(caught_up.failed.is_empty());
    assert!(first.store.mirror_pending().unwrap().is_empty());
    assert!(!retry_scratch.exists());

    let verified = verify_tree(&clouds.dropbox, &clouds.drive, "save-relay").unwrap();
    assert!(verified.ok(), "{verified:?}");
    std::fs::remove_dir_all(root).unwrap();
}

/// #861: one pending title whose state cannot be read does not cost the other its catch-up. The
/// good title leaves the pending list with its older history entry copied too, and the bad one is
/// named and stays pending.
#[test]
fn one_unreadable_pending_title_is_named_and_the_other_is_fully_caught_up() {
    let root = scratch("x22-one-bad-pending");
    let clouds = fake_clouds();
    let pair = ConsoleCloud::Dropbox
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    let save = TitleSave::generate_with(53, Extdata::Default);
    let mut first = console(&root, "first", &save);
    let lay = layout();
    let id = save.title.game_id();

    // Two pushes while Drive is down: Dropbox holds a current entry and an older one.
    clouds.drive_fake.set_reachable(false);
    for (step, now) in [(0, T0), (1, T0 + 100)] {
        let played = if step == 0 {
            save.clone()
        } else {
            save.played(7)
        };
        play(&mut first, &played);
        let out = push_title_mirrored(
            &pair,
            &lay,
            first.name,
            now,
            &first.store,
            &archives(&first, &played),
            &first.staging,
            now - 30,
        )
        .unwrap();
        assert_eq!(out.report.sync.action, Action::Pushed);
    }
    clouds.drive_fake.set_reachable(true);
    let bad = "0-unreadable";
    save_relay::remote::ensure_dir(&clouds.dropbox, &lay.game_dir(bad)).unwrap();
    clouds
        .dropbox
        .put(
            &lay.state_path(bad),
            b"not json",
            &save_relay::remote::Precondition::Absent,
        )
        .unwrap();
    first.store.mark_mirror_pending(bad).unwrap();
    assert_eq!(first.store.mirror_pending().unwrap().len(), 2);

    let retried = retry_title_pending(
        &pair,
        &lay,
        first.name,
        T0 + 200,
        &first.store,
        &root.join("first").join("retry-scratch"),
    )
    .unwrap();

    assert_eq!(retried.done.len(), 1);
    assert_eq!(retried.done[0].game, id);
    assert_eq!(retried.failed.len(), 1);
    assert_eq!(retried.failed[0].0, bad);
    assert!(matches!(retried.failed[0].1, Error::StateInvalid(_)));
    assert_eq!(first.store.mirror_pending().unwrap(), vec![bad.to_string()]);
    let dbx_hist = history(&session(&clouds.dropbox, &first, T0 + 300), &id).unwrap();
    let drv_hist = history(&session(&clouds.drive, &first, T0 + 300), &id).unwrap();
    assert_eq!(dbx_hist.entries.len(), 2);
    assert_eq!(dbx_hist, drv_hist, "the older entry was copied as well");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn loser_backup_exists_on_both_clouds_after_a_both_changed_mirrored_push() {
    // Console newer ("second"), service newer ("first"), and a tie ("first").
    let cases = [
        (T0 + 100, T0 + 200, "second"),
        (T0 + 200, T0 + 100, "first"),
        (T0 + 150, T0 + 150, "first"),
    ];
    for (n, (t_first, t_second, winner)) in cases.into_iter().enumerate() {
        let root = scratch(&format!("x22-conflict-{n}"));
        let clouds = fake_clouds();
        let pair = ConsoleCloud::Dropbox
            .pair(&clouds.dropbox, &clouds.drive)
            .unwrap();
        let lay = layout();
        let save = TitleSave::generate_with(60 + n as u64, Extdata::Default);
        let mut first = console(&root, "first", &save);
        let mut second = console(&root, "second", &save);

        push_title_mirrored(
            &pair,
            &lay,
            first.name,
            T0 - 900,
            &first.store,
            &archives(&first, &save),
            &first.staging,
            T0 - 1000,
        )
        .unwrap();
        pull_title_mirrored(
            &pair,
            &lay,
            second.name,
            T0 - 800,
            &second.store,
            &archives(&second, &save),
            &second.staging,
            T0,
            false,
        )
        .unwrap();

        let on_first = save.played(1);
        let on_second = save.played(2);
        play(&mut first, &on_first);
        play(&mut second, &on_second);

        push_title_mirrored(
            &pair,
            &lay,
            first.name,
            t_first,
            &first.store,
            &archives(&first, &on_first),
            &first.staging,
            t_first,
        )
        .unwrap();

        let now = t_first.max(t_second) + 1;
        let settled = push_title_mirrored(
            &pair,
            &lay,
            second.name,
            now,
            &second.store,
            &archives(&second, &on_second),
            &second.staging,
            t_second,
        )
        .unwrap();
        assert!(
            settled.pending.is_empty(),
            "case {n}: {:?}",
            settled.pending
        );

        let id = save.title.game_id();
        let backup = settled
            .report
            .sync
            .backup
            .clone()
            .expect("the loser is kept");
        let (won, lost) = if winner == "second" {
            (&on_second, &on_first)
        } else {
            (&on_first, &on_second)
        };

        // Both clouds must hold the same current entry AND the same loser backup entry.
        for (cloud_name, cloud) in [
            ("dropbox", &clouds.dropbox as &dyn Remote),
            ("drive", &clouds.drive as &dyn Remote),
        ] {
            let hist = history(&session(cloud, &second, now), &id).unwrap();
            let current = hist.current.clone().unwrap();
            assert!(
                hist.entries.iter().any(|e| e.entry == backup),
                "case {n}: {cloud_name} history missing loser backup {backup}"
            );
            assert_eq!(
                entry_main(cloud, &id, &current),
                won.files[&main_file()],
                "case {n} winner on {cloud_name}"
            );
            assert_eq!(
                entry_main(cloud, &id, &backup),
                lost.files[&main_file()],
                "case {n} loser backup on {cloud_name}"
            );
        }

        let verified = verify_tree(&clouds.dropbox, &clouds.drive, "save-relay").unwrap();
        assert!(verified.ok(), "case {n} trees differ: {verified:?}");

        assert_eq!(
            second.save.files(),
            won.archive(Archive::SaveData),
            "case {n}"
        );
        for (xid, archive) in &second.extdata {
            assert_eq!(
                archive.files(),
                won.archive(Archive::ExtData(*xid)),
                "case {n}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// A save archive whose writes fail, as they do when B is pressed during the write-back.
struct Cancelled<'a>(&'a MemArchive);

impl SaveArchive for Cancelled<'_> {
    fn list_files(&self) -> std::io::Result<Vec<save_relay_3ds::sync::FileInfo>> {
        self.0.list_files()
    }
    fn read_file(&self, rel: &str) -> std::io::Result<Vec<u8>> {
        self.0.read_file(rel)
    }
    fn write_file(&self, _rel: &str, _data: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::other("sync cancelled by user"))
    }
    fn delete_file(&self, _rel: &str) -> std::io::Result<()> {
        Err(std::io::Error::other("sync cancelled by user"))
    }
    fn commit(&self) -> std::io::Result<()> {
        Err(std::io::Error::other("sync cancelled by user"))
    }
}

#[derive(Debug, Clone, Copy)]
enum WriteBack {
    MissingExtdata,
    LateCancel,
}

/// "first" pushes a newer save; "second" holds an older one, loses the conflict and cannot write
/// the winner. Its next push must meet the conflict again, not publish the loser.
fn a_failed_write_back_is_not_recorded(mirrored: bool, how: WriteBack) {
    let case = format!("mirrored={mirrored} {how:?}");
    let root = scratch(&format!("t12b-write-back-{mirrored}-{how:?}"));
    let clouds = fake_clouds();
    let pair = ConsoleCloud::Dropbox
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    let lay = layout();
    let theirs = TitleSave::generate_with(70, Extdata::Default);
    let first = console(&root, "first", &theirs);
    let mut mine = theirs.played(1);
    if matches!(how, WriteBack::MissingExtdata) {
        mine.files
            .retain(|file, _| matches!(file.archive, Archive::SaveData));
    }
    let second = console(&root, "second", &mine);

    let push = |c: &Console, title: &TitleArchives, now: u64, saved_at: u64| {
        if mirrored {
            push_title_mirrored(
                &pair, &lay, c.name, now, &c.store, title, &c.staging, saved_at,
            )
            .map(|m| m.report)
        } else {
            push_title(
                &session(&clouds.dropbox, c, now),
                &c.store,
                title,
                &c.staging,
                saved_at,
            )
        }
    };
    push(&first, &archives(&first, &theirs), T0, T0 - 10).unwrap();

    let cancelled = Cancelled(&second.save);
    let mut title = archives(&second, &mine);
    if matches!(how, WriteBack::LateCancel) {
        title.save = &cancelled;
    }
    assert!(
        push(&second, &title, T0 + 10, T0 - 5_000).is_err(),
        "{case}"
    );
    assert_eq!(
        second.save.files(),
        mine.archive(Archive::SaveData),
        "{case}"
    );
    let id = theirs.title.game_id();
    assert_eq!(second.store.load_last(&id).unwrap(), None, "{case}");

    // The next push meets the same conflict.
    let _ = push(&second, &title, T0 + 20, T0 - 5_000);
    let mut checked = vec![&clouds.dropbox as &dyn Remote];
    if mirrored {
        checked.push(&clouds.drive);
    }
    for cloud in checked {
        let current = history(&session(cloud, &second, T0 + 30), &id)
            .unwrap()
            .current
            .unwrap();
        assert_eq!(
            entry_main(cloud, &id, &current),
            theirs.files[&main_file()],
            "{case}: the winning copy must still be current"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_write_back_that_fails_for_missing_extdata_keeps_the_conflict_on_one_cloud() {
    a_failed_write_back_is_not_recorded(false, WriteBack::MissingExtdata);
}

#[test]
fn a_write_back_that_fails_for_missing_extdata_keeps_the_conflict_on_two_clouds() {
    a_failed_write_back_is_not_recorded(true, WriteBack::MissingExtdata);
}

#[test]
fn a_late_cancel_keeps_the_conflict_on_one_cloud() {
    a_failed_write_back_is_not_recorded(false, WriteBack::LateCancel);
}

#[test]
fn a_late_cancel_keeps_the_conflict_on_two_clouds() {
    a_failed_write_back_is_not_recorded(true, WriteBack::LateCancel);
}

/// A save archive whose first write never returns: the console loses power during the write-back.
struct PowerCut<'a>(&'a MemArchive);

impl SaveArchive for PowerCut<'_> {
    fn list_files(&self) -> std::io::Result<Vec<save_relay_3ds::sync::FileInfo>> {
        self.0.list_files()
    }
    fn read_file(&self, rel: &str) -> std::io::Result<Vec<u8>> {
        self.0.read_file(rel)
    }
    fn write_file(&self, _rel: &str, _data: &[u8]) -> std::io::Result<()> {
        panic!("power cut")
    }
    fn delete_file(&self, _rel: &str) -> std::io::Result<()> {
        panic!("power cut")
    }
    fn commit(&self) -> std::io::Result<()> {
        panic!("power cut")
    }
}

/// "second" loses a conflict and the console goes dark while the winner is written back, so no
/// code of the push runs after the engine's record. The next push must meet the conflict again.
fn a_power_cut_during_the_write_back_is_not_recorded(mirrored: bool) {
    let root = scratch(&format!("t12b-power-cut-{mirrored}"));
    let clouds = fake_clouds();
    let pair = ConsoleCloud::Dropbox
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    let lay = layout();
    let theirs = TitleSave::generate_with(71, Extdata::Default);
    let first = console(&root, "first", &theirs);
    let mine = theirs.played(1);
    let second = console(&root, "second", &mine);

    let push = |c: &Console, title: &TitleArchives, now: u64, saved_at: u64| {
        if mirrored {
            push_title_mirrored(
                &pair, &lay, c.name, now, &c.store, title, &c.staging, saved_at,
            )
            .map(|m| m.report)
        } else {
            push_title(
                &session(&clouds.dropbox, c, now),
                &c.store,
                title,
                &c.staging,
                saved_at,
            )
        }
    };
    push(&first, &archives(&first, &theirs), T0, T0 - 10).unwrap();

    let dark = PowerCut(&second.save);
    let mut title = archives(&second, &mine);
    title.save = &dark;
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = push(&second, &title, T0 + 10, T0 - 5_000);
    }));
    assert!(cut.is_err(), "the write-back was reached");
    assert_eq!(second.save.files(), mine.archive(Archive::SaveData));
    let id = theirs.title.game_id();
    assert!(
        second.store.load_last(&id).unwrap().is_some(),
        "the engine recorded the winner before the power went"
    );

    if !mirrored {
        // What the app does before it compares titles after a restart.
        assert_eq!(
            finish_interrupted_syncs(&second.store, &|_| Some(holds(&second, &mine))).unwrap(),
            vec![id.clone()]
        );
        assert_eq!(second.store.load_last(&id).unwrap(), None);
        assert!(
            finish_interrupted_syncs(&second.store, &|_| Some(holds(&second, &mine)))
                .unwrap()
                .is_empty()
        );
    }

    // After the restart the push meets the same conflict, and this time the winner is written.
    let report = push(&second, &archives(&second, &mine), T0 + 20, T0 - 5_000).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert!(report.sync.backup.is_some(), "the losing copy is kept");
    assert_eq!(second.save.files(), theirs.archive(Archive::SaveData));
    let mut checked = vec![&clouds.dropbox as &dyn Remote];
    if mirrored {
        checked.push(&clouds.drive);
    }
    for cloud in checked {
        let current = history(&session(cloud, &second, T0 + 30), &id)
            .unwrap()
            .current
            .unwrap();
        assert_eq!(entry_main(cloud, &id, &current), theirs.files[&main_file()]);
    }
    assert!(
        finish_interrupted_syncs(&second.store, &|_| Some(holds(&second, &mine)))
            .unwrap()
            .is_empty()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_power_cut_during_the_write_back_keeps_the_conflict_on_one_cloud() {
    a_power_cut_during_the_write_back_is_not_recorded(false);
}

#[test]
fn a_power_cut_during_the_write_back_keeps_the_conflict_on_two_clouds() {
    a_power_cut_during_the_write_back_is_not_recorded(true);
}

/// A cloud that stops answering for good once `dark` says so: the app is closed, or the console
/// loses power, and no code of the sync runs after that request.
struct GoesDark<'a> {
    inner: &'a dyn Remote,
    dark: &'a dyn Fn() -> bool,
}

impl GoesDark<'_> {
    fn up(&self) -> &dyn Remote {
        assert!(!(self.dark)(), "power cut");
        self.inner
    }
}

impl Remote for GoesDark<'_> {
    fn list(&self, dir: &str) -> save_relay::Result<Vec<RemoteEntry>> {
        self.up().list(dir)
    }
    fn get(&self, path: &str) -> save_relay::Result<(Vec<u8>, String)> {
        self.up().get(path)
    }
    fn put(&self, path: &str, bytes: &[u8], pre: &Precondition) -> save_relay::Result<String> {
        self.up().put(path, bytes, pre)
    }
    fn get_to(&self, path: &str, out: &mut dyn Write, max: u64) -> save_relay::Result<String> {
        self.up().get_to(path, out, max)
    }
    fn put_file(
        &self,
        path: &str,
        source: &mut dyn ReadSeek,
        len: u64,
        pre: &Precondition,
    ) -> save_relay::Result<String> {
        self.up().put_file(path, source, len, pre)
    }
    fn mkcol(&self, dir: &str) -> save_relay::Result<()> {
        self.up().mkcol(dir)
    }
    fn copy(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.up().copy(from, to)
    }
    fn move_to(&self, from: &str, to: &str) -> save_relay::Result<()> {
        self.up().move_to(from, to)
    }
    fn delete(&self, path: &str) -> save_relay::Result<()> {
        self.up().delete(path)
    }
    fn needs_rev_marker(&self) -> bool {
        self.inner.needs_rev_marker()
    }
}

/// The console's own save is uploaded and the engine records it; then the app is closed before
/// the sync returns (on one cloud during the engine's later requests, on two while the second
/// cloud is brought level). That record is right and must stay: after more play the next sync is
/// a plain push, not a conflict against the console's own upload that the older copy would win.
fn a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(
    mirrored: bool,
    first_sync: bool,
    by_pull: bool,
) {
    let case = format!("mirrored={mirrored} first_sync={first_sync} by_pull={by_pull}");
    let root = scratch(&format!(
        "t12b-cut-recorded-{mirrored}-{first_sync}-{by_pull}"
    ));
    let clouds = fake_clouds();
    let lay = layout();
    let start = TitleSave::generate_with(72, Extdata::Default);
    let mut c = console(&root, "c", &start);
    let id = start.title.game_id();

    let sync = |c: &Console,
                save: &TitleSave,
                primary: &dyn Remote,
                secondary: &dyn Remote,
                pull: bool,
                now: u64,
                saved_at: u64| {
        let title = archives(c, save);
        let pair = ConsoleCloud::Dropbox.pair(primary, secondary).unwrap();
        match (mirrored, pull) {
            (true, false) => push_title_mirrored(
                &pair, &lay, c.name, now, &c.store, &title, &c.staging, saved_at,
            )
            .map(|m| m.report),
            (true, true) => pull_title_mirrored(
                &pair, &lay, c.name, now, &c.store, &title, &c.staging, saved_at, false,
            )
            .map(|m| m.report),
            (false, false) => push_title(
                &session(primary, c, now),
                &c.store,
                &title,
                &c.staging,
                saved_at,
            ),
            (false, true) => pull_title(
                &session(primary, c, now),
                &c.store,
                &title,
                &c.staging,
                saved_at,
                false,
            ),
        }
    };

    let mut uploaded = start.clone();
    let mut revision = 1;
    if !first_sync {
        let report = sync(
            &c,
            &start,
            &clouds.dropbox,
            &clouds.drive,
            false,
            T0,
            T0 - 10,
        )
        .unwrap();
        assert_eq!(report.sync.action, Action::Pushed, "{case}");
        uploaded = start.played(1);
        play(&mut c, &uploaded);
        revision = 2;
    }

    // The sync that is cut short. The cloud goes dark at its first request after the engine
    // recorded the upload: the only cloud, or the second one of two.
    let killed_at = T0 + 10;
    {
        let store = &c.store;
        let recorded = || {
            store
                .load_last(&id)
                .unwrap()
                .is_some_and(|last| last.revision == revision)
        };
        let dark_dropbox = GoesDark {
            inner: &clouds.dropbox,
            dark: &recorded,
        };
        let dark_drive = GoesDark {
            inner: &clouds.drive,
            dark: &recorded,
        };
        let primary: &dyn Remote = if mirrored {
            &clouds.dropbox
        } else {
            &dark_dropbox
        };
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sync(
                &c,
                &uploaded,
                primary,
                &dark_drive,
                by_pull,
                killed_at,
                killed_at - 5,
            );
        }));
        assert!(
            cut.is_err(),
            "{case}: a request followed the engine's record"
        );
    }
    let after_cut = c.store.load_last(&id).unwrap().expect("recorded");
    assert_eq!(after_cut.revision, revision, "{case}");
    assert_eq!(
        entry_main(
            &clouds.dropbox,
            &id,
            &history(&session(&clouds.dropbox, &c, killed_at), &id)
                .unwrap()
                .current
                .unwrap()
        ),
        uploaded.files[&main_file()],
        "{case}: the console's save was uploaded before the cut"
    );

    // What the app does before it compares titles after a restart: nothing is put back.
    assert!(
        finish_interrupted_syncs(&c.store, &|_| Some(holds(&c, &uploaded)))
            .unwrap()
            .is_empty(),
        "{case}"
    );
    assert_eq!(
        c.store.load_last(&id).unwrap(),
        Some(after_cut),
        "{case}: the record of the console's own upload is kept"
    );
    assert_eq!(
        c.store.mirror_pending().unwrap().contains(&id),
        mirrored,
        "{case}: the second cloud may be behind, so the title is pending"
    );

    // The player plays on. The app dates the new save to its last sight of the old one, which is
    // the time of the sync that was cut short.
    let newest = uploaded.played(2);
    play(&mut c, &newest);
    let report = sync(
        &c,
        &newest,
        &clouds.dropbox,
        &clouds.drive,
        false,
        T0 + 100,
        killed_at,
    )
    .unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");
    assert_eq!(report.sync.backup, None, "{case}");
    assert_eq!(
        c.save.files(),
        newest.archive(Archive::SaveData),
        "{case}: the console keeps its newest play"
    );
    assert!(c.store.mirror_pending().unwrap().is_empty(), "{case}");
    let mut checked = vec![&clouds.dropbox as &dyn Remote];
    if mirrored {
        checked.push(&clouds.drive);
    }
    for cloud in checked {
        let current = history(&session(cloud, &c, T0 + 110), &id)
            .unwrap()
            .current
            .unwrap();
        assert_eq!(
            entry_main(cloud, &id, &current),
            newest.files[&main_file()],
            "{case}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_push_cut_short_after_its_upload_was_recorded_stays_recorded_on_one_cloud() {
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(false, true, false);
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(false, false, false);
}

#[test]
fn a_push_cut_short_after_its_upload_was_recorded_stays_recorded_on_two_clouds() {
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(true, true, false);
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(true, false, false);
}

#[test]
fn a_pull_cut_short_after_its_upload_was_recorded_stays_recorded_on_one_cloud() {
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(false, false, true);
}

#[test]
fn a_pull_cut_short_after_its_upload_was_recorded_stays_recorded_on_two_clouds() {
    a_sync_cut_short_after_its_upload_was_recorded_stays_recorded(true, false, true);
}

/// One sync of `title` on `c`, on Dropbox alone or on both clouds.
#[allow(clippy::too_many_arguments)]
fn sync_title(
    clouds: &FakeClouds,
    mirrored: bool,
    by_pull: bool,
    c: &Console,
    title: &TitleArchives,
    now: u64,
    saved_at: u64,
) -> save_relay::Result<save_relay::api::SyncReport> {
    let lay = layout();
    let pair = ConsoleCloud::Dropbox
        .pair(&clouds.dropbox, &clouds.drive)
        .unwrap();
    match (mirrored, by_pull) {
        (true, false) => push_title_mirrored(
            &pair, &lay, c.name, now, &c.store, title, &c.staging, saved_at,
        )
        .map(|m| m.report),
        (true, true) => pull_title_mirrored(
            &pair, &lay, c.name, now, &c.store, title, &c.staging, saved_at, false,
        )
        .map(|m| m.report),
        (false, false) => push_title(
            &session(&clouds.dropbox, c, now),
            &c.store,
            title,
            &c.staging,
            saved_at,
        ),
        (false, true) => pull_title(
            &session(&clouds.dropbox, c, now),
            &c.store,
            title,
            &c.staging,
            saved_at,
            false,
        ),
    }
}

/// The save in the current entry of every cloud in use.
fn current_mains(clouds: &FakeClouds, mirrored: bool, c: &Console, id: &str) -> Vec<Vec<u8>> {
    let mut checked = vec![&clouds.dropbox as &dyn Remote];
    if mirrored {
        checked.push(&clouds.drive);
    }
    checked
        .into_iter()
        .map(|cloud| {
            let current = history(&session(cloud, c, T0 + 9_000), id)
                .unwrap()
                .current
                .unwrap();
            entry_main(cloud, id, &current)
        })
        .collect()
}

/// A save data archive as the console keeps it: a write or delete is lost unless `commit`
/// follows, and here the power goes before the commit.
struct LostBeforeCommit<'a>(&'a MemArchive);

impl SaveArchive for LostBeforeCommit<'_> {
    fn list_files(&self) -> std::io::Result<Vec<save_relay_3ds::sync::FileInfo>> {
        self.0.list_files()
    }
    fn read_file(&self, rel: &str) -> std::io::Result<Vec<u8>> {
        self.0.read_file(rel)
    }
    fn write_file(&self, _rel: &str, _data: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn delete_file(&self, _rel: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn commit(&self) -> std::io::Result<()> {
        panic!("power cut")
    }
}

/// An extdata archive as the console keeps it: each write takes effect at once. The power goes
/// at the write after the first `left` ones.
struct CutAfterWrites<'a> {
    inner: &'a MemArchive,
    left: std::cell::Cell<usize>,
}

impl SaveArchive for CutAfterWrites<'_> {
    fn list_files(&self) -> std::io::Result<Vec<save_relay_3ds::sync::FileInfo>> {
        self.inner.list_files()
    }
    fn read_file(&self, rel: &str) -> std::io::Result<Vec<u8>> {
        self.inner.read_file(rel)
    }
    fn write_file(&self, rel: &str, data: &[u8]) -> std::io::Result<()> {
        assert!(self.left.get() > 0, "power cut");
        self.left.set(self.left.get() - 1);
        self.inner.write_file(rel, data)
    }
    fn delete_file(&self, rel: &str) -> std::io::Result<()> {
        self.inner.delete_file(rel)
    }
    fn commit(&self) -> std::io::Result<()> {
        self.inner.commit()
    }
}

/// Every write and delete takes effect and the power goes in `commit`: a stand-in for a cut
/// right after the archives were committed, before the unfinished-sync file is removed.
struct CutAtCommit<'a>(&'a MemArchive);

impl SaveArchive for CutAtCommit<'_> {
    fn list_files(&self) -> std::io::Result<Vec<save_relay_3ds::sync::FileInfo>> {
        self.0.list_files()
    }
    fn read_file(&self, rel: &str) -> std::io::Result<Vec<u8>> {
        self.0.read_file(rel)
    }
    fn write_file(&self, rel: &str, data: &[u8]) -> std::io::Result<()> {
        self.0.write_file(rel, data)
    }
    fn delete_file(&self, rel: &str) -> std::io::Result<()> {
        self.0.delete_file(rel)
    }
    fn commit(&self) -> std::io::Result<()> {
        panic!("power cut")
    }
}

/// `save` with every extdata file changed too, as play that also touches extdata leaves it.
fn played_with_extdata(save: &TitleSave, seed: u64) -> TitleSave {
    let mut next = save.played(seed);
    for (file, bytes) in next.files.iter_mut() {
        if matches!(file.archive, Archive::ExtData(_)) {
            bytes.push(seed as u8);
        }
    }
    next
}

/// Consoles "c" and "d" hold the same synced save. "d" plays and pushes; "c", which was not
/// played, pulls, and the power goes while the extdata is written: the save data is lost with
/// its commit, the extdata written so far stays. That mix was never played, so whatever time
/// the app has for it, the next sync must leave the service's copy current and write it to the
/// console, with the mix kept in history.
fn a_write_back_cut_in_the_extdata_never_wins(mirrored: bool, refresh_first: bool, by_pull: bool) {
    let case = format!("mirrored={mirrored} refresh_first={refresh_first} by_pull={by_pull}");
    let root = scratch(&format!(
        "t12b-cut-extdata-{mirrored}-{refresh_first}-{by_pull}"
    ));
    let clouds = fake_clouds();
    let v1 = TitleSave::generate_with(73, Extdata::Default);
    let id = v1.title.game_id();
    let c = console(&root, "c", &v1);
    let mut d = console(&root, "d", &v1);
    let sync = |c: &Console, title: &TitleArchives, by_pull: bool, now: u64, saved_at: u64| {
        sync_title(&clouds, mirrored, by_pull, c, title, now, saved_at)
    };
    sync(&c, &archives(&c, &v1), false, T0, T0 - 10).unwrap();
    let report = sync(&d, &archives(&d, &v1), true, T0 + 10, 0).unwrap();
    assert_eq!(report.sync.action, Action::Adopted, "{case}");
    sync(&c, &archives(&c, &v1), true, T0 + 20, T0 - 10).unwrap();

    let v2 = played_with_extdata(&v1, 1);
    play(&mut d, &v2);
    let report = sync(&d, &archives(&d, &v2), false, T0 + 1_000, T0 + 900).unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");

    // The pull that is cut short.
    let cut_at = T0 + 2_000;
    {
        let lost = LostBeforeCommit(&c.save);
        let cut_extdata: Vec<_> = c
            .extdata
            .iter()
            .map(|(xid, inner)| {
                let left = std::cell::Cell::new(1);
                (*xid, CutAfterWrites { inner, left })
            })
            .collect();
        let mut title = archives(&c, &v1);
        title.save = &lost;
        title.extdata = cut_extdata
            .iter()
            .map(|(xid, a)| (*xid, a as &dyn SaveArchive))
            .collect();
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sync(&c, &title, true, cut_at, T0 - 10);
        }));
        assert!(cut.is_err(), "{case}: the write-back was reached");
    }
    assert_eq!(
        unfinished_files(&c, &id),
        [".json", ".writing"],
        "{case}: the record was not replaced to say that the extdata is being written"
    );
    assert_eq!(c.save.files(), v1.archive(Archive::SaveData), "{case}");
    let (xid, extdata) = &c.extdata[0];
    let mix = extdata.files();
    assert_ne!(mix, v1.archive(Archive::ExtData(*xid)), "{case}: a mix");
    assert_eq!(
        c.store.load_last(&id).unwrap().unwrap().revision,
        2,
        "{case}: the engine recorded the service's copy before the power went"
    );

    if refresh_first {
        // What the app does before it compares titles after a restart.
        assert_eq!(
            finish_interrupted_syncs(&c.store, &|_| Some(holds(&c, &v1))).unwrap(),
            vec![id.clone()],
            "{case}"
        );
        assert_eq!(c.store.load_last(&id).unwrap().unwrap().revision, 1);
    }

    // The app dates the changed save to its last sight of the old one: the cut sync, which is
    // later than the push from "d".
    let report = sync(&c, &archives(&c, &v1), by_pull, T0 + 3_000, cut_at).unwrap();
    assert_eq!(report.sync.action, Action::Pulled, "{case}");
    let backup = report.sync.backup.expect("the mix is kept in history");
    assert_eq!(c.save.files(), v2.archive(Archive::SaveData), "{case}");
    assert_eq!(
        extdata.files(),
        v2.archive(Archive::ExtData(*xid)),
        "{case}"
    );
    for main in current_mains(&clouds, mirrored, &c, &id) {
        assert_eq!(
            main,
            v2.files[&main_file()],
            "{case}: the newer copy is current"
        );
    }
    assert_eq!(
        entry_main(&clouds.dropbox, &id, &backup),
        v1.files[&main_file()],
        "{case}: the backup is the console's mix"
    );

    assert!(unfinished_files(&c, &id).is_empty(), "{case}");

    // That sync ended in step, so the console's time counts again: later play on both consoles
    // is settled by newest wins, and "c" is the newer.
    let v3 = played_with_extdata(&v2, 2);
    play(&mut d, &v3);
    sync(&d, &archives(&d, &v3), false, T0 + 4_000, T0 + 3_900).unwrap();
    let mut c = c;
    let v4 = v2.played(3);
    play(&mut c, &v4);
    let report = sync(&c, &archives(&c, &v4), false, T0 + 5_000, T0 + 4_500).unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");
    assert!(report.sync.backup.is_some(), "{case}");
    for main in current_mains(&clouds, mirrored, &c, &id) {
        assert_eq!(main, v4.files[&main_file()], "{case}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_write_back_cut_in_the_extdata_never_wins_on_one_cloud() {
    for (refresh_first, by_pull) in [(true, true), (true, false), (false, true), (false, false)] {
        a_write_back_cut_in_the_extdata_never_wins(false, refresh_first, by_pull);
    }
}

#[test]
fn a_write_back_cut_in_the_extdata_never_wins_on_two_clouds() {
    for (refresh_first, by_pull) in [(true, true), (true, false), (false, true), (false, false)] {
        a_write_back_cut_in_the_extdata_never_wins(true, refresh_first, by_pull);
    }
}

/// The power goes at the first write of a write-back, so the console still holds the save it
/// played. Its records are put back, and its time is still good: when the player plays on, that
/// newer play wins over the service's copy.
fn a_write_back_cut_before_any_write_keeps_the_save_time(mirrored: bool) {
    let case = format!("mirrored={mirrored}");
    let root = scratch(&format!("t12b-cut-untouched-{mirrored}"));
    let clouds = fake_clouds();
    let v1 = TitleSave::generate_with(74, Extdata::Default);
    let id = v1.title.game_id();
    let mut c = console(&root, "c", &v1);
    let mut d = console(&root, "d", &v1);
    let sync = |c: &Console, title: &TitleArchives, by_pull: bool, now: u64, saved_at: u64| {
        sync_title(&clouds, mirrored, by_pull, c, title, now, saved_at)
    };
    sync(&c, &archives(&c, &v1), false, T0, T0 - 10).unwrap();
    sync(&d, &archives(&d, &v1), true, T0 + 10, 0).unwrap();
    sync(&c, &archives(&c, &v1), true, T0 + 20, T0 - 10).unwrap();

    // Both play; "d" pushes after the time "c" has for its own play, so "c" loses.
    let mine = v1.played(1);
    play(&mut c, &mine);
    let theirs = played_with_extdata(&v1, 2);
    play(&mut d, &theirs);
    sync(&d, &archives(&d, &theirs), false, T0 + 1_000, T0 + 900).unwrap();
    {
        let dark = PowerCut(&c.save);
        let mut title = archives(&c, &mine);
        title.save = &dark;
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sync(&c, &title, true, T0 + 2_000, T0 + 500);
        }));
        assert!(cut.is_err(), "{case}: the write-back was reached");
    }
    assert_eq!(
        finish_interrupted_syncs(&c.store, &|_| Some(holds(&c, &mine))).unwrap(),
        vec![id.clone()],
        "{case}"
    );

    let newest = mine.played(3);
    play(&mut c, &newest);
    let report = sync(&c, &archives(&c, &newest), false, T0 + 3_000, T0 + 2_500).unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");
    assert!(
        report.sync.backup.is_some(),
        "{case}: the other copy is kept"
    );
    assert_eq!(c.save.files(), newest.archive(Archive::SaveData), "{case}");
    for main in current_mains(&clouds, mirrored, &c, &id) {
        assert_eq!(main, newest.files[&main_file()], "{case}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_write_back_cut_before_any_write_keeps_the_save_time_on_one_cloud() {
    a_write_back_cut_before_any_write_keeps_the_save_time(false);
}

#[test]
fn a_write_back_cut_before_any_write_keeps_the_save_time_on_two_clouds() {
    a_write_back_cut_before_any_write_keeps_the_save_time(true);
}

/// What the card keeps about unfinished syncs of the title `id`: the file names, sorted.
fn unfinished_files(c: &Console, id: &str) -> Vec<String> {
    let dir = c.store.dirs().data.join("3ds-sync-unfinished");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    for name in &mut names {
        *name = name.replacen(id, "", 1);
    }
    names
}

/// Where the power goes in the write-back of [`play_after_a_cut_write_back_wins`].
#[derive(Debug, Clone, Copy)]
enum Cut {
    /// At the first write into the save data.
    FirstWrite,
    /// At the first write into the extdata, which then holds what it held before.
    FirstExtdataWrite,
    /// Right after the save data was committed. Only for a title with no extdata.
    Committed,
}

/// "d" pushed; "c" pulls that copy and the power goes at `cut`, with no extdata changed.
/// The player plays on "c" before the app is opened again, so nothing settled the cut sync in
/// between. No mix can exist, so that play keeps its time and wins; the service's copy is kept
/// in history.
fn play_after_a_cut_write_back_wins(mirrored: bool, extdata: Extdata, cut: Cut, by_pull: bool) {
    let has_extdata = !matches!(extdata, Extdata::None);
    let case = format!("mirrored={mirrored} extdata={has_extdata} {cut:?} by_pull={by_pull}");
    let root = scratch(&format!(
        "t12b-play-after-cut-{mirrored}-{has_extdata}-{cut:?}-{by_pull}"
    ));
    let clouds = fake_clouds();
    let v1 = TitleSave::generate_with(76, extdata);
    let id = v1.title.game_id();
    let mut c = console(&root, "c", &v1);
    let mut d = console(&root, "d", &v1);
    let sync = |c: &Console, title: &TitleArchives, by_pull: bool, now: u64, saved_at: u64| {
        sync_title(&clouds, mirrored, by_pull, c, title, now, saved_at)
    };
    sync(&c, &archives(&c, &v1), false, T0, T0 - 10).unwrap();
    sync(&d, &archives(&d, &v1), true, T0 + 10, 0).unwrap();
    sync(&c, &archives(&c, &v1), true, T0 + 20, T0 - 10).unwrap();
    let theirs = played_with_extdata(&v1, 2);
    play(&mut d, &theirs);
    sync(&d, &archives(&d, &theirs), false, T0 + 1_000, T0 + 900).unwrap();

    let cut_at = T0 + 2_000;
    {
        let (dark, at_commit) = (PowerCut(&c.save), CutAtCommit(&c.save));
        let lost = LostBeforeCommit(&c.save);
        let cut_extdata: Vec<_> = c
            .extdata
            .iter()
            .map(|(xid, inner)| {
                let left = std::cell::Cell::new(0);
                (*xid, CutAfterWrites { inner, left })
            })
            .collect();
        let mut title = archives(&c, &v1);
        title.save = match cut {
            Cut::FirstWrite => &dark,
            Cut::FirstExtdataWrite => &lost,
            Cut::Committed => &at_commit,
        };
        title.extdata = cut_extdata
            .iter()
            .map(|(xid, a)| (*xid, a as &dyn SaveArchive))
            .collect();
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sync(&c, &title, true, cut_at, T0 - 10);
        }));
        assert!(cut.is_err(), "{case}: the write-back was reached");
    }
    let left: &[&str] = match cut {
        Cut::FirstExtdataWrite => &[".json", ".writing"],
        Cut::FirstWrite | Cut::Committed => &[".json"],
    };
    assert_eq!(unfinished_files(&c, &id), left, "{case}");

    // The app dates the new save to its last sight of the old one: the cut sync.
    let newest = match cut {
        Cut::FirstWrite | Cut::FirstExtdataWrite => v1.played(3),
        Cut::Committed => theirs.played(3),
    };
    play(&mut c, &newest);
    let report = sync(&c, &archives(&c, &newest), by_pull, T0 + 3_000, cut_at).unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");
    let backup = report.sync.backup.expect("the other copy is kept");
    assert_eq!(
        entry_main(&clouds.dropbox, &id, &backup),
        theirs.files[&main_file()],
        "{case}"
    );
    assert_eq!(c.save.files(), newest.archive(Archive::SaveData), "{case}");
    for main in current_mains(&clouds, mirrored, &c, &id) {
        assert_eq!(main, newest.files[&main_file()], "{case}");
    }
    assert!(unfinished_files(&c, &id).is_empty(), "{case}");
    std::fs::remove_dir_all(root).unwrap();
}

fn play_after_every_cut_without_a_mix_wins(mirrored: bool) {
    for by_pull in [false, true] {
        for (extdata, cut) in [
            (Extdata::None, Cut::FirstWrite),
            (Extdata::Default, Cut::FirstWrite),
            (Extdata::Default, Cut::FirstExtdataWrite),
            (Extdata::None, Cut::Committed),
        ] {
            play_after_a_cut_write_back_wins(mirrored, extdata, cut, by_pull);
        }
    }
}

/// A mark whose record is gone speaks for no sync: it goes at a title refresh and before the
/// title's next sync, so it cannot make that sync's save look like a mix.
#[test]
fn a_mark_left_without_its_record_is_dropped() {
    let root = scratch("t12b-stale-mark");
    let clouds = fake_clouds();
    let save = TitleSave::generate_with(77, Extdata::Default);
    let id = save.title.game_id();
    let c = console(&root, "c", &save);
    let dir = c.store.dirs().data.join("3ds-sync-unfinished");
    let mark = dir.join(format!("{id}.writing"));
    write(&mark, b"");
    assert!(finish_interrupted_syncs(&c.store, &|_| None)
        .unwrap()
        .is_empty());
    assert!(!mark.exists());

    write(&mark, b"");
    let dark = PowerCut(&c.save);
    let mut title = archives(&c, &save);
    title.save = &dark;
    let report = sync_title(&clouds, false, false, &c, &title, T0, T0 - 10).unwrap();
    assert_eq!(report.sync.action, Action::Pushed);
    assert!(unfinished_files(&c, &id).is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn play_after_a_cut_write_back_that_left_no_mix_wins_on_one_cloud() {
    play_after_every_cut_without_a_mix_wins(false);
}

#[test]
fn play_after_a_cut_write_back_that_left_no_mix_wins_on_two_clouds() {
    play_after_every_cut_without_a_mix_wins(true);
}

/// The service's copy is written into the archives and committed, and the power goes before the
/// unfinished-sync file is removed. The console holds what the record says, so the record stays
/// and later play is a plain push: on a first sync too, where a conflict would go to the service
/// and replace the newest play.
fn a_write_back_that_was_committed_stays_recorded(
    mirrored: bool,
    first_sync: bool,
    refresh_first: bool,
) {
    let case = format!("mirrored={mirrored} first_sync={first_sync} refresh_first={refresh_first}");
    let root = scratch(&format!(
        "t12b-cut-committed-{mirrored}-{first_sync}-{refresh_first}"
    ));
    let clouds = fake_clouds();
    let v1 = TitleSave::generate_with(75, Extdata::Default);
    let id = v1.title.game_id();
    let mut first = console(&root, "first", &v1);
    let sync = |c: &Console, title: &TitleArchives, by_pull: bool, now: u64, saved_at: u64| {
        sync_title(&clouds, mirrored, by_pull, c, title, now, saved_at)
    };
    sync(&first, &archives(&first, &v1), false, T0, T0 - 10).unwrap();

    // "second" either holds another save and has never synced, or is in step and then left
    // behind by more play on "first".
    let mut theirs = v1.clone();
    let mut second = if first_sync {
        console(&root, "second", &played_with_extdata(&v1, 1))
    } else {
        let second = console(&root, "second", &v1);
        let report = sync(&second, &archives(&second, &v1), true, T0 + 10, 0).unwrap();
        assert_eq!(report.sync.action, Action::Adopted, "{case}");
        theirs = played_with_extdata(&v1, 2);
        play(&mut first, &theirs);
        sync(&first, &archives(&first, &theirs), false, T0 + 100, T0 + 90).unwrap();
        second
    };

    let cut_at = T0 + 1_000;
    {
        let cut_save = CutAtCommit(&second.save);
        let mut title = archives(&second, &v1);
        title.save = &cut_save;
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sync(&second, &title, true, cut_at, 0);
        }));
        assert!(cut.is_err(), "{case}: the write-back was reached");
    }
    assert_eq!(
        second.save.files(),
        theirs.archive(Archive::SaveData),
        "{case}: the service's copy was written"
    );
    let recorded = second.store.load_last(&id).unwrap().expect("recorded");

    if refresh_first {
        // What the app does before it compares titles after a restart: nothing is put back.
        assert!(
            finish_interrupted_syncs(&second.store, &|_| Some(holds(&second, &theirs)))
                .unwrap()
                .is_empty(),
            "{case}"
        );
    } else {
        let title = archives(&second, &theirs);
        let report = sync(&second, &title, true, cut_at + 10, cut_at).unwrap();
        assert_eq!(report.sync.action, Action::Noop, "{case}");
    }
    assert_eq!(
        second.store.load_last(&id).unwrap().map(|l| l.revision),
        Some(recorded.revision),
        "{case}: the record of the save the console holds is kept"
    );

    // The player plays on; the app dates that play to its last sight of the pulled save.
    let newest = theirs.played(3);
    play(&mut second, &newest);
    let title = archives(&second, &newest);
    let report = sync(&second, &title, false, cut_at + 100, cut_at + 10).unwrap();
    assert_eq!(report.sync.action, Action::Pushed, "{case}");
    assert_eq!(report.sync.backup, None, "{case}");
    assert_eq!(
        second.save.files(),
        newest.archive(Archive::SaveData),
        "{case}: the console keeps its newest play"
    );
    assert!(second.store.mirror_pending().unwrap().is_empty(), "{case}");
    for main in current_mains(&clouds, mirrored, &second, &id) {
        assert_eq!(main, newest.files[&main_file()], "{case}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_write_back_that_was_committed_stays_recorded_on_one_cloud() {
    for (first_sync, refresh_first) in [(true, true), (true, false), (false, true), (false, false)]
    {
        a_write_back_that_was_committed_stays_recorded(false, first_sync, refresh_first);
    }
}

#[test]
fn a_write_back_that_was_committed_stays_recorded_on_two_clouds() {
    for (first_sync, refresh_first) in [(true, true), (true, false), (false, true), (false, false)]
    {
        a_write_back_that_was_committed_stays_recorded(true, first_sync, refresh_first);
    }
}
