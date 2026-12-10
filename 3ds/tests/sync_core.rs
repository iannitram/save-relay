use save_relay_3ds::sync::{collect_title_set, ArchiveKind, MemConsole, SetFile, SyncError};

// Invented ids: unique id 0xE00001, variation 00; default extdata id is low >> 8.
const TITLE: u64 = 0x0004_0000_E000_0100;
const EXTDATA: u64 = 0x00E0_0001;

fn save(title: u64) -> ArchiveKind {
    ArchiveKind::SaveData { title_id: title }
}
fn ext(id: u64) -> ArchiveKind {
    ArchiveKind::ExtData { extdata_id: id }
}
fn paths(set: &[SetFile]) -> Vec<&str> {
    set.iter().map(|f| f.path.as_str()).collect()
}

#[test]
fn a_title_becomes_the_shared_set_with_extdata_and_an_empty_file() {
    let c = MemConsole::new();
    c.put(save(TITLE), "main", &[1, 2, 3]);
    c.put(save(TITLE), "dir/Slot 2.bin", &[9; 70_000]);
    c.put(save(TITLE), "empty", &[]);
    c.put(ext(EXTDATA), "user.dat", &[7, 7]);

    let set = collect_title_set(&c, TITLE, &[EXTDATA]).expect("collects");
    assert_eq!(
        paths(&set),
        [
            "extdata/00e00001/user.dat",
            "savedata/dir/Slot 2.bin",
            "savedata/empty",
            "savedata/main",
        ]
    );
    assert_eq!(set[0].data, vec![7, 7]);
    assert_eq!(set[1].data, vec![9; 70_000]);
    assert!(set[2].data.is_empty());
    assert_eq!(set[3].data, vec![1, 2, 3]);
}

#[test]
fn a_title_with_no_extdata_ids_reads_only_its_save() {
    let c = MemConsole::new();
    c.put(save(TITLE), "main", &[5]);
    c.put(ext(EXTDATA), "user.dat", &[6]);
    let set = collect_title_set(&c, TITLE, &[]).expect("collects");
    assert_eq!(paths(&set), ["savedata/main"]);
    assert_eq!(c.opened(), vec![save(TITLE)]);
}

#[test]
fn skip_listed_titles_and_ids_outside_the_contract_are_refused_before_any_read() {
    let c = MemConsole::new();
    let netpass = save_relay_3ds::skip::SKIPPED
        .iter()
        .find(|s| s.reason.contains("SpotPass"))
        .expect("the netpass entry")
        .title_id;
    match collect_title_set(&c, netpass, &[]) {
        Err(SyncError::Skipped { title_id, reason }) => {
            assert_eq!(title_id, netpass);
            assert!(reason.contains("SpotPass"), "{reason}");
        }
        other => panic!("expected Skipped, got {other:?}"),
    }
    // An update title, not an application.
    assert!(matches!(
        collect_title_set(&c, 0x0004_000e_e000_0100, &[]),
        Err(SyncError::Refused(_))
    ));
    // Shared extdata, zero, and over 32 bits.
    for bad in [0xF000_0001u64, 0, 0x1_0000_0001] {
        assert!(
            matches!(
                collect_title_set(&c, TITLE, &[bad]),
                Err(SyncError::Refused(_))
            ),
            "{bad:x}"
        );
    }
    assert!(c.opened().is_empty(), "nothing was opened or read");
}

#[test]
fn a_bad_path_or_extdata_without_a_save_is_refused() {
    let c = MemConsole::new();
    c.put(save(TITLE), "bad\name", &[1]);
    assert!(matches!(
        collect_title_set(&c, TITLE, &[]),
        Err(SyncError::Refused(_))
    ));

    let c = MemConsole::new();
    c.put(ext(EXTDATA), "user.dat", &[1]);
    assert!(matches!(
        collect_title_set(&c, TITLE, &[EXTDATA]),
        Err(SyncError::Refused(_))
    ));
}

#[test]
fn a_title_with_no_files_gives_an_empty_set() {
    let c = MemConsole::new();
    assert_eq!(collect_title_set(&c, TITLE, &[]), Ok(vec![]));
}
