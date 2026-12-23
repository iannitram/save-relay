//! Pulling one 3DS title safely (SR-T12c, #620, and SR-X22, #730): the pull stages, commits once,
//! falls back to the second cloud when the primary is unreachable, and any failure (a write at any
//! byte, the commit, an unreachable service) leaves the console's archives as they were with
//! nothing staged behind. Invented titles and random bytes only.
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
use save_relay::mirror::Which;
use save_relay::oauth::{TokenSource, DROPBOX, GOOGLE};
use save_relay::platform::AppDirs;
use save_relay::remote::{MemoryRemote, Remote};
use save_relay::sync::Session;
use save_relay::threeds::layout::{Archive, ExtdataId, TitleId};
use save_relay_3ds::sync::{
    pull_title, pull_title_mirrored, push_title, push_title_mirrored, ConsoleCloud, FileInfo,
    SaveArchive, TitleArchives,
};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use support::MemArchive;
use threeds_fixtures::*;

const T0: u64 = 1_793_476_260;

/// An archive that fails once the shared `budget` of written bytes is used (`None` never fails),
/// after letting the first bytes of that write land, or at `commit` when `fail_commit` is set.
struct Flaky {
    inner: MemArchive,
    budget: Rc<Cell<Option<usize>>>,
    fail_commit: bool,
    reads: Cell<usize>,
    commits: Cell<usize>,
}

impl Flaky {
    fn new(
        files: BTreeMap<String, Vec<u8>>,
        budget: Rc<Cell<Option<usize>>>,
        fail_commit: bool,
    ) -> Flaky {
        Flaky {
            inner: MemArchive::new(files),
            budget,
            fail_commit,
            reads: Cell::new(0),
            commits: Cell::new(0),
        }
    }
}

impl SaveArchive for Flaky {
    fn list_files(&self) -> io::Result<Vec<FileInfo>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.list_files()
    }
    fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.read_file(rel)
    }
    fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
        if let Some(left) = self.budget.get() {
            if data.len() > left {
                self.inner.write_file(rel, &data[..left])?;
                self.budget.set(Some(0));
                return Err(io::Error::other("injected write failure"));
            }
            self.budget.set(Some(left - data.len()));
        }
        self.inner.write_file(rel, data)
    }
    fn delete_file(&self, rel: &str) -> io::Result<()> {
        self.inner.delete_file(rel)
    }
    fn commit(&self) -> io::Result<()> {
        if self.fail_commit {
            return Err(io::Error::other("injected commit failure"));
        }
        self.commits.set(self.commits.get() + 1);
        self.inner.commit()
    }
}

/// Every file cut to 24 bytes at most, so the byte sweep stays quick and still sees every offset.
fn small(mut save: TitleSave) -> TitleSave {
    for bytes in save.files.values_mut() {
        bytes.truncate(24);
    }
    save
}

fn session<'a>(remote: &'a dyn Remote, device: &str, now: u64) -> Session<'a> {
    Session {
        remote,
        layout: Layout::new("save-relay").unwrap(),
        device: device.into(),
        now,
    }
}

fn store(root: &Path, name: &str) -> LocalStore {
    LocalStore::new(AppDirs {
        config: root.join(name).join("config"),
        data: root.join(name).join("data"),
    })
}

/// One title on the service (pushed by "first"), and the empty archives of a console that has
/// never synced it.
struct World {
    root: PathBuf,
    remote: MemoryRemote,
    save: TitleSave,
    store: LocalStore,
    staging: PathBuf,
}

fn world(test: &str, seed: u64) -> World {
    let root = scratch(test);
    let remote = MemoryRemote::new();
    let save = small(TitleSave::generate_with(seed, Extdata::Default));
    let first_store = store(&root, "first");
    let first_save = MemArchive::new(save.archive(Archive::SaveData));
    let first_ext: Vec<(ExtdataId, MemArchive)> = save
        .extdata_ids()
        .into_iter()
        .map(|id| (id, MemArchive::new(save.archive(Archive::ExtData(id)))))
        .collect();
    let title = TitleArchives {
        title: save.title,
        name: save.name.clone(),
        save: &first_save,
        extdata: first_ext
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    push_title(
        &session(&remote, "first", T0),
        &first_store,
        &title,
        &root.join("first").join("staging"),
        T0 - 100,
    )
    .unwrap();
    World {
        store: store(&root, "second"),
        staging: root.join("second").join("staging"),
        root,
        remote,
        save,
    }
}

/// A pull on the console "second", whose archives are the given ones.
fn pull(
    w: &World,
    save: &Flaky,
    extdata: &[(ExtdataId, Flaky)],
    now: u64,
) -> save_relay::Result<save_relay::api::SyncReport> {
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    pull_title(
        &session(&w.remote, "second", now),
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
}

/// Empty archives for the console "second"; one byte budget is shared by all of them.
fn empty_archives(
    w: &World,
    budget: Option<usize>,
    fail_commit: bool,
) -> (Flaky, Vec<(ExtdataId, Flaky)>) {
    let budget = Rc::new(Cell::new(budget));
    (
        Flaky::new(BTreeMap::new(), budget.clone(), fail_commit),
        w.save
            .extdata_ids()
            .into_iter()
            .map(|id| (id, Flaky::new(BTreeMap::new(), budget.clone(), fail_commit)))
            .collect(),
    )
}

fn nothing_staged(w: &World) {
    nothing_staged_at(&w.staging, &w.root.join("second"));
}

fn nothing_staged_at(staging: &Path, second_root: &Path) {
    let left = if staging.exists() {
        walk(staging)
    } else {
        Vec::new()
    };
    assert!(left.is_empty(), "staging left behind: {left:?}");
    let under_second = if second_root.exists() {
        walk(second_root)
    } else {
        Vec::new()
    };
    assert!(
        !under_second.iter().any(|p| p.ends_with(".part")),
        ".part file left behind"
    );
}

#[test]
fn a_pull_writes_the_saved_files_commits_each_archive_once_and_stages_nothing_behind() {
    let w = world("t12c-success", 21);
    let (save, extdata) = empty_archives(&w, None, false);
    let report = pull(&w, &save, &extdata, T0 + 10).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(save.inner.files(), w.save.archive(Archive::SaveData));
    assert_eq!(save.commits.get(), 1, "one commit per archive");
    for (id, archive) in &extdata {
        assert_eq!(archive.inner.files(), w.save.archive(Archive::ExtData(*id)));
        assert_eq!(archive.commits.get(), 1, "one commit per archive");
    }
    nothing_staged(&w);
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_write_that_fails_at_any_byte_leaves_every_archive_as_it_was() {
    let w = world("t12c-sweep", 22);
    let total: usize = w.save.files.values().map(Vec::len).sum();
    assert!(total > 24, "the sweep needs more than one file");
    for n in 0..total {
        let (save, extdata) = empty_archives(&w, Some(n), false);
        assert!(
            pull(&w, &save, &extdata, T0 + 10).is_err(),
            "offset {n} should fail"
        );
        assert!(
            save.inner.files().is_empty(),
            "save data changed at offset {n}"
        );
        for (_, archive) in &extdata {
            assert!(
                archive.inner.files().is_empty(),
                "extdata changed at offset {n}"
            );
        }
        nothing_staged(&w);
    }
    // The failures changed nothing on the service or in the console's state: a clean pull works.
    let (save, extdata) = empty_archives(&w, None, false);
    assert_eq!(
        pull(&w, &save, &extdata, T0 + 20).unwrap().sync.action,
        Action::Pulled
    );
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_commit_that_fails_leaves_every_archive_as_it_was() {
    let w = world("t12c-commit", 23);
    let (save, extdata) = empty_archives(&w, None, true);
    assert!(pull(&w, &save, &extdata, T0 + 10).is_err());
    assert!(save.inner.files().is_empty());
    for (_, archive) in &extdata {
        assert!(archive.inner.files().is_empty());
    }
    nothing_staged(&w);
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn an_unreachable_service_touches_nothing() {
    let w = world("t12c-offline", 24);
    w.remote.set_reachable(false);
    let (save, extdata) = empty_archives(&w, None, false);
    let report = pull(&w, &save, &extdata, T0 + 10).unwrap();
    assert_eq!(report.sync.action, Action::Offline);
    assert!(save.inner.files().is_empty());
    nothing_staged(&w);
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_skip_listed_title_is_refused_before_any_archive_is_read_or_any_request_made() {
    let w = world("t12c-skip", 25);
    let listed = &save_relay_3ds::skip::SKIPPED[0];
    let (save, extdata) = empty_archives(&w, None, false);
    let before = w.remote.file_paths();
    let title = TitleArchives {
        title: TitleId::new(listed.title_id).unwrap(),
        name: w.save.name.clone(),
        save: &save,
        extdata: Vec::new(),
    };
    let error = pull_title(
        &session(&w.remote, "second", T0 + 10),
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
    .unwrap_err();
    match error {
        Error::Usage(text) => assert!(text.contains(listed.reason), "{text}"),
        other => panic!("expected Usage, got {other:?}"),
    }
    assert_eq!(save.reads.get(), 0, "nothing was read");
    assert_eq!(w.remote.file_paths(), before, "nothing was sent");
    assert!(extdata.iter().all(|(_, a)| a.reads.get() == 0));
    nothing_staged(&w);
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn preexisting_archive_files_are_restored_byte_for_byte_when_write_or_commit_fails() {
    struct OneShotFlaky {
        inner: MemArchive,
        budget: Rc<Cell<Option<usize>>>,
        fail_commit: bool,
        commits: Cell<usize>,
    }

    impl SaveArchive for OneShotFlaky {
        fn list_files(&self) -> io::Result<Vec<FileInfo>> {
            self.inner.list_files()
        }
        fn read_file(&self, rel: &str) -> io::Result<Vec<u8>> {
            self.inner.read_file(rel)
        }
        fn write_file(&self, rel: &str, data: &[u8]) -> io::Result<()> {
            if let Some(left) = self.budget.get() {
                if data.len() > left {
                    self.inner.write_file(rel, &data[..left])?;
                    // Trip once so rollback writes can restore the original archive bytes.
                    self.budget.set(None);
                    return Err(io::Error::other("injected mid-write failure"));
                }
                self.budget.set(Some(left - data.len()));
            }
            self.inner.write_file(rel, data)
        }
        fn delete_file(&self, rel: &str) -> io::Result<()> {
            self.inner.delete_file(rel)
        }
        fn commit(&self) -> io::Result<()> {
            if self.fail_commit {
                return Err(io::Error::other("injected commit failure"));
            }
            self.commits.set(self.commits.get() + 1);
            self.inner.commit()
        }
    }

    let w = world("t12c-preexisting", 26);
    let ext_id = w.save.extdata_ids()[0];

    let mut pre_save = BTreeMap::new();
    let save_key = w
        .save
        .archive(Archive::SaveData)
        .keys()
        .next()
        .unwrap()
        .clone();
    pre_save.insert(save_key, b"older-console-save-bytes".to_vec());
    pre_save.insert(
        "only_on_console.sav".into(),
        b"deleted-by-pull-must-restore".to_vec(),
    );

    let mut pre_ext = BTreeMap::new();
    let ext_key = w
        .save
        .archive(Archive::ExtData(ext_id))
        .keys()
        .next()
        .unwrap()
        .clone();
    pre_ext.insert(ext_key, b"older-console-extdata-bytes".to_vec());
    pre_ext.insert(
        "stale_ext.bin".into(),
        b"extdata-deleted-by-pull-must-restore".to_vec(),
    );

    let total: usize = w.save.files.values().map(Vec::len).sum();
    for n in 0..total {
        let budget = Rc::new(Cell::new(Some(n)));
        let save = OneShotFlaky {
            inner: MemArchive::new(pre_save.clone()),
            budget: budget.clone(),
            fail_commit: false,
            commits: Cell::new(0),
        };
        let ext = OneShotFlaky {
            inner: MemArchive::new(pre_ext.clone()),
            budget,
            fail_commit: false,
            commits: Cell::new(0),
        };
        let title = TitleArchives {
            title: w.save.title,
            name: w.save.name.clone(),
            save: &save,
            extdata: vec![(ext_id, &ext as &dyn SaveArchive)],
        };
        assert!(
            pull_title(
                &session(&w.remote, "second", T0 + 10),
                &w.store,
                &title,
                &w.staging,
                T0,
                false,
            )
            .is_err(),
            "offset {n} should fail"
        );
        assert_eq!(save.inner.files(), pre_save, "save restored at offset {n}");
        assert_eq!(ext.inner.files(), pre_ext, "extdata restored at offset {n}");
        assert_eq!(save.commits.get(), 0);
        assert_eq!(ext.commits.get(), 0);
        nothing_staged(&w);
    }

    // Also test commit failing on extdata after save's commit already succeeded.
    let save = OneShotFlaky {
        inner: MemArchive::new(pre_save.clone()),
        budget: Rc::new(Cell::new(None)),
        fail_commit: false,
        commits: Cell::new(0),
    };
    let ext = OneShotFlaky {
        inner: MemArchive::new(pre_ext.clone()),
        budget: Rc::new(Cell::new(None)),
        fail_commit: true,
        commits: Cell::new(0),
    };
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: vec![(ext_id, &ext as &dyn SaveArchive)],
    };
    assert!(pull_title(
        &session(&w.remote, "second", T0 + 15),
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
    .is_err());
    assert_eq!(save.inner.files(), pre_save);
    assert_eq!(ext.inner.files(), pre_ext);
    assert_eq!(ext.commits.get(), 0);
    nothing_staged(&w);

    std::fs::remove_dir_all(&w.root).unwrap();
}

struct MirroredWorld {
    root: PathBuf,
    dropbox_fake: Arc<FakeDropbox>,
    drive_fake: Arc<FakeDrive>,
    dropbox: Dropbox,
    drive: Drive,
    save: TitleSave,
    store: LocalStore,
    staging: PathBuf,
}

#[allow(clippy::arc_with_non_send_sync)]
fn mirrored_world(test: &str, seed: u64) -> MirroredWorld {
    let root = scratch(test);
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

    let save = small(TitleSave::generate_with(seed, Extdata::Default));
    let first_store = store(&root, "first");
    let first_save = MemArchive::new(save.archive(Archive::SaveData));
    let first_ext: Vec<(ExtdataId, MemArchive)> = save
        .extdata_ids()
        .into_iter()
        .map(|id| (id, MemArchive::new(save.archive(Archive::ExtData(id)))))
        .collect();
    let title = TitleArchives {
        title: save.title,
        name: save.name.clone(),
        save: &first_save,
        extdata: first_ext
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let lay = Layout::new("save-relay").unwrap();
    let pair = ConsoleCloud::Dropbox.pair(&dropbox, &drive).unwrap();
    push_title_mirrored(
        &pair,
        &lay,
        "first",
        T0,
        &first_store,
        &title,
        &root.join("first").join("staging"),
        T0 - 100,
    )
    .unwrap();

    MirroredWorld {
        store: store(&root, "second"),
        staging: root.join("second").join("staging"),
        root,
        dropbox_fake,
        drive_fake,
        dropbox,
        drive,
        save,
    }
}

fn empty_mirrored_archives(
    w: &MirroredWorld,
    budget: Option<usize>,
    fail_commit: bool,
) -> (Flaky, Vec<(ExtdataId, Flaky)>) {
    let budget = Rc::new(Cell::new(budget));
    (
        Flaky::new(BTreeMap::new(), budget.clone(), fail_commit),
        w.save
            .extdata_ids()
            .into_iter()
            .map(|id| (id, Flaky::new(BTreeMap::new(), budget.clone(), fail_commit)))
            .collect(),
    )
}

#[test]
fn primary_down_on_mirrored_pull_is_served_by_secondary() {
    let w = mirrored_world("x22-pull-fallback", 71);
    w.dropbox_fake.set_reachable(false);

    let (save, extdata) = empty_mirrored_archives(&w, None, false);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let lay = Layout::new("save-relay").unwrap();
    let pair = ConsoleCloud::Dropbox.pair(&w.dropbox, &w.drive).unwrap();
    let out = pull_title_mirrored(
        &pair,
        &lay,
        "second",
        T0 + 10,
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
    .unwrap();

    assert_eq!(out.report.sync.action, Action::Pulled);
    assert_eq!(out.served_by, Which::Secondary);
    assert_eq!(out.pending, vec![Which::Primary]);
    assert_eq!(save.inner.files(), w.save.archive(Archive::SaveData));
    assert_eq!(save.commits.get(), 1);
    for (id, archive) in &extdata {
        assert_eq!(archive.inner.files(), w.save.archive(Archive::ExtData(*id)));
        assert_eq!(archive.commits.get(), 1);
    }
    nothing_staged_at(&w.staging, &w.root.join("second"));

    // Both clouds down touches no archive and leaves nothing staged.
    w.drive_fake.set_reachable(false);
    let (offline_save, offline_ext) = empty_mirrored_archives(&w, None, false);
    let offline_title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &offline_save,
        extdata: offline_ext
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let offline = pull_title_mirrored(
        &pair,
        &lay,
        "second",
        T0 + 20,
        &w.store,
        &offline_title,
        &w.staging,
        T0,
        false,
    )
    .unwrap();
    assert_eq!(offline.report.sync.action, Action::Offline);
    assert!(offline_save.inner.files().is_empty());
    nothing_staged_at(&w.staging, &w.root.join("second"));

    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn mirrored_pull_write_byte_sweep_and_commit_failure_leave_no_partial_save() {
    let w = mirrored_world("x22-pull-sweep", 72);
    let total: usize = w.save.files.values().map(Vec::len).sum();
    assert!(total > 24, "the sweep needs more than one file");
    let lay = Layout::new("save-relay").unwrap();
    let pair = ConsoleCloud::Dropbox.pair(&w.dropbox, &w.drive).unwrap();

    // Test with primary down so even fallback pulls through secondary restore cleanly at every byte.
    w.dropbox_fake.set_reachable(false);
    for n in 0..total {
        let (save, extdata) = empty_mirrored_archives(&w, Some(n), false);
        let title = TitleArchives {
            title: w.save.title,
            name: w.save.name.clone(),
            save: &save,
            extdata: extdata
                .iter()
                .map(|(id, a)| (*id, a as &dyn SaveArchive))
                .collect(),
        };
        assert!(
            pull_title_mirrored(
                &pair,
                &lay,
                "second",
                T0 + 10,
                &w.store,
                &title,
                &w.staging,
                T0,
                false,
            )
            .is_err(),
            "offset {n} should fail"
        );
        assert!(
            save.inner.files().is_empty(),
            "save data changed at offset {n}"
        );
        for (_, archive) in &extdata {
            assert!(
                archive.inner.files().is_empty(),
                "extdata changed at offset {n}"
            );
        }
        assert!(w.store.mirror_pending().unwrap().is_empty());
        nothing_staged_at(&w.staging, &w.root.join("second"));
    }

    // Commit failure with both clouds up also leaves every archive untouched.
    w.dropbox_fake.set_reachable(true);
    let (save, extdata) = empty_mirrored_archives(&w, None, true);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    assert!(pull_title_mirrored(
        &pair,
        &lay,
        "second",
        T0 + 15,
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
    .is_err());
    assert!(save.inner.files().is_empty());
    for (_, archive) in &extdata {
        assert!(archive.inner.files().is_empty());
    }
    nothing_staged_at(&w.staging, &w.root.join("second"));

    // Clean mirrored pull succeeds afterwards.
    let (save, extdata) = empty_mirrored_archives(&w, None, false);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let clean = pull_title_mirrored(
        &pair,
        &lay,
        "second",
        T0 + 20,
        &w.store,
        &title,
        &w.staging,
        T0,
        false,
    )
    .unwrap();
    assert_eq!(clean.report.sync.action, Action::Pulled);
    assert_eq!(clean.served_by, Which::Primary);
    assert_eq!(save.inner.files(), w.save.archive(Archive::SaveData));
    assert_eq!(save.commits.get(), 1);
    for (id, archive) in &extdata {
        assert_eq!(archive.inner.files(), w.save.archive(Archive::ExtData(*id)));
        assert_eq!(archive.commits.get(), 1);
    }
    nothing_staged_at(&w.staging, &w.root.join("second"));

    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_pull_over_play_not_yet_synced_uploads_it_and_replaces_nothing() {
    let w = world("t12c-unsynced", 41);
    let (save, extdata) = empty_archives(&w, None, false);
    pull(&w, &save, &extdata, T0 + 10).unwrap();
    save.write_file("main", b"unsynced play").unwrap();
    let report = pull(&w, &save, &extdata, T0 + 20).unwrap();
    assert_eq!(report.sync.action, Action::Pushed);
    assert_eq!(save.inner.files()["main"], b"unsynced play".to_vec());
}

#[test]
fn a_pull_onto_extdata_with_no_save_data_file_pulls_and_keeps_what_it_replaces() {
    let w = world("t12c-extdata-only", 42);
    let (save, extdata) = empty_archives(&w, None, false);
    let (ext_id, ext) = &extdata[0];
    let (pulled_path, pulled_bytes) = w
        .save
        .archive(Archive::ExtData(*ext_id))
        .into_iter()
        .next()
        .unwrap();
    // One file the pull deletes, one it replaces, and one it writes the same bytes over.
    ext.write_file("made-by-the-system", b"only here").unwrap();
    let mut other = pulled_bytes.clone();
    other.push(0x5a);
    ext.write_file(&pulled_path, &other).unwrap();

    let report = pull(&w, &save, &extdata, T0 + 10).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(ext.inner.files(), w.save.archive(Archive::ExtData(*ext_id)));

    let id = w.save.title.game_id();
    let copies = w.store.safety_copies(&id).unwrap();
    assert_eq!(copies.len(), 1, "one safety copy");
    assert_eq!(
        report.safety_copy.as_deref(),
        Some(copies[0].display().to_string().as_str())
    );
    let kept = copies[0].join("extdata").join(ext_id.to_string());
    assert_eq!(
        std::fs::read(kept.join("made-by-the-system")).unwrap(),
        b"only here".to_vec()
    );
    let mut kept_replaced = kept.clone();
    kept_replaced.extend(pulled_path.split('/'));
    assert_eq!(std::fs::read(kept_replaced).unwrap(), other);

    // Now in step: a second pull replaces nothing and keeps nothing more.
    let again = pull(&w, &save, &extdata, T0 + 20).unwrap();
    assert_eq!(again.sync.action, Action::Noop);
    assert_eq!(w.store.safety_copies(&id).unwrap().len(), 1);
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_pull_onto_extdata_the_pulled_save_already_matches_keeps_no_safety_copy() {
    let w = world("t12c-extdata-same", 43);
    let (save, extdata) = empty_archives(&w, None, false);
    for (id, archive) in &extdata {
        for (path, bytes) in w.save.archive(Archive::ExtData(*id)) {
            archive.write_file(&path, &bytes).unwrap();
        }
    }
    let report = pull(&w, &save, &extdata, T0 + 10).unwrap();
    assert_eq!(report.sync.action, Action::Pulled);
    assert_eq!(report.safety_copy, None);
    let id = w.save.title.game_id();
    assert!(w.store.safety_copies(&id).unwrap().is_empty());
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_mirrored_pull_with_the_primary_down_keeps_play_not_yet_synced() {
    let w = mirrored_world("x22-pull-unsynced", 73);
    let pair = ConsoleCloud::Dropbox.pair(&w.dropbox, &w.drive).unwrap();
    let lay = Layout::new("save-relay").unwrap();
    let (save, extdata) = empty_mirrored_archives(&w, None, false);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let run = |now| {
        pull_title_mirrored(
            &pair, &lay, "second", now, &w.store, &title, &w.staging, T0, false,
        )
        .unwrap()
    };
    assert_eq!(run(T0 + 10).report.sync.action, Action::Pulled);
    save.write_file("main", b"unsynced play").unwrap();
    w.dropbox_fake.set_reachable(false);
    let out = run(T0 + 20);
    assert_eq!(out.served_by, Which::Secondary);
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(save.inner.files()["main"], b"unsynced play".to_vec());
}

/// The revision `cloud`'s `state.json` names for the world's title.
fn revision_on(cloud: &dyn Remote, w: &MirroredWorld) -> u64 {
    let lay = Layout::new("save-relay").unwrap();
    let (bytes, _) = cloud.get(&lay.state_path(&w.save.title.game_id())).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    state["revision"].as_u64().unwrap()
}

#[test]
fn a_mirrored_pull_that_uploads_brings_the_second_cloud_level() {
    let w = mirrored_world("x22-pull-upload-level", 74);
    let pair = ConsoleCloud::Dropbox.pair(&w.dropbox, &w.drive).unwrap();
    let lay = Layout::new("save-relay").unwrap();
    let (save, extdata) = empty_mirrored_archives(&w, None, false);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let run = |now| {
        pull_title_mirrored(
            &pair, &lay, "second", now, &w.store, &title, &w.staging, T0, false,
        )
        .unwrap()
    };
    assert_eq!(run(T0 + 10).report.sync.action, Action::Pulled);
    let before = revision_on(&w.dropbox, &w);

    save.write_file("main", b"unsynced play").unwrap();
    let out = run(T0 + 20);
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.served_by, Which::Primary);
    assert!(out.pending.is_empty(), "{:?}", out.pending);
    assert!(w.store.mirror_pending().unwrap().is_empty());
    assert_eq!(revision_on(&w.dropbox, &w), before + 1);
    assert_eq!(revision_on(&w.drive, &w), before + 1, "the second cloud");

    // The primary goes away: the second cloud must not hand the older save back.
    w.dropbox_fake.set_reachable(false);
    let out = run(T0 + 30);
    assert_eq!(out.served_by, Which::Secondary);
    assert_eq!(out.report.sync.action, Action::Noop);
    assert_eq!(save.inner.files()["main"], b"unsynced play".to_vec());
    std::fs::remove_dir_all(&w.root).unwrap();
}

#[test]
fn a_mirrored_pull_that_uploads_with_the_second_cloud_down_records_it_as_behind() {
    let w = mirrored_world("x22-pull-upload-behind", 75);
    let pair = ConsoleCloud::Dropbox.pair(&w.dropbox, &w.drive).unwrap();
    let lay = Layout::new("save-relay").unwrap();
    let (save, extdata) = empty_mirrored_archives(&w, None, false);
    let title = TitleArchives {
        title: w.save.title,
        name: w.save.name.clone(),
        save: &save,
        extdata: extdata
            .iter()
            .map(|(id, a)| (*id, a as &dyn SaveArchive))
            .collect(),
    };
    let run = |now| {
        pull_title_mirrored(
            &pair, &lay, "second", now, &w.store, &title, &w.staging, T0, false,
        )
        .unwrap()
    };
    assert_eq!(run(T0 + 10).report.sync.action, Action::Pulled);
    save.write_file("main", b"unsynced play").unwrap();
    w.drive_fake.set_reachable(false);
    let out = run(T0 + 20);
    assert_eq!(out.report.sync.action, Action::Pushed);
    assert_eq!(out.pending, vec![Which::Secondary]);
    assert_eq!(
        w.store.mirror_pending().unwrap(),
        vec![w.save.title.game_id()]
    );
    std::fs::remove_dir_all(&w.root).unwrap();
}
