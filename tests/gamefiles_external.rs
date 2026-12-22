//! #483: files another transport fetched. A caller hands the engine a manifest, writes the bytes
//! into the engine's parts folder, and the engine verifies and publishes them through the same
//! no-overwrite publication, session record, `installed.json` and update journal as a normal
//! `run`. No network: a local fake source supplies the bytes and the values are generated.

mod support_gamefiles;

use save_relay::gamefiles::engine::{self, external::External, Boundary, Options};
use save_relay::gamefiles::manifest::{self, Manifest};
use save_relay::gamefiles::State;
use save_relay::Error;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use support_gamefiles::*;

const APP: &str = "game-one";

/// The parsed manifest for `files`, from the same bytes a `MemorySource` holds.
fn parsed(files: &[(&str, &[u8])]) -> Manifest {
    manifest::parse(&manifest_bytes(APP, files), APP).unwrap()
}

fn manifest_bytes(app: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    manifest(app, files)
}

fn base_options() -> Options {
    Options {
        chunk: 500,
        sleep: Arc::new(|_| {}),
        ..Options::default()
    }
}

/// Read `path`'s bytes from the fake source.
fn service_bytes(source: &MemorySource, path: &str) -> Vec<u8> {
    source
        .files
        .lock()
        .unwrap()
        .get(&format!("game-files/{APP}/{OS}/files/{path}"))
        .cloned()
        .unwrap_or_else(|| panic!("the source has no {path}"))
}

/// The caller's work: ask for each part, write its correct bytes, and verify it.
fn write_all_parts(ext: &External, m: &Manifest, source: &MemorySource) {
    for entry in &m.files {
        let info = ext.part(entry).unwrap();
        let bytes = service_bytes(source, &entry.path);
        fs::write(&info.path, bytes).unwrap();
        ext.verify(entry).unwrap();
    }
}

/// Options that crash the first time the run reaches `at`.
fn crash_at(at: Boundary) -> Options {
    let done = Arc::new(AtomicBool::new(false));
    Options {
        crash_at: Some(Arc::new(move |b| {
            b == at && !done.swap(true, Ordering::SeqCst)
        })),
        ..base_options()
    }
}

#[test]
fn correct_parts_install_the_same_as_a_normal_run() {
    let big = body(1, 4500);
    let small = body(2, 300);
    let empty: &[u8] = b"";
    let files: &[(&str, &[u8])] = &[
        ("big.bin", &big),
        ("dir/small.bin", &small),
        ("empty.txt", empty),
    ];
    let source = MemorySource::new(APP, files);
    let m = parsed(files);

    let root = folder("external-same");
    let (dest, state) = (root.join("game"), root.join("state"));
    let reference = folder("external-same-ref");
    let (rdest, rstate) = (reference.join("game"), reference.join("state"));
    let options = base_options();
    engine::run(
        &*source,
        APP,
        &rdest,
        &rstate,
        &options,
        &AtomicBool::new(false),
        &mut |_| {},
    )
    .unwrap();

    let ext = External::begin(&m, &dest, &state, &options).unwrap();
    write_all_parts(&ext, &m, &source);
    let report = ext.publish().unwrap();
    assert_eq!(report.progress.state, State::Complete);

    for entry in &m.files {
        assert_eq!(
            fs::read(dest.join(&entry.path)).unwrap(),
            fs::read(rdest.join(&entry.path)).unwrap(),
            "{}",
            entry.path
        );
    }
    let ours: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("installed.json")).unwrap()).unwrap();
    let theirs: serde_json::Value =
        serde_json::from_slice(&fs::read(rstate.join("installed.json")).unwrap()).unwrap();
    assert_eq!(ours["app_id"], theirs["app_id"]);
    assert_eq!(ours["manifest_sha256"], theirs["manifest_sha256"]);
    assert_eq!(ours["files"], theirs["files"]);
    let session: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("session.json")).unwrap()).unwrap();
    assert_eq!(session["ready"], true);
    assert!(
        fs::read_dir(state.join("parts")).unwrap().next().is_none(),
        "no staging remains"
    );
}

#[test]
fn a_wrong_part_is_never_published_and_resume_reports_its_length() {
    let big = body(3, 1200);
    let files: &[(&str, &[u8])] = &[("big.bin", &big)];
    let m = parsed(files);
    let root = folder("external-wrong");
    let (dest, state) = (root.join("game"), root.join("state"));
    let options = base_options();
    let ext = External::begin(&m, &dest, &state, &options).unwrap();
    let entry = &m.files[0];

    let info = ext.part(entry).unwrap();
    assert_eq!(info.len, 0, "an empty part is made");
    fs::write(&info.path, body(9, 1200)).unwrap();
    let error = ext.verify(entry).unwrap_err();
    assert!(matches!(error, Error::IntegrityFailed(_)), "{error:?}");
    assert_eq!(error.code(), "integrity_failed");
    assert!(!dest.join(&entry.path).exists(), "never published");
    assert_eq!(
        ext.part(entry).unwrap().len,
        0,
        "the wrong part was removed"
    );

    // A correct prefix is kept and its length is what a resume reports.
    let info = ext.part(entry).unwrap();
    fs::write(&info.path, &big[..700]).unwrap();
    assert_eq!(ext.part(entry).unwrap().len, 700);
    // The wrong size is refused as well.
    fs::write(&info.path, &big[..900]).unwrap();
    assert_eq!(ext.verify(entry).unwrap_err().code(), "integrity_failed");

    // A fresh source after begin accepts nothing; the caller must write each part.
    assert!(!dest.join(&entry.path).exists());
}

#[test]
fn a_players_file_at_a_manifest_path_is_never_overwritten() {
    let big = body(4, 1200);
    let other = body(5, 250);
    let files: &[(&str, &[u8])] = &[("big.bin", &big), ("other.bin", &other)];
    let m = parsed(files);
    let root = folder("external-player");
    let (dest, state) = (root.join("game"), root.join("state"));
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("big.bin"), b"the player's own file").unwrap();
    let options = base_options();
    let ext = External::begin(&m, &dest, &state, &options).unwrap();
    let error = ext.publish().unwrap_err();
    assert!(matches!(error, Error::DestinationConflict(_)), "{error:?}");
    assert_eq!(
        fs::read(dest.join("big.bin")).unwrap(),
        b"the player's own file"
    );
}

#[test]
fn a_kill_at_each_boundary_after_publish_starts_recovers_on_the_next_begin() {
    let big = body(6, 1800);
    let small = body(7, 400);
    let empty: &[u8] = b"";
    let files: &[(&str, &[u8])] = &[
        ("big.bin", &big),
        ("dir/small.bin", &small),
        ("empty.txt", empty),
    ];
    let source = MemorySource::new(APP, files);
    let m = parsed(files);
    for at in [
        Boundary::Verified,
        Boundary::CheckpointRemoved,
        Boundary::Published,
        Boundary::BeforeReady,
    ] {
        let root = folder(&format!("external-kill-{at:?}"));
        let (dest, state) = (root.join("game"), root.join("state"));
        let ext = External::begin(&m, &dest, &state, &crash_at(at)).unwrap();
        write_all_parts(&ext, &m, &source);
        let error = ext.publish().unwrap_err();
        assert!(
            matches!(&error, Error::Io(message) if message.contains("crash injected")),
            "{at:?}: {error:?}"
        );

        let ext = External::begin(&m, &dest, &state, &base_options()).unwrap();
        let report = ext.publish().unwrap();
        assert_eq!(report.progress.state, State::Complete, "{at:?}");
        for entry in &m.files {
            assert_eq!(
                fs::read(dest.join(&entry.path)).unwrap(),
                service_bytes(&source, &entry.path),
                "{at:?}: {}",
                entry.path
            );
        }
    }
}

#[test]
fn a_kill_during_an_update_over_an_earlier_install_recovers_on_the_next_begin() {
    let keep = body(10, 500);
    let change1 = body(11, 700);
    let change2 = body(12, 700);
    let added = body(13, 300);
    let v1: &[(&str, &[u8])] = &[("keep.bin", &keep), ("change.bin", &change1)];
    let v2: &[(&str, &[u8])] = &[
        ("keep.bin", &keep),
        ("change.bin", &change2),
        ("add.bin", &added),
    ];
    let m2 = parsed(v2);
    let source2 = MemorySource::new(APP, v2);
    for at in [
        Boundary::Staged,
        Boundary::JournalWritten,
        Boundary::MovedOut,
        Boundary::MovedIn,
        Boundary::Recorded,
        Boundary::OldRemoved,
    ] {
        let root = folder(&format!("external-update-{at:?}"));
        let (dest, state) = (root.join("game"), root.join("state"));
        engine::run(
            &*MemorySource::new(APP, v1),
            APP,
            &dest,
            &state,
            &base_options(),
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();

        let ext = External::begin(&m2, &dest, &state, &crash_at(at)).unwrap();
        write_all_parts(&ext, &m2, &source2);
        let error = ext.publish().unwrap_err();
        assert!(
            matches!(&error, Error::Io(message) if message.contains("crash injected")),
            "{at:?}: {error:?}"
        );

        let ext = External::begin(&m2, &dest, &state, &base_options()).unwrap();
        ext.publish().unwrap();
        assert_eq!(fs::read(dest.join("keep.bin")).unwrap(), keep, "{at:?}");
        assert_eq!(
            fs::read(dest.join("change.bin")).unwrap(),
            change2,
            "{at:?}"
        );
        assert_eq!(fs::read(dest.join("add.bin")).unwrap(), added, "{at:?}");
        assert!(!state.join("update.json").exists(), "{at:?}");
        assert!(!state.join("old").exists(), "{at:?}");
    }
}

/// #864: `begin` keeps an unfinished update whose game folder is gone before it makes that
/// folder again, and the folder that comes back later is updated.
#[test]
fn begin_keeps_an_unfinished_update_whose_game_folder_is_gone() {
    let (one, two) = (body(21, 700), body(22, 900));
    let v1: &[(&str, &[u8])] = &[("change.bin", &one)];
    let v2: &[(&str, &[u8])] = &[("change.bin", &two)];
    let (m1, m2) = (parsed(v1), parsed(v2));
    let (source1, source2) = (MemorySource::new(APP, v1), MemorySource::new(APP, v2));
    let root = folder("external-gone");
    let (dest, state) = (root.join("game"), root.join("state"));
    let ext = External::begin(&m1, &dest, &state, &base_options()).unwrap();
    write_all_parts(&ext, &m1, &source1);
    ext.publish().unwrap();
    let ext = External::begin(&m2, &dest, &state, &crash_at(Boundary::JournalWritten)).unwrap();
    write_all_parts(&ext, &m2, &source2);
    ext.publish().unwrap_err();
    let away = root.join("away");
    fs::rename(&dest, &away).unwrap();

    assert!(External::begin(&m2, &dest, &state, &crash_at(Boundary::SetAside)).is_err());
    assert!(!dest.exists());
    assert!(state.join("kept/1/update.json").is_file());
    let install = || {
        let ext = External::begin(&m2, &dest, &state, &base_options()).unwrap();
        write_all_parts(&ext, &m2, &source2);
        ext.publish().unwrap();
        assert_eq!(fs::read(dest.join("change.bin")).unwrap(), two);
    };
    install();
    fs::remove_dir_all(&dest).unwrap();
    fs::rename(&away, &dest).unwrap();
    install();
    assert!(!state.join("update.json").exists());
}
