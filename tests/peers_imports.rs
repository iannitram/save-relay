//! Locked test for #616: every file whose header credits a peer is listed in `PEERS.md`'s
//! `## Imported code` table by its exact repo-relative path in backticks, and so is every file
//! that `NOTICE` names as a place peer code is used.
//!
//! Std only, no new dependency. The tree walk skips `target` and any file that is not UTF-8 text.

use std::fs;
use std::path::{Path, PathBuf};

const ROOTS: [&str; 4] = ["src", "tests", "bindings", "3ds"];
const FIRST_LINES: usize = 40;
/// Split so this file's own header does not match itself when it walks `tests/`.
const MARKER: &str = concat!("Adapted", " from");

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "target" || name == ".git" {
            continue;
        }
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            collect_files(&path, out);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
}

/// Every file under the walked roots whose first lines carry an credit header (MARKER), as a
/// repo-relative path with `/` separators.
fn adapted_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for dir in ROOTS {
        collect_files(&root.join(dir), &mut files);
    }
    let mut adapted = Vec::new();
    for path in files {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let marked = text
            .lines()
            .take(FIRST_LINES)
            .any(|line| line.contains(MARKER));
        if marked {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            adapted.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    adapted.sort();
    adapted
}

/// Repo-relative paths that `NOTICE` names (a token starting `src/`, `tests/`, `bindings/` or
/// `3ds/`, cut at any character a path cannot hold) and that exist as files here. Upstream
/// paths such as `crates/core/src/hub.rs` start with another folder and are not picked up.
fn notice_files(root: &Path) -> Vec<String> {
    let notice = fs::read_to_string(root.join("NOTICE"))
        .expect("read NOTICE")
        .replace("\r\n", "\n");
    let mut found = Vec::new();
    for token in notice.split(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c))) {
        let token = token.trim_end_matches('.');
        let ours = ["src/", "tests/", "bindings/", "3ds/"]
            .iter()
            .any(|prefix| token.starts_with(prefix));
        if ours && root.join(token).is_file() && !found.iter().any(|f| f == token) {
            found.push(token.to_string());
        }
    }
    found.sort();
    found
}

/// The text between the `## Imported code` heading and the next `## ` heading.
fn imported_code(peers: &str) -> String {
    let heading = "## Imported code";
    let start = peers
        .find(heading)
        .expect("PEERS.md has an `## Imported code` heading");
    let body = &peers[start..];
    let rest = &body[heading.len()..];
    let end = match rest.find("\n## ") {
        Some(at) => heading.len() + at,
        None => body.len(),
    };
    body[..end].to_string()
}

#[test]
fn every_adapted_or_noticed_file_is_in_the_peers_imported_code_table() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let peers = fs::read_to_string(root.join("PEERS.md"))
        .expect("read PEERS.md")
        .replace("\r\n", "\n");
    let table = imported_code(&peers);

    let mut missing = adapted_files(root);
    missing.extend(notice_files(root));
    missing.sort();
    missing.dedup();
    missing.retain(|path| !table.contains(&format!("`{path}`")));

    assert!(
        missing.is_empty(),
        "PEERS.md's `## Imported code` table omits {} file(s):\n{}",
        missing.len(),
        missing.join("\n")
    );
}
