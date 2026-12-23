//! Locked tests for `save_relay::gamefiles::swap` (step of #508): skip sync-client clutter,
//! remove a folder with retries while a sync client may write into it, and swap a built
//! `<os>.new` folder into place with the old copy parked in `<os>.old`.

use save_relay::gamefiles::swap::{
    is_sync_clutter, remove_tree_retrying, remove_tree_retrying_with, rename_retrying_with,
    swap_into_place, swap_into_place_with,
};
use save_relay::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
        "sr-swap-{label}-{}-{}-{nanos}",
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

const NO_WAIT: Duration = Duration::from_millis(0);

#[test]
fn ds_store_is_clutter_everywhere() {
    assert!(is_sync_clutter(".DS_Store", false));
    assert!(is_sync_clutter(".DS_Store", true));
}

#[test]
fn desktop_ini_and_thumbs_db_are_clutter_on_windows_only() {
    assert!(is_sync_clutter("desktop.ini", true));
    assert!(is_sync_clutter("Desktop.ini", true));
    assert!(is_sync_clutter("Thumbs.db", true));
    assert!(is_sync_clutter("thumbs.db", true));
    assert!(!is_sync_clutter("desktop.ini", false));
    assert!(!is_sync_clutter("Thumbs.db", false));
}

#[test]
fn ordinary_names_are_not_clutter() {
    for name in [
        "game.bin",
        "manifest.json",
        "DS_Store",
        ".DS_Store2",
        "thumbs.db.bak",
    ] {
        assert!(!is_sync_clutter(name, true), "{name}");
        assert!(!is_sync_clutter(name, false), "{name}");
    }
}

#[test]
fn remove_with_a_remover_that_fails_twice_then_succeeds_calls_it_three_times() {
    let mut calls = 0;
    remove_tree_retrying_with(Path::new("x"), 5, NO_WAIT, &mut |_| {
        calls += 1;
        if calls < 3 {
            Err(io::Error::other("busy"))
        } else {
            Ok(())
        }
    })
    .unwrap();
    assert_eq!(calls, 3);
}

#[test]
fn remove_with_a_remover_that_always_fails_stops_after_the_tries_with_an_io_error() {
    let mut calls = 0;
    let error = remove_tree_retrying_with(Path::new("x"), 4, NO_WAIT, &mut |_| {
        calls += 1;
        Err(io::Error::other("busy"))
    })
    .unwrap_err();
    assert_eq!(calls, 4);
    match error {
        Error::Io(message) => assert!(message.contains("busy"), "{message}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn remove_treats_not_found_as_done() {
    let mut calls = 0;
    remove_tree_retrying_with(Path::new("x"), 5, NO_WAIT, &mut |_| {
        calls += 1;
        Err(io::Error::from(io::ErrorKind::NotFound))
    })
    .unwrap();
    assert_eq!(calls, 1);
}

#[test]
fn remove_with_zero_tries_is_an_io_error_and_never_calls_the_remover() {
    let mut calls = 0;
    let error = remove_tree_retrying_with(Path::new("x"), 0, NO_WAIT, &mut |_| {
        calls += 1;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(calls, 0);
    assert!(matches!(error, Error::Io(_)), "{error:?}");
}

#[test]
fn remove_tree_retrying_removes_a_real_tree() {
    let base = temp_dir("remove");
    write(&base, "t/a.bin", b"a");
    write(&base, "t/d/b.bin", b"b");
    remove_tree_retrying(&base.join("t"), 5, NO_WAIT).unwrap();
    assert!(!base.join("t").exists());
}

#[test]
fn remove_tree_retrying_of_a_missing_path_is_fine() {
    let base = temp_dir("remove-missing");
    remove_tree_retrying(&base.join("never-made"), 3, NO_WAIT).unwrap();
}

#[test]
fn remove_tree_retrying_survives_a_writer_putting_files_in_meanwhile() {
    let base = temp_dir("race");
    let tree = base.join("t");
    for i in 0..50 {
        write(&tree, &format!("d{i}/f.bin"), b"x");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (tree, stop) = (tree.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut n = 0;
            while !stop.load(Ordering::SeqCst) && n < 200 {
                let _ = fs::write(tree.join(format!("late{n}.bin")), b"late");
                n += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let result = remove_tree_retrying(&tree, 200, Duration::from_millis(5));
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    result.unwrap();
    assert!(!tree.exists());
}

#[test]
fn swap_with_no_old_copy_puts_the_new_folder_in_place() {
    let base = temp_dir("swap-first");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    let warnings = swap_into_place(&new, &target, &old, 3, NO_WAIT).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"new");
    assert!(!new.exists());
    assert!(!old.exists());
}

#[test]
fn swap_replaces_an_existing_copy_and_removes_the_parked_one() {
    let base = temp_dir("swap-replace");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&new, "only-new.bin", b"n");
    write(&target, "a.bin", b"old");
    write(&target, "only-old.bin", b"o");
    swap_into_place(&new, &target, &old, 3, NO_WAIT).unwrap();
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"new");
    assert!(target.join("only-new.bin").exists());
    assert!(!target.join("only-old.bin").exists());
    assert!(!new.exists());
    assert!(!old.exists());
}

#[test]
fn swap_clears_a_leftover_old_folder_first() {
    let base = temp_dir("swap-leftover");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&target, "a.bin", b"current");
    write(&old, "stale.bin", b"stale");
    swap_into_place(&new, &target, &old, 3, NO_WAIT).unwrap();
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"new");
    assert!(!target.join("stale.bin").exists());
    assert!(!old.exists());
}

#[test]
fn swap_with_a_missing_new_folder_is_an_io_error_and_leaves_the_target_alone() {
    let base = temp_dir("swap-no-new");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&target, "a.bin", b"current");
    let error = swap_into_place(&new, &target, &old, 3, NO_WAIT).unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"current");
    assert!(!old.exists());
}

/// #508: killed between the two renames, `.old` is the only copy of what was live.
#[test]
fn swap_after_a_kill_between_the_renames_brings_the_parked_copy_back_first() {
    let base = temp_dir("swap-killed");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&old, "a.bin", b"live");
    // The swap stops right after the recovery: nothing can be removed.
    let error = swap_into_place_with(
        &new,
        &target,
        &old,
        2,
        NO_WAIT,
        &mut |_| Err(io::Error::other("busy")),
        &mut |from, to| fs::rename(from, to),
    )
    .unwrap_err();
    assert!(matches!(error, Error::Io(_)), "{error:?}");
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"live");
    swap_into_place(&new, &target, &old, 3, NO_WAIT).unwrap();
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"new");
    assert!(!old.exists());
}

#[test]
fn swap_keeps_the_parked_copy_when_the_new_folder_cannot_be_put_in_place_after_a_kill() {
    let base = temp_dir("swap-killed-stuck");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&old, "a.bin", b"live");
    let from_new = new.clone();
    swap_into_place_with(
        &new,
        &target,
        &old,
        2,
        NO_WAIT,
        &mut |path| fs::remove_dir_all(path),
        &mut |from, to| {
            if from == from_new {
                Err(io::Error::other("held"))
            } else {
                fs::rename(from, to)
            }
        },
    )
    .unwrap_err();
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"live");
}

#[test]
fn swap_with_an_old_folder_that_cannot_be_removed_leaves_the_live_folder_alone() {
    let base = temp_dir("swap-stuck-old");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&target, "a.bin", b"live");
    write(&old, "stale.bin", b"stale");
    let mut renames = 0;
    let error = swap_into_place_with(
        &new,
        &target,
        &old,
        3,
        NO_WAIT,
        &mut |_| Err(io::Error::other("busy")),
        &mut |from, to| {
            renames += 1;
            fs::rename(from, to)
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("could not remove"), "{error}");
    assert_eq!(renames, 0);
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"live");
}

#[test]
fn swap_tries_a_held_rename_again_and_warns_when_the_parked_copy_stays() {
    let base = temp_dir("swap-held");
    let (new, target, old) = (base.join("os.new"), base.join("os"), base.join("os.old"));
    write(&new, "a.bin", b"new");
    write(&target, "a.bin", b"live");
    let mut calls = 0;
    let warnings = swap_into_place_with(
        &new,
        &target,
        &old,
        3,
        NO_WAIT,
        &mut |path| match path.join("a.bin").exists() {
            true => Err(io::Error::other("busy")),
            false => Err(io::Error::from(io::ErrorKind::NotFound)),
        },
        &mut |from, to| {
            calls += 1;
            // Each of the two renames is refused twice.
            if calls % 3 == 0 {
                fs::rename(from, to)
            } else {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
        },
    )
    .unwrap();
    assert_eq!(calls, 6);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(fs::read(target.join("a.bin")).unwrap(), b"new");
}

#[test]
fn a_rename_that_never_works_stops_after_the_tries() {
    let mut calls = 0;
    let error = rename_retrying_with(Path::new("x"), Path::new("y"), 4, NO_WAIT, &mut |_, _| {
        calls += 1;
        Err(io::Error::other("held"))
    })
    .unwrap_err();
    assert_eq!(calls, 4);
    assert!(error.to_string().contains("held"), "{error}");
}
