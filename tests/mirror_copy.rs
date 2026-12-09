//! Copying one history entry from one cloud to another (X5): bytes arrive whole and checked, or
//! nothing becomes a history entry on the destination. Invented saves only.
#[path = "support/mirror_machine.rs"]
mod mirror_machine;
use mirror_machine::{history_of, layout, state_of, Machine, GAME};
use save_relay::mirror::copy::copy_entry;
use save_relay::remote::{MemoryRemote, Remote};

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("save-relay-copy-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn seeded() -> (MemoryRemote, MemoryRemote, String) {
    let a = MemoryRemote::new();
    let b = MemoryRemote::new();
    let one = Machine::new("device-one");
    one.write("first");
    one.push_to(&a);
    let entry = state_of(&a).unwrap().entry;
    (a, b, entry)
}

#[test]
fn copies_every_file_and_the_file_list_into_history_on_the_other_cloud() {
    let (a, b, entry) = seeded();
    let report = copy_entry(&a, &b, &layout(), GAME, &entry, &scratch("whole")).unwrap();
    assert!(!report.skipped);
    assert_eq!(
        report.files, 3,
        "the save, its file list and the card the engine writes after the move"
    );
    assert_eq!(history_of(&b), vec![entry.clone()]);
    let dir = layout().entry_dir(GAME, &entry);
    assert_eq!(b.read(&format!("{dir}/a.sav")).unwrap(), b"first");
    assert_eq!(
        b.read(&format!("{dir}/.save-relay-files.json")),
        a.read(&format!("{dir}/.save-relay-files.json"))
    );
    assert!(
        state_of(&b).is_none(),
        "copying an entry never writes state.json"
    );
    // The whole entry folder came across, the card sidecar the engine writes after the move included.
    assert!(a
        .file_paths()
        .iter()
        .any(|p| p.ends_with(".save-relay-card.json")));
    let v =
        save_relay::mirror::tree::verify_tree(&a, &b, &layout().entry_dir(GAME, &entry)).unwrap();
    assert!(v.ok() && v.files == 3, "{v:?}");
}

#[test]
fn an_entry_already_there_is_skipped_and_untouched() {
    let (a, b, entry) = seeded();
    copy_entry(&a, &b, &layout(), GAME, &entry, &scratch("twice")).unwrap();
    let again = copy_entry(&a, &b, &layout(), GAME, &entry, &scratch("twice")).unwrap();
    assert!(again.skipped);
    assert_eq!(again.files, 0);
}

#[test]
fn a_bad_byte_in_the_source_is_refused_and_leaves_no_entry_and_no_incoming_folder() {
    let (a, b, entry) = seeded();
    let file = format!("{}/a.sav", layout().entry_dir(GAME, &entry));
    a.put(&file, b"corrupt", &save_relay::remote::Precondition::Any)
        .unwrap();
    let error = copy_entry(&a, &b, &layout(), GAME, &entry, &scratch("bad")).unwrap_err();
    assert!(
        error.to_string().contains("a.sav"),
        "names the file: {error}"
    );
    assert!(history_of(&b).is_empty());
    assert!(
        b.file_paths().iter().all(|p| !p.contains("incoming")),
        "{:?}",
        b.file_paths()
    );
}

#[test]
fn a_destination_that_goes_offline_mid_copy_leaves_no_entry() {
    let (a, b, entry) = seeded();
    b.set_reachable(false);
    assert!(copy_entry(&a, &b, &layout(), GAME, &entry, &scratch("off")).is_err());
    b.set_reachable(true);
    assert!(history_of(&b).is_empty());
}

#[test]
fn an_entry_that_is_not_on_the_source_is_not_found() {
    let (a, b, _) = seeded();
    let error = copy_entry(
        &a,
        &b,
        &layout(),
        GAME,
        "20261209T100000Z-nobody",
        &scratch("none"),
    )
    .unwrap_err();
    assert!(matches!(error, save_relay::Error::NotFound(_)), "{error:?}");
}
