//! Locked tests for the `# Safety` docs of `save_relay_game_files_plan_expecting` and
//! `save_relay_game_files_plan_legacy_expecting` in `src/ffi.rs`: they must say which pointers
//! may be null (`expect_build_ids`, `expect_abi`) and which must be a NUL-terminated string.
//! These read the source text, so they need no feature.

use std::fs;

/// The `///` doc lines directly above `pub unsafe extern "C" fn <name>(`, top to bottom.
fn doc_of(name: &str) -> String {
    let source = fs::read_to_string("src/ffi.rs").unwrap();
    let lines: Vec<&str> = source.lines().collect();
    let marker = format!("pub unsafe extern \"C\" fn {name}(");
    let at = lines
        .iter()
        .position(|line| line.trim() == marker)
        .unwrap_or_else(|| panic!("src/ffi.rs has no {marker}"));
    let mut doc: Vec<&str> = Vec::new();
    let mut i = at;
    while i > 0 {
        i -= 1;
        let line = lines[i].trim();
        if line.starts_with("///") {
            doc.push(line.trim_start_matches("///").trim());
        } else if line.starts_with("#[") {
            continue;
        } else {
            break;
        }
    }
    doc.reverse();
    doc.join("\n")
}

/// The text after the `# Safety` heading of a doc.
fn safety_of(name: &str) -> String {
    let doc = doc_of(name);
    let at = doc
        .find("# Safety")
        .unwrap_or_else(|| panic!("{name} has no # Safety section"));
    doc[at + "# Safety".len()..].to_string()
}

const PLAN: &str = "save_relay_game_files_plan_expecting";
const PLAN_LEGACY: &str = "save_relay_game_files_plan_legacy_expecting";

#[test]
fn plan_expecting_safety_names_the_pointers_that_may_be_null() {
    let safety = safety_of(PLAN);
    assert!(safety.contains("expect_build_ids"), "{safety}");
    assert!(safety.contains("expect_abi"), "{safety}");
    assert!(safety.contains("may be null"), "{safety}");
    assert!(
        safety.contains("no expectation"),
        "null must mean no expectation: {safety}"
    );
}

#[test]
fn plan_expecting_safety_names_the_pointers_that_must_not_be_null() {
    let safety = safety_of(PLAN);
    for name in ["app_id", "dest_dir", "state_dir"] {
        assert!(safety.contains(name), "{name} missing: {safety}");
    }
    assert!(safety.contains("NUL-terminated"), "{safety}");
    assert!(
        safety.contains("refused"),
        "a null one must be refused: {safety}"
    );
}

#[test]
fn plan_expecting_safety_no_longer_says_each_pointer_is_null_or_a_string() {
    let safety = safety_of(PLAN);
    assert!(!safety.contains("Each pointer is null"), "{safety}");
}

#[test]
fn plan_legacy_expecting_safety_names_the_pointers_that_may_be_null() {
    let safety = safety_of(PLAN_LEGACY);
    assert!(safety.contains("expect_build_ids"), "{safety}");
    assert!(safety.contains("expect_abi"), "{safety}");
    assert!(safety.contains("may be null"), "{safety}");
    assert!(
        safety.contains("no expectation"),
        "null must mean no expectation: {safety}"
    );
}

#[test]
fn plan_legacy_expecting_safety_names_the_pointers_that_must_not_be_null() {
    let safety = safety_of(PLAN_LEGACY);
    for name in ["app_id", "dest_dir", "state_dir", "legacy_root"] {
        assert!(safety.contains(name), "{name} missing: {safety}");
    }
    assert!(safety.contains("NUL-terminated"), "{safety}");
    assert!(
        safety.contains("refused"),
        "a null one must be refused: {safety}"
    );
}

#[test]
fn plan_legacy_expecting_safety_no_longer_says_each_pointer_is_null_or_a_string() {
    let safety = safety_of(PLAN_LEGACY);
    assert!(!safety.contains("Each pointer is null"), "{safety}");
}
