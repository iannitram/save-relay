//! The 3DS save-set contract (#393, `docs/3ds-layouts.md`): title and extdata ids, the path
//! mapping between the save set, the console's archives (and Checkpoint-style backups) and an
//! emulator's user folder, and the refusals. Synthetic strings and invented title ids only: no
//! game data of any kind (#394 adds the fixture generator on top of these functions).
use save_relay::error::Error;
use save_relay::layout::Layout;
use save_relay::local::LocalStore;
use save_relay::manifest::Manifest;
use save_relay::platform::AppDirs;
use save_relay::remote::MemoryRemote;
use save_relay::scan::{FileEntry, SaveSet};
use save_relay::sync::{history, pull, push, restore, status, Game, Session};
use save_relay::threeds::layout::{
    self, check_manifest, check_set, emulator_extdata_dir, emulator_title_data_dir,
    emulator_to_set, from_emulator_path, from_set_path, set_to_emulator, Archive, ArchiveFile,
    ExtdataId, TitleId, EMULATOR_SDMC, EXTDATA_USER, SAVE_ARCHIVE,
};
use std::fs;

/// Invented: unique ids in 0xE00000..=0xEFFFFF, a range no real title uses (`scripts/no_game_data.rs`).
const TITLE: &str = "00040000e00abc00";
const OTHER_TITLE: &str = "00040000e0123400";
const SDMC: &str =
    "sdmc/Nintendo 3DS/00000000000000000000000000000000/00000000000000000000000000000000";

fn title() -> TitleId {
    TitleId::parse(TITLE).unwrap()
}

fn ext(id: u64) -> ExtdataId {
    ExtdataId::new(id).unwrap()
}

#[test]
fn title_ids_parse_print_and_name_one_relay_game() {
    let t = TitleId::parse("00040000E00ABC00").unwrap();
    assert_eq!(t, title());
    assert_eq!(t.to_string(), TITLE);
    assert_eq!((t.high(), t.low()), (0x0004_0000, 0xe00a_bc00));
    assert_eq!(t.game_id(), "3ds-00040000e00abc00");
    assert_eq!(TitleId::from_game_id("3ds-00040000e00abc00").unwrap(), t);
    assert_eq!(TitleId::new(0x0004_0000_e00a_bc00).unwrap(), t);
}

#[test]
fn title_ids_that_carry_no_save_or_are_malformed_are_refused() {
    for (text, why) in [
        ("0004000ee00abc00", "update"),
        ("0004008ce00abc00", "DLC"),
        ("00040010e00abc00", "not a 3DS application"),
        ("00040002e00abc00", "not a 3DS application"),
        ("e00abc00", "16 hex digits"),
        ("00040000e00abc000", "16 hex digits"),
        ("00040000e00abcg0", "16 hex digits"),
        ("", "16 hex digits"),
    ] {
        let refused = TitleId::parse(text).unwrap_err();
        assert!(refused.0.contains(why), "{text}: {refused}");
    }
    for game in [
        "3ds-00040000E00ABC00",
        "00040000e00abc00",
        "3ds-0004000ee00abc00",
        "3ds-",
        "3DS-00040000e00abc00",
    ] {
        assert!(TitleId::from_game_id(game).is_err(), "{game}");
    }
}

#[test]
fn extdata_ids_default_to_the_unique_id_and_refuse_shared_ones() {
    assert_eq!(title().default_extdata(), Some(ext(0xe00abc)));
    assert_eq!(ext(0xe00abc).to_string(), "00e00abc");
    assert_eq!(ExtdataId::parse_key("00e00abc").unwrap(), ext(0xe00abc));
    // A low half whose unique id is 0 has no default extdata.
    assert_eq!(
        // Built from its parts: no invented id has a unique id of 0.
        TitleId::new((u64::from(layout::APPLICATION_HIGH) << 32) | 0xff)
            .unwrap()
            .default_extdata(),
        None
    );
    assert!(ExtdataId::new(0xefff_ffff).is_ok());
    for (id, why) in [
        (0u64, "0"),
        (0xf000_000b, "shared"),
        (0xf000_0000, "shared"),
        (0xffff_ffff, "shared"),
        (0x1_00e0_0abc, "32 bits"),
    ] {
        let refused = ExtdataId::new(id).unwrap_err();
        assert!(refused.0.contains(why), "{id:x}: {refused}");
    }
    for key in [
        "00E00ABC",
        "0e00abc",
        "000e00abc",
        "f000000b",
        "00000000",
        "00e00abz",
    ] {
        assert!(ExtdataId::parse_key(key).is_err(), "{key}");
    }
}

#[test]
fn save_set_archive_and_emulator_paths_map_file_for_file() {
    let t = title();
    let cases = [
        (
            "savedata/main",
            Archive::SaveData,
            "main",
            format!("{SDMC}/title/00040000/e00abc00/data/00000001/main"),
        ),
        (
            "savedata/folder/slot 1.bin",
            Archive::SaveData,
            "folder/slot 1.bin",
            format!("{SDMC}/title/00040000/e00abc00/data/00000001/folder/slot 1.bin"),
        ),
        (
            "extdata/00e00abc/data.dat",
            Archive::ExtData(ext(0xe00abc)),
            "data.dat",
            format!("{SDMC}/extdata/00000000/00E00ABC/user/data.dat"),
        ),
        (
            "extdata/0000fe12/deep/er/file",
            Archive::ExtData(ext(0xfe12)),
            "deep/er/file",
            format!("{SDMC}/extdata/00000000/0000FE12/user/deep/er/file"),
        ),
    ];
    for (set_path, archive, inner, emulator) in cases {
        let file = from_set_path(set_path).unwrap();
        assert_eq!(file, ArchiveFile::new(archive, inner).unwrap());
        assert_eq!(file.set_path(), set_path);
        assert_eq!(file.emulator_path(t), emulator);
        assert_eq!(from_emulator_path(t, &emulator).unwrap(), file);
        assert_eq!(set_to_emulator(t, set_path).unwrap(), emulator);
        assert_eq!(emulator_to_set(t, &emulator).unwrap(), set_path);
    }
    // Azahar reads the extdata folder in either case.
    assert_eq!(
        emulator_to_set(
            t,
            &format!("{SDMC}/extdata/00000000/00e00abc/user/data.dat")
        )
        .unwrap(),
        "extdata/00e00abc/data.dat"
    );
}

#[test]
fn a_checkpoint_style_console_snapshot_maps_onto_the_emulator_and_back() {
    // The console app's snapshot of one title: one folder per archive, holding the archive's
    // files as FS lists them, with no metadata (Checkpoint's backup shape).
    let save_backup = ["main", "sub/extra.bin"];
    let extdata_backup = ["header", "pages/00"];
    let t = title();
    let id = t.default_extdata().unwrap();
    let mut set: Vec<String> = save_backup
        .iter()
        .map(|p| ArchiveFile::new(Archive::SaveData, p).unwrap().set_path())
        .chain(extdata_backup.iter().map(|p| {
            ArchiveFile::new(Archive::ExtData(id), p)
                .unwrap()
                .set_path()
        }))
        .collect();
    set.sort();
    assert_eq!(
        set,
        [
            "extdata/00e00abc/header",
            "extdata/00e00abc/pages/00",
            "savedata/main",
            "savedata/sub/extra.bin",
        ]
    );
    // Pulled onto an emulator, then pushed back: the same archive files, so the console writes
    // each one back into the archive it came from.
    for path in &set {
        let emulator = set_to_emulator(t, path).unwrap();
        let back = from_emulator_path(t, &emulator).unwrap();
        assert_eq!(&back.set_path(), path);
        match back.archive {
            Archive::SaveData => assert!(save_backup.contains(&back.path.as_str())),
            Archive::ExtData(got) => {
                assert_eq!(got, id);
                assert!(extdata_backup.contains(&back.path.as_str()));
            }
        }
    }
}

#[test]
fn save_set_paths_outside_the_contract_are_refused() {
    for path in [
        "",
        "main",
        "other/main",
        "SAVEDATA/main",
        "/savedata/main",
        "savedata/",
        "savedata//main",
        "savedata/./main",
        "savedata/../main",
        "savedata/a/../../escape",
        "savedata/a\\b",
        "savedata/caf\u{e9}.bin",
        "savedata/\u{30bb}\u{30fc}\u{30d6}",
        "savedata/tab\there",
        "savedata/line\nbreak",
        "savedata/del\u{7f}",
        "extdata/00e00abc/caf\u{e9}",
        "savedata/a\0b",
        "savedata/.save-relay-card.json",
        "savedata/dir/.save-relay-part",
        "extdata/main",
        "extdata/00e00abc",
        "extdata/00e00abc/",
        "extdata/00E00ABC/data.dat",
        "extdata/f000000b/data.dat",
        "extdata/00000000/data.dat",
        "extdata/0e00abc/data.dat",
        "extdata/00e00abc/../../savedata/main",
    ] {
        assert!(from_set_path(path).is_err(), "{path:?} was accepted");
    }
    assert!(ArchiveFile::new(Archive::SaveData, "../escape").is_err());
    // Printable ASCII, spaces and punctuation included, is accepted, as the console's FS takes it.
    for path in [
        "savedata/My Save (1) [v2], #3!.bin",
        "savedata/~a-b_c+d=e;f'g@h{i}$%^&`",
        "extdata/00e00abc/sub dir/file name.dat",
    ] {
        assert_eq!(from_set_path(path).unwrap().set_path(), path);
    }
    assert!(ArchiveFile::new(Archive::SaveData, "/abs").is_err());
}

#[test]
fn archive_metadata_and_other_titles_never_enter_the_set() {
    let t = title();
    let data = format!("{SDMC}/title/00040000/e00abc00/data");
    let ext_dir = format!("{SDMC}/extdata/00000000/00E00ABC");
    for (path, why) in [
        (format!("{data}/00000001.metadata"), "metadata"),
        (format!("{ext_dir}/metadata"), "bookkeeping"),
        (format!("{ext_dir}/icon"), "bookkeeping"),
        (format!("{ext_dir}/boss/feed"), "bookkeeping"),
        (format!("{ext_dir}/user"), "user/"),
        (format!("{data}/00000002/main"), "save archive"),
        (
            format!("{data}/00000001.save-relay-incoming/main"),
            "save archive",
        ),
        (
            format!("{SDMC}/title/00040000/e0123400/data/00000001/main"),
            "save data or extdata",
        ),
        (
            format!("{SDMC}/title/0004000e/e00abc00/data/00000001/main"),
            "save data or extdata",
        ),
        (format!("{SDMC}/extdata/00000000/F000000B/user/x"), "shared"),
        (
            format!("{SDMC}/extdata/00048000/00E00ABC/user/x"),
            "save data or extdata",
        ),
        (
            "sdmc/Nintendo 3DS/1234/5678/title/00040000/e00abc00/data/00000001/main".into(),
            "SD card",
        ),
        (format!("{data}/00000001/.save-relay-meta.json"), "reserved"),
    ] {
        let refused = from_emulator_path(t, &path).unwrap_err();
        assert!(refused.0.contains(why), "{path}: {refused}");
    }
    // The other title's own save maps under its own id.
    let other = TitleId::parse(OTHER_TITLE).unwrap();
    assert_eq!(
        emulator_to_set(
            other,
            &format!("{SDMC}/title/00040000/e0123400/data/00000001/main")
        )
        .unwrap(),
        "savedata/main"
    );
}

fn entry(path: &str) -> FileEntry {
    FileEntry {
        path: path.into(),
        size: 1,
        mtime: 0,
        sha256: "0".repeat(64),
    }
}

fn set(paths: &[&str]) -> SaveSet {
    SaveSet {
        files: paths.iter().map(|p| entry(p)).collect(),
    }
}

#[test]
fn a_save_set_is_checked_whole() {
    assert!(check_set(&SaveSet::default()).is_ok());
    assert!(check_set(&set(&["savedata/main"])).is_ok());
    assert!(check_set(&set(&["extdata/00e00abc/data.dat", "savedata/main"])).is_ok());
    // Two extdata ids (an exheader may list several) are each their own folder.
    assert!(check_set(&set(&[
        "extdata/00e00abc/a",
        "extdata/0000fe12/b",
        "savedata/main"
    ]))
    .is_ok());
    // Reserved names are never synced, so they are not judged.
    assert!(check_set(&set(&[".save-relay-card.json", "savedata/main"])).is_ok());
    assert!(check_set(&set(&["extdata/00e00abc/data.dat"]))
        .unwrap_err()
        .0
        .contains("no savedata/"));
    assert!(check_set(&set(&["savedata/main", "notes.txt"])).is_err());
    assert!(check_set(&set(&["savedata/main", "extdata/f000000b/x"])).is_err());
    // A name outside printable ASCII refuses the whole set. Control characters are checked here,
    // with no files: Windows cannot create a file with one in its name, so the engine test below
    // writes them only where the OS can.
    for name in [
        "savedata/caf\u{e9}.bin",
        "savedata/tab\there",
        "savedata/line\nbreak",
        "savedata/del\u{7f}",
        "extdata/00e00abc/bell\u{7}",
    ] {
        assert!(check_set(&set(&["savedata/main", name]))
            .unwrap_err()
            .0
            .contains("printable ASCII"));
    }
}

#[test]
fn the_manifest_is_one_fixed_shape() {
    let m = layout::manifest(title(), "Invented Game");
    let json = serde_json::to_string(&m).unwrap();
    assert!(json.contains(r#""format":"2""#), "{json}");
    assert_eq!(Manifest::from_json(&json).unwrap(), m);
    assert_eq!(check_manifest(&m).unwrap(), title());
    assert_eq!(m.id, "3ds-00040000e00abc00");
    assert_eq!(m.include, ["savedata/**", "extdata/**"]);
    assert!(m.exclude.is_empty() && m.strict_scope);
    assert_eq!(m.saves_from.as_deref(), Some("launcher"));
    assert_eq!(layout::manifest(title(), " ").name, TITLE);
    // Include order does not matter.
    let swapped = json.replace(
        r#"["savedata/**","extdata/**"]"#,
        r#"["extdata/**","savedata/**"]"#,
    );
    assert!(Manifest::from_json(&swapped).is_ok());

    let bad = |from: &str, to: &str| {
        let text = json.replace(from, to);
        assert_ne!(text, json, "{from}");
        match Manifest::from_json(&text) {
            Err(Error::ManifestInvalid(message)) => message,
            other => panic!("{to}: {other:?}"),
        }
    };
    assert!(bad(r#""extdata/**""#, r#""extdata/**","notes/**""#).starts_with("include:"));
    assert!(bad(r#","extdata/**""#, "").starts_with("include:"));
    assert!(bad(r#""savedata/**""#, r#""savedata/*""#).starts_with("include:"));
    assert!(bad(r#""exclude":[]"#, r#""exclude":["**/*.tmp"]"#).starts_with("exclude:"));
    assert!(bad("3ds-00040000e00abc00", "3ds-0004000ee00abc00").starts_with("id:"));
    assert!(bad("3ds-00040000e00abc00", "3ds-0004008ce00abc00").starts_with("id:"));
    assert!(bad(r#""format":"2""#, r#""format":1"#).starts_with("format:"));
    assert!(bad(
        r#""saves":{},"saves_from":"launcher""#,
        r#""saves":{"linux":"{data}/x"}"#
    )
    .starts_with("saves_from:"));
    assert!(bad(r#""saves":{}"#, r#""saves":{"linux":"{data}/x"}"#).starts_with("saves_from:"));
    // An ordinary game whose id merely starts with `3ds-` is not in the 3DS namespace.
    let plain = r#"{"format":1,"id":"3ds-fixture-game","name":"Fixture","saves":{"linux":"{data}/x"},"include":["**"]}"#;
    assert!(Manifest::from_json(plain).is_ok());
}

#[test]
fn the_engine_refuses_a_3ds_save_set_outside_the_contract() {
    struct TempDir(std::path::PathBuf);
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = TempDir(std::env::temp_dir().join(format!(
        "save-relay-3ds-layout-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    let _ = fs::remove_dir_all(&*root);
    let saves = root.join("staging");
    let other_saves = root.join("other-staging");
    let write = |dir: &std::path::Path, p: &str, b: &str| {
        let f = dir.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, b).unwrap();
    };
    let store = |name: &str| {
        LocalStore::new(AppDirs {
            config: root.join(name).join("config"),
            data: root.join(name).join("data"),
        })
    };
    let remote = MemoryRemote::new();
    let session = |now| Session {
        remote: &remote,
        layout: Layout::new("save-relay").unwrap(),
        device: "example-device".into(),
        now,
    };
    let manifest = layout::manifest(title(), "Invented Game");
    let game = |dir: &std::path::Path| Game {
        manifest: manifest.clone(),
        saves_dir: dir.to_path_buf(),
    };

    // A staged set with shared extdata is refused before anything is uploaded.
    write(&saves, "savedata/main", "synthetic save v1");
    write(&saves, "extdata/f000000b/x", "synthetic shared extdata");
    match push(&session(1000), &game(&saves), &store("a"), None) {
        Err(Error::StateInvalid(message)) => assert!(message.contains("shared"), "{message}"),
        other => panic!("{other:?}"),
    }
    // Extdata alone, without its save, is refused too.
    fs::remove_dir_all(saves.join("extdata")).unwrap();
    fs::remove_dir_all(saves.join("savedata")).unwrap();
    write(&saves, "extdata/00e00abc/data.dat", "synthetic extdata");
    assert!(push(&session(1100), &game(&saves), &store("a"), None).is_err());

    // A non-ASCII name and a control character are each refused at push, nothing uploaded. Every
    // OS can create the non-ASCII name; Windows cannot create a file with a control character in
    // its name, so that case runs elsewhere and `a_save_set_is_checked_whole` covers it on all.
    let mut refused_names = vec!["savedata/caf\u{e9}.bin"];
    if cfg!(not(windows)) {
        refused_names.push("savedata/tab\there");
    }
    for name in refused_names {
        write(&saves, "savedata/main", "synthetic save v1");
        write(&saves, name, "synthetic");
        match push(&session(1150), &game(&saves), &store("a"), None) {
            Err(Error::StateInvalid(message)) => {
                assert!(message.contains("printable ASCII"), "{message}")
            }
            other => panic!("{name:?}: {other:?}"),
        }
        fs::remove_file(saves.join(name)).unwrap();
    }
    assert!(history(&session(1160), &manifest.id)
        .unwrap()
        .entries
        .is_empty());

    // The contract's set, printable ASCII with spaces and punctuation, pushes and pulls whole on
    // another device.
    write(&saves, "savedata/main", "synthetic save v1");
    write(
        &saves,
        "savedata/My Save (1) [v2], #3!.bin",
        "synthetic punctuated",
    );
    push(&session(1200), &game(&saves), &store("a"), None).unwrap();
    pull(
        &session(1300),
        &game(&other_saves),
        &store("b"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(other_saves.join("savedata/main")).unwrap(),
        "synthetic save v1"
    );
    assert_eq!(
        fs::read_to_string(other_saves.join("extdata/00e00abc/data.dat")).unwrap(),
        "synthetic extdata"
    );
    assert_eq!(
        fs::read_to_string(other_saves.join("savedata/My Save (1) [v2], #3!.bin")).unwrap(),
        "synthetic punctuated"
    );

    // Restore on a device whose local set breaks the contract is refused before its backup is
    // uploaded or a file is written; status refuses it too.
    let entries = history(&session(1400), &manifest.id).unwrap();
    let entry = entries.current.clone().unwrap();
    write(
        &other_saves,
        "savedata/main",
        "synthetic save v2, changed here",
    );
    write(
        &other_saves,
        "extdata/f000000b/x",
        "synthetic shared extdata",
    );
    match restore(&session(1500), &game(&other_saves), &store("b"), &entry) {
        Err(Error::StateInvalid(message)) => assert!(message.contains("local"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        history(&session(1600), &manifest.id).unwrap().entries.len(),
        entries.entries.len(),
        "no backup entry was uploaded"
    );
    assert_eq!(
        fs::read_to_string(other_saves.join("savedata/main")).unwrap(),
        "synthetic save v2, changed here"
    );
    assert!(matches!(
        status(&session(1700), &game(&other_saves), &store("b")),
        Err(Error::StateInvalid(_))
    ));
}

#[test]
fn emulator_dir_helpers_are_the_prefix_of_every_emulator_path() {
    // Four invented titles (unique ids 0xE00000..=0xEFFFFF) and four invented extdata ids.
    let titles = [
        TitleId::new(0x0004_0000_e00a_bc00).unwrap(),
        TitleId::new(0x0004_0000_e012_3400).unwrap(),
        TitleId::new(0x0004_0000_e0fe_dc00).unwrap(),
        TitleId::new(0x0004_0000_eab0_cd00).unwrap(),
    ];
    let ids = [
        ExtdataId::new(0x00e0_0001).unwrap(),
        ExtdataId::new(0x00e1_2345).unwrap(),
        ExtdataId::new(0x00ef_abcd).unwrap(),
        ExtdataId::new(0x00e0_fe12).unwrap(),
    ];
    let save_paths = ["main", "folder/slot 1.bin", "deep/er/file"];
    let ext_paths = ["data.dat", "deep/er/file", "pages/00"];

    for &title in &titles {
        let dir = emulator_title_data_dir(title);
        assert!(dir.starts_with(EMULATOR_SDMC), "{dir}");
        assert_eq!(
            dir,
            format!(
                "{EMULATOR_SDMC}/title/{:08x}/{:08x}/data",
                title.high(),
                title.low()
            )
        );
        for path in save_paths {
            let file = ArchiveFile::new(Archive::SaveData, path).unwrap();
            assert_eq!(
                file.emulator_path(title),
                format!("{dir}/{SAVE_ARCHIVE}/{path}")
            );
        }
    }
    for &id in &ids {
        let dir = emulator_extdata_dir(id);
        assert!(dir.starts_with(EMULATOR_SDMC), "{dir}");
        assert_eq!(
            dir,
            format!("{EMULATOR_SDMC}/extdata/00000000/{:08X}", id.value())
        );
        for path in ext_paths {
            let file = ArchiveFile::new(Archive::ExtData(id), path).unwrap();
            assert_eq!(
                file.emulator_path(titles[0]),
                format!("{dir}/{EXTDATA_USER}/{path}")
            );
        }
    }

    // Two exact strings for the contract's example title and extdata id.
    assert_eq!(
        emulator_title_data_dir(title()),
        format!("{EMULATOR_SDMC}/title/00040000/e00abc00/data")
    );
    assert_eq!(
        emulator_extdata_dir(ext(0xe00abc)),
        format!("{EMULATOR_SDMC}/extdata/00000000/00E00ABC")
    );
}
