//! Locked tests for `save_relay::gamefiles::readonly`: lock and unlock installed game files
//! (step 1 of #497), with no change to anything a link points at.

use save_relay::gamefiles::readonly::{
    lock_file, lock_files, remove_tree_writable, unlock_file, unlock_tree,
};
use save_relay::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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
        let _ = remove_tree_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(label: &str) -> TempDir {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "sr-readonly-{label}-{}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn write(base: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
    let full = base.join(relative);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(&full, bytes).unwrap();
    full
}

fn is_readonly(path: &Path) -> bool {
    fs::metadata(path).unwrap().permissions().readonly()
}

#[test]
fn lock_file_makes_a_file_read_only_and_keeps_its_bytes() {
    let base = temp_dir("lock");
    let file = write(&base, "a.bin", b"alpha");
    lock_file(&file).unwrap();
    assert!(is_readonly(&file));
    assert_eq!(fs::read(&file).unwrap(), b"alpha");
    unlock_tree(&base).unwrap();
}

#[test]
fn lock_file_twice_is_fine() {
    let base = temp_dir("lock-twice");
    let file = write(&base, "a.bin", b"alpha");
    lock_file(&file).unwrap();
    lock_file(&file).unwrap();
    assert!(is_readonly(&file));
    unlock_tree(&base).unwrap();
}

#[test]
fn unlock_file_makes_it_writable_again() {
    let base = temp_dir("unlock");
    let file = write(&base, "a.bin", b"alpha");
    lock_file(&file).unwrap();
    unlock_file(&file).unwrap();
    assert!(!is_readonly(&file));
    fs::write(&file, b"beta").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"beta");
}

#[test]
fn lock_file_of_a_missing_path_is_an_io_error() {
    let base = temp_dir("lock-missing");
    let error = lock_file(&base.join("nope.bin")).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
}

#[test]
fn lock_file_of_a_folder_is_an_io_error() {
    let base = temp_dir("lock-folder");
    fs::create_dir_all(base.join("d")).unwrap();
    let error = lock_file(&base.join("d")).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
}

#[cfg(unix)]
#[test]
fn lock_file_refuses_a_link_and_leaves_its_target_writable() {
    let base = temp_dir("lock-link");
    let target = write(&base, "target.bin", b"t");
    let link = base.join("link.bin");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let error = lock_file(&link).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert!(!is_readonly(&target));
}

#[test]
fn lock_files_locks_the_named_files_and_nothing_else() {
    let base = temp_dir("lock-files");
    let a = write(&base, "sub/a.bin", b"a");
    let b = write(&base, "b.bin", b"b");
    let other = write(&base, "other.bin", b"o");
    lock_files(&base, &["sub/a.bin", "b.bin"]).unwrap();
    assert!(is_readonly(&a));
    assert!(is_readonly(&b));
    assert!(!is_readonly(&other));
    unlock_tree(&base).unwrap();
}

#[test]
fn lock_files_refuses_a_path_that_leaves_the_folder_and_locks_nothing() {
    let base = temp_dir("lock-files-escape");
    let a = write(&base, "a.bin", b"a");
    for bad in ["../x.bin", "/abs.bin", "sub/../../x.bin", ""] {
        let error = lock_files(&base, &["a.bin", bad]).unwrap_err();
        assert!(matches!(error, Error::Usage(_)), "{bad}: {error:?}");
        assert!(!is_readonly(&a), "{bad} locked a.bin");
    }
}

#[test]
fn unlock_tree_clears_every_file_and_folder() {
    let base = temp_dir("unlock-tree");
    let a = write(&base, "a.bin", b"a");
    let deep = write(&base, "d1/d2/c.bin", b"c");
    lock_files(&base, &["a.bin", "d1/d2/c.bin"]).unwrap();
    unlock_tree(&base).unwrap();
    assert!(!is_readonly(&a));
    assert!(!is_readonly(&deep));
    assert!(!is_readonly(&base.join("d1")));
}

#[test]
fn unlock_tree_of_a_missing_folder_is_fine() {
    let base = temp_dir("unlock-missing");
    unlock_tree(&base.join("never-made")).unwrap();
}

#[cfg(unix)]
#[test]
fn unlock_tree_does_not_follow_a_link_out_of_the_folder() {
    let base = temp_dir("unlock-link");
    let outside = write(&base, "outside/keep.bin", b"k");
    lock_file(&outside).unwrap();
    let inside = base.join("inside");
    fs::create_dir_all(&inside).unwrap();
    std::os::unix::fs::symlink(&outside, inside.join("link.bin")).unwrap();
    unlock_tree(&inside).unwrap();
    assert!(is_readonly(&outside));
    unlock_tree(&base).unwrap();
}

#[test]
fn remove_tree_writable_removes_a_tree_that_holds_locked_files() {
    let base = temp_dir("remove");
    write(&base, "game/a.bin", b"a");
    write(&base, "game/d/b.bin", b"b");
    lock_files(&base.join("game"), &["a.bin", "d/b.bin"]).unwrap();
    remove_tree_writable(&base.join("game")).unwrap();
    assert!(!base.join("game").exists());
}

#[test]
fn remove_tree_writable_of_a_missing_path_is_fine() {
    let base = temp_dir("remove-missing");
    remove_tree_writable(&base.join("never-made")).unwrap();
}
