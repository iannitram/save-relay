//! Locked tests for `save_relay::safety`: a verified safety copy of a folder, pruning old
//! copies, and counting regular files. Uses real temp folders, one per test.

use save_relay::safety::{copy_verified, count_files, prune, GAMEFILES_SAFETY_KEEP};
use save_relay::stamp::entry_stamp;
use save_relay::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const T0: u64 = 1_793_476_260;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "sr-safety-{label}-{}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn write(base: &Path, relative: &str, bytes: &[u8]) {
    let full = base.join(relative);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(full, bytes).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

#[test]
fn the_keep_count_is_ten() {
    assert_eq!(GAMEFILES_SAFETY_KEEP, 10);
}

#[test]
fn a_copy_holds_every_file_with_the_same_bytes() {
    let base = temp_dir("copy");
    let source = base.join("saves");
    write(&source, "a.bin", b"alpha");
    write(&source, "deep/er/b.bin", &[0u8, 1, 2, 255]);
    let root = base.join("safety");
    let copy = copy_verified(&source, &root, T0).unwrap();
    assert_eq!(fs::read(copy.join("a.bin")).unwrap(), b"alpha");
    assert_eq!(
        fs::read(copy.join("deep/er/b.bin")).unwrap(),
        [0u8, 1, 2, 255]
    );
    assert_eq!(count_files(&copy).unwrap(), 2);
}

#[test]
fn the_copy_sits_in_the_root_under_its_utc_stamp() {
    let base = temp_dir("stamp");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    let copy = copy_verified(&source, &root, T0).unwrap();
    assert_eq!(copy, root.join(entry_stamp(T0)));
    assert!(copy.is_dir());
}

#[test]
fn a_second_copy_in_the_same_second_gets_its_own_folder() {
    let base = temp_dir("twice");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    let first = copy_verified(&source, &root, T0).unwrap();
    let second = copy_verified(&source, &root, T0).unwrap();
    assert_ne!(first, second);
    assert!(first.is_dir() && second.is_dir());
    assert_eq!(fs::read(second.join("a.bin")).unwrap(), b"x");
}

#[test]
fn no_staging_folder_is_left_after_a_copy() {
    let base = temp_dir("nostaging");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    copy_verified(&source, &root, T0).unwrap();
    for name in names(&root) {
        assert!(!name.starts_with(".backup-staging-"), "{name}");
    }
}

#[test]
fn a_staging_folder_left_by_a_kill_is_cleared_and_not_copied_in() {
    let base = temp_dir("leftover");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    let leftover = root.join(format!(".backup-staging-{}", entry_stamp(T0)));
    write(&leftover, "junk.bin", b"junk");
    let copy = copy_verified(&source, &root, T0).unwrap();
    assert!(!copy.join("junk.bin").exists());
    assert_eq!(count_files(&copy).unwrap(), 1);
    assert!(!leftover.exists());
}

#[test]
fn an_empty_folder_gives_an_empty_copy() {
    let base = temp_dir("empty");
    let source = base.join("saves");
    fs::create_dir_all(&source).unwrap();
    let root = base.join("safety");
    let copy = copy_verified(&source, &root, T0).unwrap();
    assert!(copy.is_dir());
    assert_eq!(count_files(&copy).unwrap(), 0);
}

#[test]
fn a_missing_source_is_an_io_error_and_leaves_no_copy_folder() {
    let base = temp_dir("missing");
    let root = base.join("safety");
    let error = copy_verified(&base.join("nope"), &root, T0).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    if root.exists() {
        assert!(names(&root).is_empty(), "{:?}", names(&root));
    }
}

#[cfg(unix)]
#[test]
fn a_link_in_the_source_is_refused_and_leaves_no_copy_folder() {
    let base = temp_dir("link");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    std::os::unix::fs::symlink(base.join("elsewhere"), source.join("link")).unwrap();
    let root = base.join("safety");
    let error = copy_verified(&source, &root, T0).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    if root.exists() {
        assert!(names(&root).is_empty(), "{:?}", names(&root));
    }
}

#[test]
fn prune_keeps_the_newest_copies_and_removes_the_older_ones() {
    let base = temp_dir("prune");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    for i in 0..12u64 {
        copy_verified(&source, &root, T0 + i).unwrap();
    }
    prune(&root, GAMEFILES_SAFETY_KEEP).unwrap();
    let left = names(&root);
    assert_eq!(left.len(), 10, "{left:?}");
    assert!(!left.contains(&entry_stamp(T0)));
    assert!(!left.contains(&entry_stamp(T0 + 1)));
    assert!(left.contains(&entry_stamp(T0 + 2)));
    assert!(left.contains(&entry_stamp(T0 + 11)));
}

#[test]
fn prune_with_fewer_copies_than_the_keep_count_removes_nothing() {
    let base = temp_dir("prune-few");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    for i in 0..3u64 {
        copy_verified(&source, &root, T0 + i).unwrap();
    }
    prune(&root, 10).unwrap();
    assert_eq!(names(&root).len(), 3);
}

#[test]
fn prune_removes_a_staging_folder_and_never_counts_it() {
    let base = temp_dir("prune-staging");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    for i in 0..3u64 {
        copy_verified(&source, &root, T0 + i).unwrap();
    }
    write(
        &root.join(".backup-staging-20990101T000000Z"),
        "half.bin",
        b"h",
    );
    prune(&root, 3).unwrap();
    let left = names(&root);
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(left.iter().all(|n| !n.starts_with(".backup-staging-")));
}

/// Restoring is by hand, so people work in this folder: only names this module makes are its.
#[test]
fn prune_and_copy_leave_a_folder_they_did_not_name_and_never_count_it() {
    let base = temp_dir("prune-foreign");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    let stamp = entry_stamp(T0);
    let foreign = [
        "0-my-restore-notes".to_string(),
        "notes".to_string(),
        ".backup-staging-mine".to_string(),
        format!("{stamp}-old"),
        format!("{stamp}-1"),
    ];
    for name in &foreign {
        write(&root.join(name), "keep.txt", b"mine");
    }
    for i in 0..12u64 {
        copy_verified(&source, &root, T0 + i).unwrap();
    }
    prune(&root, GAMEFILES_SAFETY_KEEP).unwrap();
    let left = names(&root);
    for name in &foreign {
        assert_eq!(fs::read(root.join(name).join("keep.txt")).unwrap(), b"mine");
    }
    assert_eq!(left.len(), 10 + foreign.len(), "{left:?}");
    assert!(!left.contains(&entry_stamp(T0 + 1)), "{left:?}");
    assert!(left.contains(&entry_stamp(T0 + 2)), "{left:?}");
}

#[test]
fn prune_of_a_missing_root_is_fine() {
    let base = temp_dir("prune-missing");
    prune(&base.join("never-made"), 10).unwrap();
}

#[test]
fn count_files_counts_regular_files_in_all_subfolders() {
    let base = temp_dir("count");
    write(&base, "a.bin", b"1");
    write(&base, "d1/b.bin", b"2");
    write(&base, "d1/d2/c.bin", b"3");
    fs::create_dir_all(base.join("empty-dir")).unwrap();
    assert_eq!(count_files(&base).unwrap(), 3);
}

#[test]
fn count_files_of_a_missing_folder_is_an_io_error() {
    let base = temp_dir("count-missing");
    let error = count_files(&base.join("nope")).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
}

#[test]
fn prune_orders_the_suffixes_of_one_second_by_number_and_never_reuses_one() {
    let base = temp_dir("prune-suffix");
    let source = base.join("saves");
    write(&source, "a.bin", b"x");
    let root = base.join("safety");
    for _ in 0..11 {
        copy_verified(&source, &root, T0).unwrap();
    }
    prune(&root, GAMEFILES_SAFETY_KEEP).unwrap();
    let stamp = entry_stamp(T0);
    let left = names(&root);
    assert!(!left.contains(&stamp), "{left:?}");
    assert!(left.contains(&format!("{stamp}-2")), "{left:?}");
    assert!(left.contains(&format!("{stamp}-11")), "{left:?}");
    let next = copy_verified(&source, &root, T0).unwrap();
    assert_eq!(next, root.join(format!("{stamp}-12")));
}
