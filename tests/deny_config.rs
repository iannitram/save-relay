//! The dependency audit config (roadmap K16, SR-DEP-1): yanked crates fail CI and the
//! three serde crates are not on the yanked 1.0.229 release.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// Versions of the package `name` listed in a Cargo.lock text.
fn lock_versions(lock: &str, name: &str) -> Vec<String> {
    let header = format!("name = \"{name}\"");
    let lines: Vec<&str> = lock.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim() == header {
            if let Some(next) = lines.get(i + 1) {
                if let Some(v) = next.trim().strip_prefix("version = \"") {
                    out.push(v.trim_end_matches('"').to_string());
                }
            }
        }
    }
    out
}

#[test]
fn deny_toml_fails_on_yanked_crates() {
    let deny = read("deny.toml");
    let set = deny.lines().any(|l| {
        let l = l.trim();
        !l.starts_with('#') && l.replace(' ', "") == "yanked=\"deny\""
    });
    assert!(
        set,
        "deny.toml must have a non-comment line: yanked = \"deny\""
    );
}

#[test]
fn serde_crates_are_off_the_yanked_release() {
    for lock in ["Cargo.lock", "3ds/Cargo.lock"] {
        let text = read(lock);
        for name in ["serde", "serde_core", "serde_derive"] {
            let versions = lock_versions(&text, name);
            assert!(!versions.is_empty(), "{lock}: {name} not found");
            for v in versions {
                assert_ne!(v, "1.0.229", "{lock}: {name} is still the yanked 1.0.229");
            }
        }
    }
}
