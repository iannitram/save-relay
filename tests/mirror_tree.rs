//! Comparing and copying whole folders between the two clouds (X13, X14): the check behind
//! "byte for byte" and the one-time library copy. A copy never deletes and never overwrites a file
//! that differs. Invented bytes only.
use save_relay::mirror::tree::{copy_tree, verify_tree, CopyOptions};
use save_relay::remote::{MemoryRemote, Precondition, Remote};
use std::path::PathBuf;

fn put(r: &MemoryRemote, path: &str, bytes: &[u8]) {
    let mut dir = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        if !dir.is_empty() {
            dir.push('/');
        }
        dir.push_str(part);
        r.mkcol(&dir).unwrap();
    }
    r.put(path, bytes, &Precondition::Any).unwrap();
}

struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

impl AsRef<std::path::Path> for Scratch {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "save-relay-tree-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn library(r: &MemoryRemote) {
    put(r, "game-files/g/android/manifest.json", b"{}");
    put(r, "game-files/g/android/files/a.bin", &[1u8; 300]);
    put(
        r,
        "game-files/g/android/files/dir/b.bin",
        &[2u8; 9 * 1024 * 1024],
    );
}

fn go(
    from: &MemoryRemote,
    to: &MemoryRemote,
    dry_run: bool,
    name: &str,
) -> save_relay::Result<save_relay::mirror::tree::CopyTreeReport> {
    copy_tree(
        from,
        to,
        "game-files",
        &CopyOptions { dry_run },
        &scratch(name),
        &mut |_| {},
    )
}

#[test]
fn identical_folders_verify_and_say_how_much_was_compared() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    library(&b);
    let report = verify_tree(&a, &b, "game-files").unwrap();
    assert!(report.ok());
    assert_eq!((report.files, report.bytes), (3, 2 + 300 + 9 * 1024 * 1024));
}

#[test]
fn a_missing_file_on_either_side_and_one_changed_byte_are_all_found() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    library(&b);
    put(&a, "game-files/g/android/files/only-a.bin", b"x");
    put(&b, "game-files/g/android/files/only-b.bin", b"y");
    let mut bad = vec![1u8; 300];
    bad[299] = 9;
    put(&b, "game-files/g/android/files/a.bin", &bad);
    let report = verify_tree(&a, &b, "game-files").unwrap();
    assert!(!report.ok());
    assert_eq!(
        report.only_primary,
        vec!["game-files/g/android/files/only-a.bin"]
    );
    assert_eq!(
        report.only_secondary,
        vec!["game-files/g/android/files/only-b.bin"]
    );
    assert_eq!(report.differ, vec!["game-files/g/android/files/a.bin"]);
}

#[test]
fn a_folder_on_neither_cloud_verifies_as_empty() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let report = verify_tree(&a, &b, "game-files").unwrap();
    assert!(report.ok() && report.files == 0);
}

#[test]
fn a_dry_run_lists_the_plan_and_writes_nothing() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    let report = go(&a, &b, true, "dry").unwrap();
    assert_eq!(report.planned.len(), 3);
    assert!(report.copied.is_empty());
    assert!(b.file_paths().is_empty());
}

#[test]
fn a_copy_makes_the_other_cloud_identical_and_verifies_it_without_deleting_anything() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    put(&b, "game-files/extra/keep.txt", b"keep me");
    let report = go(&a, &b, false, "real").unwrap();
    assert_eq!(report.copied.len(), 3);
    assert!(report.verified);
    assert_eq!(
        b.read("game-files/g/android/files/dir/b.bin").unwrap(),
        vec![2u8; 9 * 1024 * 1024]
    );
    assert_eq!(
        b.read("game-files/extra/keep.txt").unwrap(),
        b"keep me",
        "no deletes"
    );
    assert!(a.file_paths().iter().all(|p| b.file_paths().contains(p)));
}

#[test]
fn a_second_copy_finds_everything_already_there_and_copies_nothing() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    go(&a, &b, false, "twice").unwrap();
    let again = go(&a, &b, false, "twice").unwrap();
    assert!(again.copied.is_empty());
    assert_eq!(again.same.len(), 3);
}

#[test]
fn a_file_that_differs_on_the_destination_is_kept_and_reported_never_overwritten() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    put(
        &b,
        "game-files/g/android/files/a.bin",
        b"someone else's bytes",
    );
    let report = go(&a, &b, false, "differ").unwrap();
    assert_eq!(
        report.kept_different,
        vec!["game-files/g/android/files/a.bin"]
    );
    assert_eq!(
        b.read("game-files/g/android/files/a.bin").unwrap(),
        b"someone else's bytes"
    );
    assert_eq!(report.copied.len(), 2);
}

#[test]
fn an_unreachable_destination_is_an_error_with_nothing_copied() {
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    library(&a);
    b.set_reachable(false);
    assert!(go(&a, &b, false, "offline").is_err());
    b.set_reachable(true);
    assert!(b.file_paths().is_empty());
}
