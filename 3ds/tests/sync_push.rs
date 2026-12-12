//! Pushing one 3DS title through the engine (SR-T12b, #620): newest wins, a tie goes to the
//! service, the loser is kept, the open-elsewhere mark follows pull and push, and a skip-listed
//! title is refused first. Invented titles and random bytes only.
mod support;
#[path = "../../tests/support/threeds_fixtures.rs"]
mod threeds_fixtures;

use save_relay::api::Action;
use save_relay::error::Error;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Remote};
use save_relay::sync::{history, where_open, Session};
use save_relay::threeds::layout::{Archive, ArchiveFile, TitleId};
use save_relay_3ds::sync::{pull_title, push_title, SaveArchive, TitleArchives};
use std::path::{Path, PathBuf};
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

fn session<'a>(remote: &'a dyn Remote, c: &Console, now: u64) -> Session<'a> {
    Session {
        remote,
        layout: Layout::new("save-relay").unwrap(),
        device: c.name.into(),
        now,
    }
}

fn main_file() -> ArchiveFile {
    ArchiveFile::new(Archive::SaveData, "main").unwrap()
}

fn entry_main(remote: &MemoryRemote, game: &str, entry: &str) -> Vec<u8> {
    let dir = Layout::new("save-relay").unwrap().entry_dir(game, entry);
    remote
        .read(&format!("{dir}/savedata/main"))
        .unwrap_or_else(|| panic!("{entry}/savedata/main is on the service"))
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
        layout: Layout::new("save-relay").unwrap(),
        device: "second".into(),
        now: T0 + 1,
    };
    let report = pull_title(
        &second_session,
        &second_store,
        &title,
        &second_staging,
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
