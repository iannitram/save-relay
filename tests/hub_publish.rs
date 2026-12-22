// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
// (crates/core/tests/hub_publish.rs, MIT; see NOTICE): the copied-build layout, the newest-two
// pruning, the folder-supplied manifest checks, the hub-log rule, and the `HubHost` pairing,
// request-record, multi-listener, off-network refusal and unarmed-pairing tests (lines 324-488,
// 576-608), plus 33rd-connection cap, <1s stop with 32 silent connections and mDNS goodbye tests
// (#526). Changes here: the store is `<hub>/<app-id>/<os>/<build>/` with the gamefiles v1
// `manifest.json` and `hub-build.json`, keys sit in `CredentialStore`, and `HubHost` takes a
// pluggable `FilesHandler`.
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

mod hub_host_tests {
    use super::*;
    use save_relay::creds::MemoryStore;
    use save_relay::error::{Error, PairFailure};
    use save_relay::hub::channel::{handshake_peer, ChannelWire};
    use save_relay::hub::files::{pull_hub, serve_files, FilesWire, PullOptions, PullOutcome};
    use save_relay::hub::host::{
        FilesHandler, HostConfig, HubHost, RequestHook, RequestRecord, MAX_CONNECTIONS,
        MAX_CONNECTIONS_PER_ADDRESS,
    };
    use save_relay::hub::pair::PairWire;
    use save_relay::hub::peers::{
        find_peer, read_hub, read_peers, remember_peer, HubPeers, Peer, RememberedHub,
    };
    use save_relay::hub::service::{connect, pair_hub, Operation, RouteWire};
    use save_relay::hub::stream::Stream;
    use std::io::{self, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    const FILES_TAG: &[u8] = b"test-files/v1";

    /// A `FilesHandler` over the sealed transfer channel that serves the newest published build's
    /// `lib/big.bin` bytes to the paired device.
    fn published_files_handler(hub_root: PathBuf, app_id: &'static str) -> FilesHandler {
        Arc::new(
            move |stream: &mut dyn Stream, peer: &Peer, target: HostOs| {
                let wire = ChannelWire::for_app(app_id);
                let mut channel = handshake_peer(stream, &wire, peer, target.token(), true)?;
                let req = channel.receive(stream, FILES_TAG, 64)?;
                if req != b"pull" {
                    return Err(Error::Hub("unexpected files request".into()));
                }
                let build_dir = newest(&hub_root, app_id, target)?
                    .ok_or_else(|| Error::Hub("no published build".into()))?;
                let payload = fs::read(build_dir.join("lib/big.bin"))
                    .map_err(|_| Error::Hub("read failed".into()))?;
                channel.send(stream, FILES_TAG, payload)
            },
        )
    }

    fn pull_published_big_bin(
        addr: SocketAddr,
        client_dir: &Path,
        client_store: &MemoryStore,
        device: &str,
        hub_name: &str,
        target: HostOs,
    ) -> save_relay::Result<Vec<u8>> {
        let route_wire = RouteWire::for_app(APP);
        let channel_wire = ChannelWire::for_app(APP);
        let peer = find_peer(client_dir, client_store, APP, hub_name)?
            .ok_or_else(|| Error::Hub("hub is not paired".into()))?;
        let mut stream = connect(addr, &route_wire, Operation::Files, device, target)?;
        stream.configure_transfer()?;
        let mut channel = handshake_peer(&mut stream, &channel_wire, &peer, target.token(), false)?;
        channel.send(&mut stream, FILES_TAG, b"pull".to_vec())?;
        channel.receive(&mut stream, FILES_TAG, 1024 * 1024)
    }

    /// One pairing attempt at `addr`: the device presses Codes match, the hub's owner answers
    /// `owner_accepts`. Returns the device's outcome and the six digits both screens showed.
    fn pair_attempt(
        host: &HubHost,
        addr: SocketAddr,
        client_dir: &Path,
        client_store: &MemoryStore,
        device: &str,
        target: HostOs,
        owner_accepts: bool,
    ) -> (save_relay::Result<()>, String) {
        let route_wire = RouteWire::for_app(APP);
        let pair_wire = PairWire::for_app(APP);
        let peers = HubPeers {
            hub_dir: client_dir,
            store: client_store,
            app: APP,
        };
        thread::scope(|s| {
            let owner = s.spawn(|| {
                let waiting = host
                    .wait_for_pairing(Duration::from_secs(10))
                    .expect("no device waited on the hub");
                assert_eq!(waiting.device, device);
                assert!(host.answer_pairing(waiting.id, owner_accepts));
                waiting.digits
            });
            let mut shown = String::new();
            let result = pair_hub(
                addr,
                &route_wire,
                &pair_wire,
                device,
                target,
                "hub",
                &peers,
                |digits| {
                    shown = digits.to_owned();
                    Ok(true)
                },
            );
            assert_eq!(owner.join().unwrap(), shown, "the two screens differ");
            (result, shown)
        })
    }

    fn wait_for_records(records: &Arc<Mutex<Vec<String>>>, count: usize) -> Vec<String> {
        let start = Instant::now();
        loop {
            let lines = records.lock().unwrap().clone();
            if lines.len() >= count {
                return lines;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for {count} records; got {lines:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_active(host: &HubHost, expected: usize) {
        let start = Instant::now();
        while host.active_connections() != expected {
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "expected {expected} active connections, got {}",
                host.active_connections()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_hub_shows_the_waiting_device_refuses_not_mine_pairs_on_codes_match_and_serves_files() {
        let folders = Folders::new();
        let install = install_folder(&folders, "install", 200_000, 7);
        let hub_dir = folders.path("hub");
        publish(&hub_dir, APP, HostOs::Macos, &install, None).unwrap();

        let host_store = Arc::new(MemoryStore::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Macos],
                hub_dir: hub_dir.clone(),
                store: Arc::clone(&host_store) as _,
                files: Some(published_files_handler(hub_dir.clone(), APP)),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        assert!(host.status().pairing);
        assert_eq!(host.status().waiting, None);
        assert_eq!(host.status().served, 0);

        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();

        // Not mine on the hub refuses pairing with PairFailure::Mismatch and records nothing.
        let (refused, digits) = pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Macos,
            false,
        );
        assert_eq!(refused.unwrap_err(), Error::Pairing(PairFailure::Mismatch));
        assert_eq!(digits.len(), 6);
        assert!(digits.bytes().all(|b| b.is_ascii_digit()));
        assert!(read_peers(&client_dir, &client_store, APP)
            .unwrap()
            .is_empty());
        assert!(read_peers(&hub_dir.join(APP), &*host_store, APP)
            .unwrap()
            .is_empty());

        // Codes match pairs the device and remembers the hub.
        pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Macos,
            true,
        )
        .0
        .unwrap();
        assert_eq!(
            read_peers(&client_dir, &client_store, APP).unwrap(),
            ["hub"]
        );
        assert_eq!(
            read_hub(&client_dir).unwrap(),
            Some(RememberedHub {
                name: "hub".into(),
                address: host.address().to_string(),
            })
        );
        assert_eq!(host.status().waiting, None);
        assert_eq!(
            read_peers(&hub_dir.join(APP), &*host_store, APP).unwrap(),
            ["phone"]
        );

        let served_after_pair = host.status().served;
        assert_eq!(served_after_pair, 1);

        let pulled = pull_published_big_bin(
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            "hub",
            HostOs::Macos,
        )
        .unwrap();
        assert_eq!(pulled, vec![7u8; 200_000]);

        // Unserved target OS is refused cleanly and increments last_error instead of served.
        let wrong_os = pull_published_big_bin(
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            "hub",
            HostOs::Windows,
        );
        assert!(wrong_os.is_err());

        let start = Instant::now();
        while host.status().served < served_after_pair + 1 || host.status().last_error.is_none() {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.status().served, 2);
        assert_eq!(host.status().last_error.as_deref(), Some("hub"));
        host.stop();
    }

    #[test]
    fn a_hub_reports_each_request_as_one_line_without_the_pairing_digits() {
        let folders = Folders::new();
        let install = install_folder(&folders, "install", 200_000, 7);
        let hub_dir = folders.path("hub");
        publish(&hub_dir, APP, HostOs::Macos, &install, None).unwrap();

        let records = Arc::new(Mutex::new(Vec::new()));
        let sink: RequestHook = {
            let records = Arc::clone(&records);
            Arc::new(move |record: &RequestRecord| {
                records.lock().unwrap().push(record.to_string());
            })
        };
        let host_store = Arc::new(MemoryStore::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Macos],
                hub_dir: hub_dir.clone(),
                store: host_store,
                files: Some(published_files_handler(hub_dir, APP)),
                pair: true,
                announce: false,
                on_request: Some(sink),
            },
        )
        .unwrap();

        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();
        let (refused, wrong) = pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Macos,
            false,
        );
        assert!(refused.is_err());
        let (paired, code) = pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Macos,
            true,
        );
        paired.unwrap();
        let pulled = pull_published_big_bin(
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            "hub",
            HostOs::Macos,
        )
        .unwrap();
        assert_eq!(pulled.len(), 200_000);

        let lines = wait_for_records(&records, 3);
        assert!(
            lines.iter().any(|line| line.starts_with("hub: 127.0.0.1:")
                && line.contains(" unpaired pair sent ")
                && line.contains(" s: failed (hub: ")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("hub: 127.0.0.1:")
                && line.contains(" phone pair sent ")
                && line.ends_with(" s: ok")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("hub: 127.0.0.1:")
                && line.contains(" phone files sent ")
                && line.ends_with(" s: ok")),
            "{lines:?}"
        );
        for line in &lines {
            assert!(!line.contains(&code), "pairing digits leaked: {line}");
            assert!(!line.contains(&wrong), "pairing digits leaked: {line}");
        }
        host.stop();
    }

    #[test]
    fn a_hub_serves_a_pairing_on_the_second_listener_just_like_the_first() {
        let folders = Folders::new();
        let install = install_folder(&folders, "install", 100_000, 4);
        let hub_dir = folders.path("hub");
        publish(&hub_dir, APP, HostOs::Macos, &install, None).unwrap();

        let lan = TcpListener::bind("127.0.0.1:0").unwrap();
        let tailnet = TcpListener::bind("127.0.0.1:0").unwrap();
        let tailnet_address = tailnet.local_addr().unwrap();
        let host = HubHost::start(
            vec![lan, tailnet],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Macos],
                hub_dir: hub_dir.clone(),
                store: Arc::new(MemoryStore::new()),
                files: Some(published_files_handler(hub_dir, APP)),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        assert_eq!(host.addresses().len(), 2);
        assert_eq!(host.address(), host.addresses()[0]);
        assert_eq!(host.addresses()[1], tailnet_address);

        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();
        pair_attempt(
            &host,
            tailnet_address,
            &client_dir,
            &client_store,
            "phone",
            HostOs::Macos,
            true,
        )
        .0
        .unwrap();
        assert_eq!(
            read_peers(&client_dir, &client_store, APP).unwrap(),
            ["hub"]
        );
        let pulled = pull_published_big_bin(
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            "hub",
            HostOs::Macos,
        )
        .unwrap();
        assert_eq!(pulled, vec![4u8; 100_000]);
        host.stop();
    }

    #[test]
    fn a_hub_refuses_empty_or_off_network_listeners() {
        let folders = Folders::new();
        let make_config = || HostConfig {
            app_id: APP.into(),
            name: "hub".into(),
            targets: vec![HostOs::Macos],
            hub_dir: folders.path("hub"),
            store: Arc::new(MemoryStore::new()),
            files: None,
            pair: true,
            announce: false,
            on_request: None,
        };

        let empty = HubHost::start(Vec::new(), make_config());
        assert!(matches!(empty, Err(error) if error.code() == "hub"));

        if let Ok(listener) = TcpListener::bind("0.0.0.0:0") {
            let result = HubHost::start(vec![listener], make_config());
            assert!(matches!(result, Err(error) if error.code() == "hub"));
        }
        if let Ok(listener) = TcpListener::bind("[::]:0") {
            let result = HubHost::start(vec![listener], make_config());
            assert!(matches!(result, Err(error) if error.code() == "hub"));
        }
    }

    #[test]
    fn a_hub_without_pairing_armed_tells_the_device_so() {
        let folders = Folders::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Macos],
                hub_dir: folders.path("hub"),
                store: Arc::new(MemoryStore::new()),
                files: None,
                pair: false,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        assert!(!host.status().pairing);

        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();
        let peers = HubPeers {
            hub_dir: &client_dir,
            store: &client_store,
            app: APP,
        };
        let result = pair_hub(
            host.address(),
            &RouteWire::for_app(APP),
            &PairWire::for_app(APP),
            "phone",
            HostOs::Macos,
            "hub",
            &peers,
            |_| panic!("no digits are shown when pairing is off"),
        );
        assert_eq!(result.unwrap_err(), Error::Pairing(PairFailure::Closed));
        host.stop();
    }

    #[test]
    fn every_window_of_one_run_gives_new_attempt_ids_and_an_old_answer_reaches_no_later_attempt() {
        let folders = Folders::new();
        let host_store = Arc::new(MemoryStore::new());
        let host = HubHost::start(
            vec![TcpListener::bind("127.0.0.1:0").unwrap()],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: folders.path("hub"),
                store: Arc::clone(&host_store) as _,
                files: None,
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();

        // One attempt per window: a success spends it, so the next device gets a new window.
        let mut ids = Vec::new();
        for device in ["phone", "tablet", "handheld"] {
            let client_dir = folders.path(device);
            let client_store = MemoryStore::new();
            thread::scope(|s| {
                let attempt = s.spawn(|| {
                    let peers = HubPeers {
                        hub_dir: &client_dir,
                        store: &client_store,
                        app: APP,
                    };
                    pair_hub(
                        host.address(),
                        &RouteWire::for_app(APP),
                        &PairWire::for_app(APP),
                        device,
                        HostOs::Linux,
                        "hub",
                        &peers,
                        |_| Ok(true),
                    )
                });
                let waiting = host
                    .wait_for_pairing(Duration::from_secs(10))
                    .expect("no device waited on the hub");
                for old in &ids {
                    assert!(
                        !host.answer_pairing(*old, true),
                        "an earlier attempt's answer reached {device}"
                    );
                }
                assert!(!ids.contains(&waiting.id), "ids repeat: {ids:?}");
                ids.push(waiting.id);
                assert!(host.answer_pairing(waiting.id, true));
                attempt.join().unwrap().unwrap();
            });
        }
        assert_eq!(
            read_peers(&folders.path("hub").join(APP), &*host_store, APP)
                .unwrap()
                .len(),
            3
        );
        host.stop();
    }

    /// A hub whose request timeout is short, so a test need not wait ten seconds.
    fn short_hub(
        folders: &Folders,
        store: &Arc<MemoryStore>,
        listeners: Vec<TcpListener>,
        request_timeout: Duration,
    ) -> HubHost {
        HubHost::start_with_wires(
            listeners,
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: folders.path("hub"),
                store: Arc::clone(store) as _,
                files: Some(published_files_handler(folders.path("hub"), APP)),
                pair: true,
                announce: false,
                on_request: None,
            },
            RouteWire::for_app(APP),
            PairWire::for_app(APP),
            request_timeout,
        )
        .unwrap()
    }

    fn route_header(op: Operation, device: &str) -> Vec<u8> {
        let mut header = RouteWire::for_app(APP).magic().to_vec();
        header.extend([op.wire_byte(), 0, device.len() as u8]);
        header.extend(device.as_bytes());
        header
    }

    /// Send `bytes` one at a time, each well inside the request timeout, and require the hub to
    /// drop the connection long before the last one.
    fn assert_trickle_is_dropped(host: &HubHost, stream: &mut TcpStream, bytes: &[u8]) {
        let started = Instant::now();
        for byte in bytes {
            if stream.write_all(&[*byte]).is_err() || host.active_connections() == 0 {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "the hub still holds a trickling connection after {:?}",
                started.elapsed()
            );
            thread::sleep(Duration::from_millis(100));
        }
        wait_for_active(host, 0);
    }

    #[test]
    fn a_trickled_request_header_handshake_or_pairing_offer_has_one_overall_deadline() {
        let folders = Folders::new();
        let store = Arc::new(MemoryStore::new());
        remember_peer(
            &folders.path("hub").join(APP),
            &*store,
            APP,
            "phone",
            &[7; 32],
        )
        .unwrap();
        let host = short_hub(
            &folders,
            &store,
            vec![TcpListener::bind("127.0.0.1:0").unwrap()],
            Duration::from_millis(600),
        );
        let open = || {
            let stream = TcpStream::connect(host.address()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            wait_for_active(&host, 1);
            stream
        };

        let mut header = open();
        assert_trickle_is_dropped(
            &host,
            &mut header,
            &route_header(Operation::Pair, &"x".repeat(60)),
        );

        // The client's salt and proof, after a header that claims a paired name.
        let mut handshake = open();
        handshake
            .write_all(&route_header(Operation::Files, "phone"))
            .unwrap();
        let mut hello = [0u8; 40];
        handshake.read_exact(&mut hello).unwrap();
        assert_trickle_is_dropped(&host, &mut handshake, &[1; 64]);

        let mut offer = open();
        offer
            .write_all(&route_header(Operation::Pair, "tablet"))
            .unwrap();
        let mut commit = [0u8; 41];
        offer.read_exact(&mut commit).unwrap();
        let mut bytes = PairWire::for_app(APP).magic().to_vec();
        bytes.push(2);
        bytes.extend([9; 64]);
        assert_trickle_is_dropped(&host, &mut offer, &bytes);
        host.stop();
    }

    #[test]
    fn the_owner_may_take_longer_than_the_request_timeout_to_answer() {
        let folders = Folders::new();
        let store = Arc::new(MemoryStore::new());
        let host = short_hub(
            &folders,
            &store,
            vec![TcpListener::bind("127.0.0.1:0").unwrap()],
            Duration::from_millis(400),
        );
        let client_store = MemoryStore::new();
        let client_dir = folders.path("client");
        thread::scope(|s| {
            let owner = s.spawn(|| {
                let waiting = host.wait_for_pairing(Duration::from_secs(10)).unwrap();
                thread::sleep(Duration::from_millis(1200));
                assert!(host.answer_pairing(waiting.id, true));
            });
            pair_hub(
                host.address(),
                &RouteWire::for_app(APP),
                &PairWire::for_app(APP),
                "phone",
                HostOs::Linux,
                "hub",
                &HubPeers {
                    hub_dir: &client_dir,
                    store: &client_store,
                    app: APP,
                },
                |_| Ok(true),
            )
            .unwrap();
            owner.join().unwrap();
        });
        host.stop();
    }

    /// True when the hub closed `stream` without an answer.
    fn closed_by_hub(stream: &mut TcpStream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        match stream.read(&mut [0u8; 1]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(err) => !matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
        }
    }

    #[test]
    fn one_address_cannot_hold_every_connection_slot() {
        let folders = Folders::new();
        let store = Arc::new(MemoryStore::new());
        let mut listeners = vec![TcpListener::bind("127.0.0.1:0").unwrap()];
        // A second loopback address stands for a second device, where this machine has one.
        listeners.extend(TcpListener::bind("[::1]:0").ok());
        let host = short_hub(&folders, &store, listeners, Duration::from_secs(10));

        let mut held: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(host.address()).unwrap())
            .collect();
        wait_for_active(&host, MAX_CONNECTIONS_PER_ADDRESS);
        // A device's own parallel connections stay open; the rest are closed.
        for stream in &mut held[MAX_CONNECTIONS_PER_ADDRESS..] {
            assert!(closed_by_hub(stream));
        }
        assert!(!closed_by_hub(&mut held[0]));
        if let Some(&other) = host.addresses().get(1) {
            let mut second = TcpStream::connect(other).unwrap();
            wait_for_active(&host, MAX_CONNECTIONS_PER_ADDRESS + 1);
            assert!(!closed_by_hub(&mut second));
        }
        // A finished connection gives its place back.
        held.clear();
        wait_for_active(&host, 0);
        let mut again = TcpStream::connect(host.address()).unwrap();
        wait_for_active(&host, 1);
        assert!(!closed_by_hub(&mut again));
        host.stop();
    }

    /// A hub stream whose transfer timeout is 300 ms instead of five minutes.
    struct ShortTransfer<'a>(&'a mut dyn Stream);

    impl Read for ShortTransfer<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for ShortTransfer<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    impl Stream for ShortTransfer<'_> {
        fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(timeout)
        }
        fn read_timeout(&self) -> io::Result<Option<Duration>> {
            self.0.read_timeout()
        }
        fn configure_transfer(&mut self) -> io::Result<()> {
            self.0.set_read_timeout(Some(Duration::from_millis(300)))
        }
    }

    #[test]
    fn a_device_slow_to_hash_past_the_hubs_timeout_still_finishes_its_pull() {
        let folders = Folders::new();
        let install = install_folder(&folders, "install", 200_000, 7);
        let hub_dir = folders.path("hub");
        publish(&hub_dir, APP, HostOs::Linux, &install, None).unwrap();
        let serve: FilesHandler = {
            let hub_dir = hub_dir.clone();
            Arc::new(move |stream, peer, target| {
                let wire = FilesWire::for_app(APP);
                serve_files(
                    &mut ShortTransfer(stream),
                    &wire,
                    peer,
                    &hub_dir,
                    APP,
                    target,
                )
            })
        };
        let host = HubHost::start(
            vec![TcpListener::bind("127.0.0.1:0").unwrap()],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir,
                store: Arc::new(MemoryStore::new()),
                files: Some(serve),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();
        pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Linux,
            true,
        )
        .0
        .unwrap();

        // The device's work between the manifest and the have-list, slower than the hub waits.
        let slow = Arc::new(AtomicUsize::new(0));
        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        let mut progress = |done, total| seen.push((done, total));
        let mut options = PullOptions::new(&cancel, &mut progress);
        options.engine.free_space = Some(Arc::new({
            let slow = Arc::clone(&slow);
            move || {
                if slow.fetch_add(1, Ordering::SeqCst) == 0 {
                    thread::sleep(Duration::from_millis(1200));
                }
                None
            }
        }));
        let (_, outcome) = pull_hub(
            host.address(),
            &RouteWire::for_app(APP),
            &FilesWire::for_app(APP),
            "phone",
            HostOs::Linux,
            Some("hub"),
            &HubPeers {
                hub_dir: &client_dir,
                store: &client_store,
                app: APP,
            },
            &folders.path("dest"),
            &folders.path("state"),
            &mut options,
        )
        .unwrap();
        assert!(outcome.is_complete());
        assert_eq!(
            fs::read(folders.path("dest").join("lib/big.bin")).unwrap(),
            vec![7u8; 200_000]
        );
        assert!(
            seen.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "{seen:?}"
        );
        host.stop();
    }

    /// A hub stream that sets `cancel` when the device's request to confirm the transfer arrives:
    /// the first bytes the hub reads after it has written `after` bytes. At that moment the device
    /// has received every chunk and may still be checking the files.
    struct CancelAtConfirmation<'a> {
        inner: &'a mut dyn Stream,
        written: usize,
        after: usize,
        cancel: Arc<AtomicBool>,
    }

    impl Read for CancelAtConfirmation<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buf)?;
            if count > 0 && self.written >= self.after {
                self.cancel.store(true, Ordering::SeqCst);
            }
            Ok(count)
        }
    }

    impl Write for CancelAtConfirmation<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let count = self.inner.write(buf)?;
            self.written += count;
            Ok(count)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Stream for CancelAtConfirmation<'_> {
        fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
            self.inner.set_read_timeout(timeout)
        }
        fn read_timeout(&self) -> io::Result<Option<Duration>> {
            self.inner.read_timeout()
        }
        fn configure_transfer(&mut self) -> io::Result<()> {
            self.inner.configure_transfer()
        }
    }

    #[test]
    fn a_cancel_after_the_last_chunk_still_stops_the_pull_before_it_publishes() {
        let folders = Folders::new();
        let hub_dir = folders.path("hub");
        let publish_build = |name: &str, marker: u8, at: u64| {
            let install = install_folder(&folders, name, 200_000, marker);
            let published = publish(&hub_dir, APP, HostOs::Linux, &install, None).unwrap();
            set_published_at(&published.build_dir, at);
        };
        publish_build("old", 3, 1);
        let cancel = Arc::new(AtomicBool::new(false));
        let serve: FilesHandler = {
            let hub_dir = hub_dir.clone();
            let cancel = Arc::clone(&cancel);
            Arc::new(move |stream, peer, target| {
                let wire = FilesWire::for_app(APP);
                serve_files(
                    &mut CancelAtConfirmation {
                        inner: stream,
                        written: 0,
                        after: 200_000,
                        cancel: Arc::clone(&cancel),
                    },
                    &wire,
                    peer,
                    &hub_dir,
                    APP,
                    target,
                )
            })
        };
        let host = HubHost::start(
            vec![TcpListener::bind("127.0.0.1:0").unwrap()],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: hub_dir.clone(),
                store: Arc::new(MemoryStore::new()),
                files: Some(serve),
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        let client_dir = folders.path("client");
        let client_store = MemoryStore::new();
        pair_attempt(
            &host,
            host.address(),
            &client_dir,
            &client_store,
            "phone",
            HostOs::Linux,
            true,
        )
        .0
        .unwrap();

        let dest = folders.path("dest");
        let pull = |cancel: &AtomicBool| {
            let mut progress = |_, _| {};
            let mut options = PullOptions::new(cancel, &mut progress);
            pull_hub(
                host.address(),
                &RouteWire::for_app(APP),
                &FilesWire::for_app(APP),
                "phone",
                HostOs::Linux,
                Some("hub"),
                &HubPeers {
                    hub_dir: &client_dir,
                    store: &client_store,
                    app: APP,
                },
                &dest,
                &folders.path("state"),
                &mut options,
            )
            .unwrap()
            .1
        };
        let installed = |marker: u8| {
            assert_eq!(fs::read(dest.join("player")).unwrap(), vec![marker; 1000]);
            assert_eq!(
                fs::read(dest.join("lib/big.bin")).unwrap(),
                vec![marker; 200_000]
            );
        };

        // The existing installation: the older build, pulled with a flag nothing sets.
        let never = AtomicBool::new(false);
        assert!(pull(&never).is_complete());
        installed(3);
        publish_build("new", 7, 2);
        cancel.store(false, Ordering::SeqCst);

        let outcome = pull(&cancel);
        assert!(cancel.load(Ordering::SeqCst), "the cancel never arrived");
        assert!(outcome.is_cancelled(), "{outcome:?}");
        installed(3);

        // The next run finds the staged files, fetches nothing again and publishes.
        let outcome = pull(&never);
        match &outcome {
            PullOutcome::Complete(report) => assert_eq!(report.bytes_fetched, 0, "{outcome:?}"),
            PullOutcome::Cancelled(_) => panic!("{outcome:?}"),
        }
        installed(7);
        host.stop();
    }

    #[test]
    fn the_33rd_concurrent_connection_is_accepted_and_closed_without_an_answer() {
        let folders = Folders::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: folders.path("hub"),
                store: Arc::new(MemoryStore::new()),
                files: None,
                pair: true,
                announce: false,
                on_request: None,
            },
        )
        .unwrap();
        // Every slot is filled from one address here: this tests the total limit.
        host.set_address_limit(MAX_CONNECTIONS);

        let mut held: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(host.address()).unwrap())
            .collect();
        wait_for_active(&host, MAX_CONNECTIONS);
        assert_eq!(host.status().served, 0);

        // The 33rd connection is accepted and immediately shut down (EOF / reset).
        let mut extra = TcpStream::connect(host.address()).unwrap();
        extra
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = [0u8; 1];
        match extra.read(&mut buf) {
            Ok(0) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) => {}
            other => panic!("expected immediate close on 33rd connection, got {other:?}"),
        }

        // All 32 held connections stay open and status().served is unchanged.
        assert_eq!(host.active_connections(), MAX_CONNECTIONS);
        assert_eq!(host.status().served, 0);
        for stream in &mut held {
            stream.set_nonblocking(true).unwrap();
            let err = stream
                .read(&mut buf)
                .expect_err("held connection must remain open");
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            stream.set_nonblocking(false).unwrap();
        }

        host.stop();
    }

    #[test]
    fn stop_with_32_silent_connections_open_finishes_within_one_second_and_joins_all_workers() {
        let folders = Folders::new();
        let finished = Arc::new(AtomicUsize::new(0));
        let hook: RequestHook = {
            let finished = Arc::clone(&finished);
            Arc::new(move |_| {
                finished.fetch_add(1, Ordering::SeqCst);
            })
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: APP.into(),
                name: "hub".into(),
                targets: vec![HostOs::Linux],
                hub_dir: folders.path("hub"),
                store: Arc::new(MemoryStore::new()),
                files: None,
                pair: true,
                announce: false,
                on_request: Some(hook),
            },
        )
        .unwrap();
        // Every slot is filled from one address here: this tests the total limit.
        host.set_address_limit(MAX_CONNECTIONS);

        let _held: Vec<TcpStream> = (0..MAX_CONNECTIONS)
            .map(|_| TcpStream::connect(host.address()).unwrap())
            .collect();
        wait_for_active(&host, MAX_CONNECTIONS);

        let started = Instant::now();
        host.stop();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "host.stop() took {elapsed:?} (>= 1s)"
        );
        assert_eq!(
            finished.load(Ordering::SeqCst),
            MAX_CONNECTIONS,
            "every active worker thread must finish and join before stop() returns"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_withdraws_the_hubs_mdns_announcement() {
        let folders = Folders::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let app_id = format!("hub-host-mdns-{}-{port}", std::process::id());

        let host = HubHost::start(
            vec![listener],
            HostConfig {
                app_id: app_id.clone(),
                name: "strix-halo".into(),
                targets: vec![HostOs::Linux, HostOs::Android],
                hub_dir: folders.path("hub"),
                store: Arc::new(MemoryStore::new()),
                files: None,
                pair: true,
                announce: true,
                on_request: None,
            },
        )
        .unwrap();

        let addr = host.address();
        let found = save_relay::hub::discover(&app_id, 5000).unwrap();
        assert!(
            found
                .iter()
                .any(|h| h.hub == "strix-halo" && (h.addr, h.port) == (addr.ip(), addr.port())),
            "running hub was not discovered: {found:?}"
        );

        host.stop();

        let after_stop = save_relay::hub::discover(&app_id, 400).unwrap();
        assert!(
            after_stop.is_empty(),
            "announcement remained visible after stop(): {after_stop:?}"
        );
    }
}
