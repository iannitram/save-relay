//! #768: integration and unit tests must remove their `std::env::temp_dir()` scratch folders via
//! RAII `Drop` guards on normal return, error, and panic so `/tmp` never accumulates leftover
//! `save-relay-*` / `sr-*` folders across runs.

use std::fs;
use std::ops::Deref;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "save-relay-hygiene-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Deref for TempDir {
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

/// Strip `//` line comments and `/* ... */` block comments outside string literals.
fn without_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                let escaped = text[i..].chars().next().unwrap();
                out.push(escaped);
                i += escaped.len_utf8();
            } else {
                if ch == '"' {
                    in_string = false;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i..].starts_with(b"r#\"") {
            out.push_str("r#\"");
            i += 3;
            while i < bytes.len() && !bytes[i..].starts_with(b"\"#") {
                let ch = text[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            if i < bytes.len() {
                out.push_str("\"#");
                i += 2;
            }
        } else if bytes[i..].starts_with(b"'\"'") {
            out.push_str("'\"'");
            i += 3;
        } else if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if bytes[i..].starts_with(b"/*") {
            let end = text[i + 2..].find("*/").expect("unterminated comment");
            out.push(' ');
            i += 2 + end + 2;
        } else if bytes[i..].starts_with(b"//") {
            match text[i + 2..].find('\n') {
                Some(nl) => i += 2 + nl,
                None => break,
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// True when `code` contains an `impl Drop` block whose body removes a temp folder or file.
fn has_filesystem_cleaning_drop(code: &str) -> bool {
    let mut rest = code;
    while let Some(pos) = rest.find("impl Drop ") {
        let after = &rest[pos + "impl Drop ".len()..];
        let Some(open) = after.find('{') else {
            return false;
        };
        let bytes = after.as_bytes();
        let mut depth = 0usize;
        let mut close = None;
        for (idx, &b) in bytes[open..].iter().enumerate() {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + idx);
                    break;
                }
            }
        }
        let Some(end) = close else {
            return false;
        };
        let body = &after[open..=end];
        if body.contains("remove_dir_all") || body.contains("remove_file") {
            return true;
        }
        rest = &after[end + 1..];
    }
    false
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn raii_temp_dir_guard_removes_folder_on_normal_return_and_on_panic() {
    let normal_path = {
        let dir = TempDir::new("normal");
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("nested/save.dat"), b"synthetic").unwrap();
        assert!(dir.is_dir());
        dir.0.clone()
    };
    assert!(
        !normal_path.exists(),
        "TempDir must remove {} on normal scope exit",
        normal_path.display()
    );

    let mut panicked_path = PathBuf::new();
    let unwound = catch_unwind(AssertUnwindSafe(|| {
        let dir = TempDir::new("panic");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/state.json"), b"{}").unwrap();
        panicked_path = dir.0.clone();
        assert!(panicked_path.is_dir());
        panic!("simulated test failure");
    }));
    assert!(unwound.is_err());
    assert!(
        !panicked_path.exists(),
        "TempDir must remove {} when unwinding from a panic",
        panicked_path.display()
    );
}

#[test]
fn shared_support_helpers_carry_drop_guards() {
    for support in [
        "tests/support/mirror_machine.rs",
        "tests/support/threeds_fixtures.rs",
        "tests/support_gamefiles/mod.rs",
    ] {
        let code = without_comments(
            &fs::read_to_string(support).unwrap_or_else(|e| panic!("{support}: {e}")),
        );
        assert!(
            has_filesystem_cleaning_drop(&code),
            "{support} allocates temp dirs and must define a filesystem-cleaning `impl Drop` guard"
        );
    }
}

#[test]
fn every_file_allocating_under_env_temp_dir_defines_a_filesystem_drop_guard() {
    let mut files = Vec::new();
    for dir in ["src", "tests", "3ds/src", "3ds/tests"] {
        collect_rs_files(Path::new(dir), &mut files);
    }
    files.sort();

    let mut checked = 0usize;
    let mut missing = Vec::new();
    for path in files {
        if path.file_name().and_then(|s| s.to_str()) == Some("temp_dir_hygiene.rs") {
            continue;
        }
        let code = without_comments(
            &fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
        );
        if !code.contains("temp_dir().join(") {
            continue;
        }
        checked += 1;
        if !has_filesystem_cleaning_drop(&code) {
            missing.push(path.display().to_string());
        }
    }
    assert!(
        checked >= 85,
        "expected to inspect >=85 files allocating under temp_dir(), saw {checked}"
    );
    assert!(
        missing.is_empty(),
        "files calling temp_dir().join(...) without a filesystem-cleaning `impl Drop` guard: {missing:?}"
    );
}
