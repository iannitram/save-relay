//! The no-game-data check (`scripts/no_game_data.rs`, #394) under `cargo test`: the repo's
//! tracked files pass, the synthetic 3DS fixture generator's output passes, and planted names,
//! formats, sizes and title ids fail. CI also builds the script alone and runs it first (the
//! `no-game-data` job). Every planted file is a few made-up bytes in a scratch folder.
#[allow(dead_code)]
#[path = "../scripts/no_game_data.rs"]
mod no_game_data;
#[path = "support/threeds_fixtures.rs"]
mod threeds_fixtures;

use no_game_data::{check_files, title_ids, walk, Finding};
use std::fs;
use std::path::Path;
use threeds_fixtures::{scratch, write, Extdata, TitleSave};

/// Planted ids are built at run time, so this file's own text passes the check. The low half
/// `f0000000` (unique id 0xF00000) is past the homebrew range and outside the invented one: no
/// real title has it, and the check must flag it.
const APP: &str = "00040000";
const NOT_INVENTED: &str = "f0000000";

fn check_dir(dir: &Path) -> Vec<Finding> {
    check_files(dir, &walk(dir).unwrap())
}

#[test]
fn the_tracked_tree_holds_no_game_data_or_keys() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // A source tree without git (a tarball) has nothing to list; CI always has git.
    let Ok(files) = no_game_data::tracked_files(root) else {
        eprintln!("no git here: the tracked-tree check is CI's no-game-data job");
        return;
    };
    assert!(files.iter().any(|f| f == "scripts/no_game_data.rs"));
    let found = check_files(root, &files);
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn the_fixture_generators_output_passes() {
    let dir = scratch("no-game-data-generator");
    for seed in 0..32 {
        let save = TitleSave::generate(seed);
        let run = dir.join(seed.to_string());
        save.write_checkpoint(&run.join("checkpoint"), "backup")
            .unwrap();
        save.write_emulator(&run.join("azahar-emu"));
        save.write_set(&run.join("staged"));
    }
    let save = TitleSave::generate_with(99, Extdata::Ids(vec![0x00e0_0001, 0x00e0_0002]));
    save.write_emulator(&dir.join("ids").join("azahar-emu"));
    // The generator's title ids, as a test would print them, pass the title id rule too.
    let ids: String = (0..32)
        .map(|s| format!("{}\n", TitleSave::generate(s).title))
        .collect();
    write(&dir.join("ids.txt"), ids.as_bytes());
    let found = check_dir(&dir);
    assert!(found.is_empty(), "{found:#?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn planted_game_data_and_keys_fail() {
    let dir = scratch("no-game-data-planted");
    let mut header = vec![0u8; 0x200];
    let at = |offset: usize, magic: &[u8]| {
        let mut bytes = header.clone();
        bytes[offset..offset + magic.len()].copy_from_slice(magic);
        bytes
    };
    let planted: Vec<(&str, Vec<u8>, &str)> = vec![
        ("tests/fixtures/movable.sed", vec![0; 0x140], "key, dump"),
        ("x/BOOT9.BIN", vec![1], "key, dump"),
        ("seeddb.bin", vec![1], "key, dump"),
        ("aes_keys.txt", b"made up".to_vec(), "key, dump"),
        ("switch/prod.keys", b"made up".to_vec(), "key, dump"),
        ("a/b/title.keys", b"made up".to_vec(), ".keys"),
        ("game.cia", vec![2], ".cia"),
        ("game.3DS", vec![2], ".3ds"),
        ("content/00000000.app", vec![2], ".app"),
        ("tmd.tmd", vec![2], ".tmd"),
        ("homebrew.3dsx", vec![2], ".3dsx"),
        ("blob1", at(0x100, b"NCSD"), "NCSD"),
        ("blob2", at(0x100, b"NCCH"), "NCCH"),
        ("blob3", at(0, b"SMDH"), "SMDH"),
        ("blob4", at(0, b"3DSX"), "3DSX"),
        ("blob5", at(0, b"FIRM"), "firmware"),
        ("blob6", at(0x100, b"DISA"), "DISA"),
        ("blob7", at(0x100, b"DIFF"), "DIFF"),
        ("blob8", at(0, b"PFS0"), "PFS0"),
        ("tests/big.bin", vec![0u8; 5000], "under tests/"),
        ("assets/big.bin", vec![0u8; 70_000], "binary"),
        ("huge.txt", vec![b'a'; 1_100_000], "any file"),
        (
            "tests/fixtures/ids.json",
            format!(r#"{{"title":"{APP}{}"}}"#, NOT_INVENTED.to_uppercase()).into_bytes(),
            "title id",
        ),
        (
            "tests/fixtures/path.txt",
            format!("title/{APP}/{NOT_INVENTED}/data").into_bytes(),
            "title id",
        ),
        (
            "src/lit.rs",
            format!("const T: u64 = 0x0004_0000_{}_{};", "F000", "0000").into_bytes(),
            "title id",
        ),
    ];
    header[0..4].copy_from_slice(&[0x20, 0x20, 0, 0]);
    header[8..12].copy_from_slice(&[0, 0x0a, 0, 0]);
    let mut cia = header.clone();
    cia.resize(0x2100, 0);
    for (path, bytes, _) in &planted {
        write(&dir.join(path), bytes);
    }
    write(&dir.join("noext"), &cia);
    let found = check_dir(&dir);
    for (path, _, why) in &planted {
        assert!(
            found.iter().any(|f| f.path == *path && f.why.contains(why)),
            "{path} was not caught for {why:?}: {found:#?}"
        );
    }
    assert!(found
        .iter()
        .any(|f| f.path == "noext" && f.why.contains("CIA")));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ordinary_files_and_invented_ids_pass() {
    let dir = scratch("no-game-data-ordinary");
    // A text file that says HEAD at 0x100, a small PNG-like binary, the docs' invented ids.
    let mut text = "x".repeat(0x100);
    text.push_str("HEAD is a git word");
    write(&dir.join("notes.md"), text.as_bytes());
    write(
        &dir.join("tests/fixtures/pic.png"),
        &[0x89, b'P', b'N', b'G', 0, 1, 2],
    );
    write(
        &dir.join("docs/ids.md"),
        b"3ds-00040000e00abc00, 00040000e1234500, title/00040000/e0000100/data, 0x0004_0000_e012_3400",
    );
    // A sha256 that happens to contain 0004 is not a title id.
    write(
        &dir.join("hash.txt"),
        format!("9f{APP}{NOT_INVENTED}aa{}", "0".repeat(38)).as_bytes(),
    );
    let found = check_dir(&dir);
    assert!(found.is_empty(), "{found:#?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn title_id_spellings_and_families() {
    // Application, demo, update and DLC highs are all the application family.
    for high in ["00040000", "00040002", "0004000e", "0004008c"] {
        let text = format!("{high}{NOT_INVENTED}");
        assert_eq!(title_ids(&text).len(), 1, "{text}");
    }
    // System titles (00040010, 00040030, ...) are not checked; nor is a longer hex run.
    assert!(title_ids(&format!("00040010{NOT_INVENTED}")).is_empty());
    assert!(title_ids(&format!("{APP}f000 0000")).is_empty());
    assert!(title_ids("a00040000e00abc00").is_empty());
    assert_eq!(
        title_ids(&format!("line one\n{APP}/{NOT_INVENTED}/data")),
        [(2, format!("{APP}{NOT_INVENTED}"))]
    );
    // Invented ids (unique id 0xE00000 to 0xEFFFFF) pass; nothing else does, not even the ids
    // #393 first invented outside that range (PM ruling on #428: no exceptions).
    assert!(title_ids("00040000e0000000 00040000efffff00 00040000e00abc00").is_empty());
    for low in ["000abc00", "00123400", "000000ff", "dfffff00"] {
        assert_eq!(title_ids(&format!("{APP}{low}")).len(), 1, "{low}");
    }
    assert_eq!(title_ids(&format!("{APP}{NOT_INVENTED}")).len(), 1);
}
