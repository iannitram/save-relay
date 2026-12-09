use save_relay::scan::{FileEntry, SaveSet};

fn entry(path: &str, sha: &str, mtime: u64) -> FileEntry {
    FileEntry {
        path: path.to_string(),
        size: 10,
        mtime,
        sha256: sha.to_string(),
    }
}

fn set(files: Vec<FileEntry>) -> SaveSet {
    SaveSet { files }
}

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

#[test]
fn a_new_path_is_returned() {
    let previous = set(vec![entry("save1.dat", A, 1)]);
    let current = set(vec![entry("save1.dat", A, 1), entry("save2.dat", B, 2)]);
    let changed = current.changed_since(&previous);
    assert_eq!(changed, vec![entry("save2.dat", B, 2)]);
}

#[test]
fn an_unchanged_path_is_not_returned_even_when_time_and_size_moved() {
    let mut before = entry("save1.dat", A, 1);
    before.size = 4;
    let mut after = entry("save1.dat", A, 999);
    after.size = 40;
    let changed = set(vec![after]).changed_since(&set(vec![before]));
    assert!(changed.is_empty(), "same path and hash is unchanged");
}

#[test]
fn a_changed_hash_is_returned() {
    let previous = set(vec![entry("save1.dat", A, 1)]);
    let current = set(vec![entry("save1.dat", B, 2)]);
    let changed = current.changed_since(&previous);
    assert_eq!(changed, vec![entry("save1.dat", B, 2)]);
}

#[test]
fn a_removed_path_is_not_returned() {
    let previous = set(vec![entry("save1.dat", A, 1), entry("save2.dat", B, 2)]);
    let current = set(vec![entry("save2.dat", B, 2)]);
    let changed = current.changed_since(&previous);
    assert!(changed.is_empty());
}

#[test]
fn no_previous_set_returns_every_current_file_in_order() {
    let current = set(vec![entry("save1.dat", A, 1), entry("save2.dat", B, 2)]);
    let changed = current.changed_since(&SaveSet::default());
    assert_eq!(changed, current.files);
}

#[test]
fn an_empty_current_set_returns_nothing() {
    let previous = set(vec![entry("save1.dat", A, 1)]);
    assert!(set(vec![]).changed_since(&previous).is_empty());
}

#[test]
fn order_follows_the_current_set() {
    let previous = set(vec![entry("save1.dat", A, 1), entry("save2.dat", B, 2)]);
    let current = set(vec![entry("save1.dat", C, 3), entry("save2.dat", C, 3)]);
    let changed = current.changed_since(&previous);
    let paths: Vec<&str> = changed.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["save1.dat", "save2.dat"]);
}
