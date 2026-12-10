// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/core/tests/hub_publish.rs, MIT; see NOTICE): the copied-build layout, the newest-two
// pruning, the folder-supplied manifest checks and the hub-log rule. Changes here: the store is
// `<hub>/<app-id>/<os>/<build>/` with the gamefiles v1 `manifest.json` and `hub-build.json`.
#![cfg(feature = "hub")]

use save_relay::gamefiles::manifest;
use save_relay::gamefiles::HostOs;
use save_relay::hub::publish::{is_build_name, newest, publish, Published};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

const APP: &str = "demo-game";
const OS: HostOs = HostOs::Linux;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Folders(PathBuf);

impl Folders {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hub-publish-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folders {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A made-up player: an executable, a library folder and the hub's own logs a build never
/// carries.
fn install_folder(folders: &Folders, name: &str, big: usize, marker: u8) -> PathBuf {
    let root = folders.path(name);
    fs::create_dir_all(root.join("lib")).unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("player"), vec![marker; 1000]).unwrap();
    fs::write(root.join("lib/big.bin"), vec![marker; big]).unwrap();
    fs::write(root.join("logs/run.log"), b"a log").unwrap();
    root
}

fn app_os(hub: &Path) -> PathBuf {
    hub.join(APP).join("linux")
}

fn dir_empty_or_absent(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => true,
    }
}

fn write_file(dir: &Path, rel: &str, bytes: &[u8]) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// A folder-supplied manifest, as raw JSON so an unsafe path can be listed (the writer would
/// refuse it before this point).
fn write_manifest(dir: &Path, entries: &[(&str, u64, String)]) {
    let files: Vec<_> = entries
        .iter()
        .map(|(path, size, sha256)| {
            serde_json::json!({ "path": path, "size": size, "sha256": sha256 })
        })
        .collect();
    let doc = serde_json::json!({ "version": 1, "app_id": APP, "files": files });
    fs::write(dir.join("manifest.json"), doc.to_string()).unwrap();
}

fn files_of(published: &Published) -> Vec<String> {
    let bytes = fs::read(published.build_dir.join("manifest.json")).unwrap();
    manifest::parse(&bytes, APP)
        .unwrap()
        .files
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

/// Write a `published-at` into a build folder's `hub-build.json`, to rank it deterministically.
fn set_published_at(dir: &Path, at: u64) {
    fs::write(
        dir.join("hub-build.json"),
        format!("{{\"published-at\":{at}}}"),
    )
    .unwrap();
}

/// A build folder whose manifest does not parse: the hub must leave it alone.
fn broken_build(hub: &Path, name: &str, at: u64) {
    let dir = app_os(hub).join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), b"{not a manifest").unwrap();
    set_published_at(&dir, at);
}

/// Publish a valid build, then date it, so a test can rank it against another.
fn valid_build_at(hub: &Path, folders: &Folders, name: &str, marker: u8, at: u64) -> String {
    let install = install_folder(folders, name, 10, marker);
    let published = publish(hub, APP, OS, &install, None).unwrap();
    set_published_at(&published.build_dir, at);
    published.build_name
}

#[test]
fn publishing_writes_the_manifest_last_and_copies_the_files() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 10, 1);
    let hub = folders.path("hub");
    let published = publish(&hub, APP, OS, &install, None).unwrap();

    assert!(
        is_build_name(&published.build_name),
        "{}",
        published.build_name
    );
    assert_eq!(published.build_name.len(), 16);
    let expected = app_os(&hub).join(&published.build_name);
    assert_eq!(published.build_dir, expected);
    assert!(expected.join("manifest.json").is_file());
    assert!(expected.join("hub-build.json").is_file());
    assert_eq!(fs::read(expected.join("lib/big.bin")).unwrap(), vec![1; 10]);
    assert!(!expected.join("logs").exists());
    assert_eq!(published.files_total, 2);
    assert_eq!(published.bytes_total, 1010);
    assert!(published.pruned.is_empty());
    assert_eq!(files_of(&published), ["lib/big.bin", "player"]);

    let parsed = manifest::parse(&fs::read(expected.join("manifest.json")).unwrap(), APP).unwrap();
    assert_eq!(parsed.digest, published.manifest_digest);
}

#[test]
fn publishing_the_same_folder_twice_leaves_exactly_one_build_folder() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 10, 1);
    let hub = folders.path("hub");
    let first = publish(&hub, APP, OS, &install, None).unwrap();
    let record = first.build_dir.join("hub-build.json");
    let before = fs::read(&record).unwrap();

    let again = publish(&hub, APP, OS, &install, None).unwrap();
    assert_eq!(again.build_name, first.build_name);
    assert!(again.pruned.is_empty());
    let names: Vec<String> = fs::read_dir(app_os(&hub))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![first.build_name.clone()], "{names:?}");
    assert_eq!(
        fs::read(&record).unwrap(),
        before,
        "a republish changes nothing"
    );
}

#[test]
fn only_the_newest_two_builds_of_an_app_and_os_are_kept() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    let mut names = Vec::new();
    let mut last = None;
    for marker in 1..=3u8 {
        let install = install_folder(&folders, &format!("install{marker}"), 10, marker);
        let published = publish(&hub, APP, OS, &install, Some(&format!("build-{marker}"))).unwrap();
        names.push(published.build_name.clone());
        last = Some(published);
        thread::sleep(Duration::from_millis(20));
    }
    let last = last.unwrap();
    assert_eq!(last.pruned, [names[0].clone()]);
    assert!(!app_os(&hub).join(&names[0]).exists());
    assert!(app_os(&hub).join(&names[1]).exists());
    assert!(app_os(&hub).join(&names[2]).exists());
}

#[test]
fn newest_picks_the_newest_valid_build_and_skips_a_broken_one() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    let first = install_folder(&folders, "first", 10, 1);
    let older = publish(&hub, APP, OS, &first, None).unwrap();
    thread::sleep(Duration::from_millis(20));
    let second = install_folder(&folders, "second", 10, 2);
    let newer = publish(&hub, APP, OS, &second, None).unwrap();

    assert_eq!(
        newest(&hub, APP, OS).unwrap(),
        Some(newer.build_dir.clone())
    );
    // A broken newest manifest is skipped for the older one.
    fs::write(newer.build_dir.join("manifest.json"), b"{not a manifest").unwrap();
    assert_eq!(
        newest(&hub, APP, OS).unwrap(),
        Some(older.build_dir.clone())
    );
    // Another OS has nothing.
    assert_eq!(newest(&hub, APP, HostOs::Windows).unwrap(), None);
}

#[test]
fn unsafe_paths_are_refused_before_anything_is_copied() {
    for path in ["user/x", "root/config.ini", "../escape"] {
        let folders = Folders::new();
        let hub = folders.path("hub");
        let source = folders.path("source");
        fs::create_dir_all(&source).unwrap();
        write_manifest(&source, &[(path, 1, "0".repeat(64))]);
        let error = publish(&hub, APP, OS, &source, None).unwrap_err();
        assert!(dir_empty_or_absent(&app_os(&hub)), "{path}: {error}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_is_refused_before_anything_is_copied() {
    use std::os::unix::fs::symlink;

    let folders = Folders::new();
    let hub = folders.path("hub");
    let source = folders.path("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("real"), b"x").unwrap();
    symlink("real", source.join("link")).unwrap();

    let error = publish(&hub, APP, OS, &source, None).unwrap_err();
    assert!(error.to_string().contains("link"), "{error}");
    assert!(dir_empty_or_absent(&app_os(&hub)));
}

#[test]
fn a_folder_supplied_manifest_with_a_wrong_size_or_hash_fails_and_leaves_nothing() {
    // A wrong hash: the second file passes the pre-flight check and fails while copying.
    let folders = Folders::new();
    let hub = folders.path("hub");
    let source = folders.path("source");
    write_file(&source, "a", b"aaa");
    write_file(&source, "b", b"bbb");
    let good_a = manifest::sha256_file(&source.join("a")).unwrap();
    write_manifest(&source, &[("a", 3, good_a), ("b", 3, "0".repeat(64))]);
    let error = publish(&hub, APP, OS, &source, None).unwrap_err();
    assert!(error.to_string().contains("sha256"), "{error}");
    assert!(dir_empty_or_absent(&app_os(&hub)));

    // A wrong size.
    let folders = Folders::new();
    let hub = folders.path("hub");
    let source = folders.path("source");
    write_file(&source, "a", b"aaa");
    let good_a = manifest::sha256_file(&source.join("a")).unwrap();
    write_manifest(&source, &[("a", 4, good_a)]);
    let error = publish(&hub, APP, OS, &source, None).unwrap_err();
    assert!(error.to_string().contains("bytes"), "{error}");
    assert!(dir_empty_or_absent(&app_os(&hub)));
}

#[test]
fn a_build_id_with_unsafe_characters_never_becomes_the_folder_name() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 10, 1);
    let hub = folders.path("hub");
    let label = "my build/../nested name";
    let published = publish(&hub, APP, OS, &install, Some(label)).unwrap();

    assert!(
        is_build_name(&published.build_name),
        "{}",
        published.build_name
    );
    assert!(!published.build_name.contains('/') && !published.build_name.contains('.'));
    let parsed = manifest::parse(
        &fs::read(published.build_dir.join("manifest.json")).unwrap(),
        APP,
    )
    .unwrap();
    assert_eq!(parsed.build_id.as_deref(), Some(label));
}

#[test]
fn prune_never_touches_a_folder_it_did_not_name() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    let keep = app_os(&hub).join("keep-me");
    fs::create_dir_all(&keep).unwrap();
    fs::write(keep.join("notes.txt"), b"keep").unwrap();

    let mut names = Vec::new();
    for marker in 1..=3u8 {
        let install = install_folder(&folders, &format!("install{marker}"), 10, marker);
        let published = publish(&hub, APP, OS, &install, None).unwrap();
        names.push(published.build_name.clone());
        thread::sleep(Duration::from_millis(20));
    }
    assert!(keep.join("notes.txt").exists(), "a foreign folder survives");
    assert!(!app_os(&hub).join(&names[0]).exists());
}

#[test]
fn the_hubs_logs_never_appear_in_a_published_build() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 1000, 3);
    for (name, text) in [
        ("nx.log", "the hub's log"),
        ("nx.log.prev", "the hub's older log"),
        ("nx-20261202-210604-1234.log", "the hub's run"),
        ("notes.txt", "kept"),
    ] {
        fs::write(install.join(name), text).unwrap();
    }
    let hub = folders.path("hub");
    let published = publish(&hub, APP, OS, &install, None).unwrap();
    assert_eq!(files_of(&published), ["lib/big.bin", "notes.txt", "player"]);
    for name in [
        "nx.log",
        "nx.log.prev",
        "nx-20261202-210604-1234.log",
        "logs",
    ] {
        assert!(!published.build_dir.join(name).exists(), "{name}");
    }
}

#[test]
fn a_folder_supplied_manifest_listing_the_hubs_logs_is_refused() {
    for path in ["logs/a.log", "run.log", "archive.log.prev", "manifest.json"] {
        let folders = Folders::new();
        let hub = folders.path("hub");
        let source = folders.path("source");
        write_file(&source, path, b"x");
        write_manifest(&source, &[(path, 1, "0".repeat(64))]);
        let error = publish(&hub, APP, OS, &source, None).unwrap_err();
        assert!(dir_empty_or_absent(&app_os(&hub)), "{path}: {error}");
    }
}

#[test]
fn prune_counts_only_valid_builds_and_leaves_a_broken_folder_alone() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    // A broken folder older than every valid build: it must not use up one of the two slots.
    broken_build(&hub, "0000000000000000", 1);

    let mut names = Vec::new();
    for marker in 1..=3u8 {
        let install = install_folder(&folders, &format!("install{marker}"), 10, marker);
        let published = publish(&hub, APP, OS, &install, None).unwrap();
        names.push(published.build_name.clone());
        assert_eq!(published.pruned.len(), usize::from(marker == 3));
        if marker == 3 {
            assert_eq!(published.pruned, [names[0].clone()]);
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!app_os(&hub).join(&names[0]).exists());
    assert!(app_os(&hub).join(&names[1]).exists());
    assert!(app_os(&hub).join(&names[2]).exists());
    assert!(
        app_os(&hub)
            .join("0000000000000000/manifest.json")
            .is_file(),
        "a broken build folder is left alone"
    );
}

#[test]
fn prune_never_deletes_the_build_it_just_published() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    // Date the two older builds after the new one, so the just-published build ranks oldest.
    let future = u64::MAX / 2;
    let older = valid_build_at(&hub, &folders, "older", 1, future);
    let older_still = valid_build_at(&hub, &folders, "older-still", 2, future + 1);

    let install = install_folder(&folders, "just", 10, 3);
    let published = publish(&hub, APP, OS, &install, None).unwrap();

    assert!(
        app_os(&hub).join(&published.build_name).exists(),
        "the build just published is never deleted"
    );
    assert_eq!(published.pruned, vec![older.clone()]);
    assert!(app_os(&hub).join(&older_still).exists());
}

#[test]
fn prune_keeps_both_valid_builds_when_a_broken_folder_ranks_between_them() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    let old = valid_build_at(&hub, &folders, "old", 1, 10);
    // A broken folder newer than the old valid build: with two valid builds it must not cause a
    // valid build to be deleted.
    broken_build(&hub, "0000000000000000", 20);

    let install = install_folder(&folders, "new", 10, 2);
    let published = publish(&hub, APP, OS, &install, None).unwrap();

    assert!(app_os(&hub).join(&old).exists(), "a valid build is kept");
    assert!(app_os(&hub).join(&published.build_name).exists());
    assert!(published.pruned.is_empty(), "{:?}", published.pruned);
    assert!(app_os(&hub)
        .join("0000000000000000/manifest.json")
        .is_file());
}

#[test]
fn prune_keeps_the_two_newest_valid_builds_past_a_newer_broken_folder() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    let oldest = valid_build_at(&hub, &folders, "oldest", 1, 10);
    let previous = valid_build_at(&hub, &folders, "previous", 2, 20);
    // A broken folder newer than both valid builds: if it were counted it would take one of the
    // two kept slots and push out a valid build. It is left alone instead.
    broken_build(&hub, "0000000000000000", 30);

    let install = install_folder(&folders, "new", 10, 3);
    let published = publish(&hub, APP, OS, &install, None).unwrap();
    // Date the just-published build after the broken folder, so it is the newest valid build.
    set_published_at(&published.build_dir, 40);

    // The two newest valid builds stay: the one just published and the one before it.
    assert!(app_os(&hub).join(&published.build_name).exists());
    assert!(app_os(&hub).join(&previous).exists());
    // The oldest valid build is the one deleted, and the only name in `pruned`.
    assert_eq!(published.pruned, vec![oldest.clone()]);
    assert!(!app_os(&hub).join(&oldest).exists());
    // The broken folder still exists and is untouched.
    assert!(app_os(&hub).join("0000000000000000").is_dir());
    assert_eq!(
        fs::read(app_os(&hub).join("0000000000000000/manifest.json")).unwrap(),
        b"{not a manifest"
    );
}

#[test]
fn is_build_name_is_sixteen_lowercase_hex_only() {
    assert!(is_build_name("0123456789abcdef"));
    assert!(!is_build_name("0123456789ABCDEF"));
    assert!(!is_build_name("0123456789abcde"));
    assert!(!is_build_name("0123456789abcdef0"));
    assert!(!is_build_name("g123456789abcdef"));
    assert!(!is_build_name(""));
}

/// #600: a publish that fails while copying leaves the empty `<app-id>/<os>` and `<app-id>`
/// folders its `create_dir_all` made behind; it must remove the ones it created, and only those.
#[test]
fn a_failed_publish_removes_the_empty_folders_it_created() {
    let folders = Folders::new();
    let hub = folders.path("hub");
    // The hub root exists before the publish: only `<app-id>` and `<app-id>/<os>` are the
    // publish's own.
    fs::create_dir_all(&hub).unwrap();
    let source = folders.path("source");
    // Both files are plain and present, so the pre-flight passes and the copy itself fails on
    // the second file's hash: the failure happens after the folders above were made.
    write_file(&source, "a", b"aaa");
    write_file(&source, "b", b"bbb");
    let good_a = manifest::sha256_file(&source.join("a")).unwrap();
    write_manifest(&source, &[("a", 3, good_a), ("b", 3, "0".repeat(64))]);

    let error = publish(&hub, APP, OS, &source, None).unwrap_err();
    assert!(error.to_string().contains("sha256"), "{error}");
    assert!(
        !app_os(&hub).exists(),
        "a failed publish removes the empty <app-id>/<os> folder it created"
    );
    assert!(
        !hub.join(APP).exists(),
        "a failed publish removes the empty <app-id> folder it created"
    );
    assert!(hub.is_dir(), "the hub folder was there before and stays");

    // When `<app-id>` was already there (another OS's builds), only the `<os>` folder this
    // publish made goes; `<app-id>` and what it held stay.
    let other_os = hub.join(APP).join("windows");
    fs::create_dir_all(&other_os).unwrap();
    let error = publish(&hub, APP, OS, &source, None).unwrap_err();
    assert!(error.to_string().contains("sha256"), "{error}");
    assert!(
        !app_os(&hub).exists(),
        "the <os> folder this publish made stays"
    );
    assert!(
        other_os.is_dir(),
        "a folder the publish did not make was removed"
    );
}

/// #600: the staging name was deterministic (`.publishing-<build_name>`), so a second publish
/// of one build removed the first one's staging folder and copied into it. A staging folder
/// that is already there belongs to another publish: this one uses its own, unique per call,
/// and leaves the other alone.
#[test]
fn a_publish_leaves_another_publishs_staging_folder_alone() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 10, 4);
    let hub = folders.path("hub");
    // Learn the build name, then clear the hub so the next publish copies again.
    let build_name = publish(&hub, APP, OS, &install, None).unwrap().build_name;
    fs::remove_dir_all(&hub).unwrap();

    // Another publish of the same build, mid-copy under the old shared name.
    let other = app_os(&hub).join(format!(".publishing-{build_name}"));
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("player"), b"half a file").unwrap();

    let published = publish(&hub, APP, OS, &install, None).unwrap();
    assert_eq!(published.build_name, build_name);
    assert_eq!(
        fs::read(other.join("player")).unwrap(),
        b"half a file",
        "the other publish's staging folder was touched"
    );
    assert_eq!(
        fs::read(published.build_dir.join("player")).unwrap(),
        vec![4u8; 1000]
    );
    assert!(!published.build_dir.join("player").starts_with(&other));
    // Only this publish's own staging folder is gone: the build folder and the other one stay.
    let mut names: Vec<String> = fs::read_dir(app_os(&hub))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![format!(".publishing-{build_name}"), build_name.clone()],
        "{names:?}"
    );
}

/// #600: publishes of one build that start together each finish, with one build folder and no
/// staging folder left. With a shared staging name they removed or overwrote each other's files.
#[test]
fn publishes_of_one_build_started_together_all_finish() {
    const THREADS: usize = 4;
    let folders = Folders::new();
    // Big enough that the copies overlap.
    let install = install_folder(&folders, "install", 8 * 1024 * 1024, 9);
    for round in 0..3 {
        let hub = folders.path(&format!("hub-{round}"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let (hub, install, barrier) = (
                    hub.clone(),
                    install.clone(),
                    std::sync::Arc::clone(&barrier),
                );
                thread::spawn(move || {
                    barrier.wait();
                    publish(&hub, APP, OS, &install, None)
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("a publish panicked"))
            .collect();
        let names: Vec<String> = results
            .into_iter()
            .map(|result| result.expect("a publish failed").build_name)
            .collect();
        assert!(names.windows(2).all(|pair| pair[0] == pair[1]), "{names:?}");
        let left: Vec<String> = fs::read_dir(app_os(&hub))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec![names[0].clone()], "round {round}: {left:?}");
        let build = app_os(&hub).join(&names[0]);
        assert_eq!(
            fs::read(build.join("lib/big.bin")).unwrap().len(),
            8 * 1024 * 1024
        );
        assert!(build.join("manifest.json").is_file());
    }
}

/// #600: the code map says what a folder-supplied manifest does: files it does not list are not
/// copied, and `--build-id` is ignored.
#[test]
fn the_code_map_says_what_a_supplied_manifest_does() {
    let map = include_str!("../docs/code-map.md");
    let row = map
        .lines()
        .find(|line| line.starts_with("| `src/hub/publish.rs` |"))
        .expect("the code map has the hub publish row")
        .to_lowercase();
    assert!(row.contains("not copied"), "{row}");
    assert!(row.contains("--build-id"), "{row}");
    assert!(row.contains("ignored"), "{row}");
}

/// Backdate a folder's modified time by `by` (std only: open it and `set_modified`). On Windows a
/// directory handle needs FILE_FLAG_BACKUP_SEMANTICS (`0x0200_0000`) and write access.
fn backdate(dir: &Path, by: Duration) {
    let when = std::time::SystemTime::now() - by;
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000)
            .open(dir)
            .unwrap()
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(dir).unwrap();
    file.set_modified(when).unwrap();
}

/// #600 review: a `.publishing-*` folder left by a KILLED publish is removed by the next publish
/// once its last change is older than 24 hours; a fresh one may belong to a publish running now
/// and is kept.
#[test]
fn an_old_leftover_staging_folder_is_removed_and_a_fresh_one_is_kept() {
    let folders = Folders::new();
    let install = install_folder(&folders, "install", 10, 6);
    let hub = folders.path("hub");
    // A killed publish left these two staging folders in the app-and-OS folder.
    let old = app_os(&hub).join(".publishing-old");
    let fresh = app_os(&hub).join(".publishing-fresh");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("half"), b"half a file").unwrap();
    fs::create_dir_all(&fresh).unwrap();
    fs::write(fresh.join("half"), b"half a file").unwrap();
    backdate(&old, Duration::from_secs(48 * 60 * 60));

    let published = publish(&hub, APP, OS, &install, None).unwrap();

    assert!(
        !old.exists(),
        "a leftover older than 24 hours is removed by the next publish"
    );
    assert!(
        fresh.is_dir(),
        "a fresh leftover may belong to a publish running now"
    );
    assert!(published.build_dir.join("manifest.json").is_file());
}
