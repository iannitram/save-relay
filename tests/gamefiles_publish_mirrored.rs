//! Publishing a prepared game to both clouds (X11): each cloud gets the files and then its
//! manifest, the second cloud's failure leaves the first complete and a re-run finishes only the
//! second. Invented bytes only.
mod support_gamefiles;
use save_relay::gamefiles::manifest::Manifest;
use save_relay::gamefiles::publish::{publish_mirrored, MirroredPublished};
use save_relay::gamefiles::Layout;
use save_relay::mirror::tree::verify_tree;
use save_relay::remote::MemoryRemote;
use std::fs;
use std::path::PathBuf;
use support_gamefiles::{body, folder, host_os, OS};

const APP: &str = "pub-game";

fn prepared(name: &str) -> (PathBuf, Manifest) {
    let dir = folder(name).join("prepared");
    fs::create_dir_all(dir.join("data")).unwrap();
    fs::write(dir.join("a.bin"), body(1, 3000)).unwrap();
    fs::write(dir.join("data/b.bin"), body(2, 500)).unwrap();
    let manifest = Manifest::scan(&dir, APP, None, None).unwrap();
    (dir, manifest)
}

fn go(
    a: &MemoryRemote,
    b: &MemoryRemote,
    dir: &std::path::Path,
    m: &Manifest,
) -> save_relay::Result<MirroredPublished> {
    publish_mirrored(a, b, dir, m, &Layout::Standard, host_os(), &mut |_| {})
}

#[test]
fn both_clouds_get_the_same_files_and_the_same_manifest() {
    let (dir, manifest) = prepared("pm-both");
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    let done = go(&a, &b, &dir, &manifest).unwrap();
    assert_eq!(
        (done.primary.files_uploaded, done.secondary.files_uploaded),
        (2, 2)
    );
    let root = format!("game-files/{APP}/{OS}");
    assert!(a.read(&format!("{root}/manifest.json")).is_some());
    assert_eq!(
        a.read(&format!("{root}/manifest.json")),
        b.read(&format!("{root}/manifest.json"))
    );
    assert!(verify_tree(&a, &b, "game-files").unwrap().ok());
}

#[test]
fn a_second_cloud_that_fails_leaves_the_first_complete_and_a_rerun_finishes_only_the_second() {
    let (dir, manifest) = prepared("pm-partial");
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    b.set_reachable(false);
    assert!(go(&a, &b, &dir, &manifest).is_err());
    let root = format!("game-files/{APP}/{OS}");
    assert!(
        a.read(&format!("{root}/manifest.json")).is_some(),
        "the first cloud is complete"
    );
    assert!(b.file_paths().is_empty());
    b.set_reachable(true);
    let done = go(&a, &b, &dir, &manifest).unwrap();
    assert_eq!(
        done.primary.files_uploaded, 0,
        "nothing re-sent to the first cloud"
    );
    assert_eq!(done.secondary.files_uploaded, 2);
    assert!(verify_tree(&a, &b, "game-files").unwrap().ok());
}

#[test]
fn a_first_cloud_that_fails_stops_before_anything_goes_to_the_second() {
    let (dir, manifest) = prepared("pm-first");
    let (a, b) = (MemoryRemote::new(), MemoryRemote::new());
    a.set_reachable(false);
    assert!(go(&a, &b, &dir, &manifest).is_err());
    assert!(a.file_paths().is_empty() && b.file_paths().is_empty());
}
