//! Regression tests for target layout in `Cargo.toml` (#782): `[lib]` builds `lib` and
//! `staticlib` (`libsave_relay.a` for iOS and Android's JNI link) without a `cdylib` target that
//! collides with `[[bin]] name = "save-relay"` on `save_relay.pdb` under `x86_64-pc-windows-msvc`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn create(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "save-relay-{label}-{}-{stamp}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp target dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Parses non-comment key-value lines inside each TOML table header (`[lib]`, `[[bin]]`, ...).
fn table_entries(manifest: &str, wanted_header: &str) -> Vec<(String, String)> {
    let mut current = "";
    let mut entries = Vec::new();
    for raw_line in manifest.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = line;
            continue;
        }
        if current == wanted_header {
            if let Some((key, value)) = line.split_once('=') {
                entries.push((key.trim().to_string(), value.trim().to_string()));
            }
        }
    }
    entries
}

fn parse_string_array(raw: &str) -> Vec<String> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .expect("TOML array");
    inner
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| {
            item.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .expect("quoted string item")
                .to_string()
        })
        .collect()
}

#[test]
fn cargo_toml_keeps_lib_staticlib_and_bin_names_without_cdylib_collision() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");

    let lib = table_entries(&manifest, "[lib]");
    let lib_name = lib
        .iter()
        .find(|(k, _)| k == "name")
        .map(|(_, v)| v.as_str());
    assert_eq!(lib_name, Some("\"save_relay\""));

    let crate_types = lib
        .iter()
        .find(|(k, _)| k == "crate-type")
        .map(|(_, v)| parse_string_array(v))
        .expect("[lib] defines crate-type");
    assert!(
        crate_types.iter().any(|t| t == "lib"),
        "missing Rust lib target: {crate_types:?}"
    );
    assert!(
        crate_types.iter().any(|t| t == "staticlib"),
        "missing staticlib target for mobile archives: {crate_types:?}"
    );
    assert!(
        !crate_types.iter().any(|t| t == "cdylib"),
        "cdylib collides with save-relay.exe on save_relay.pdb under MSVC: {crate_types:?}"
    );

    let bin = table_entries(&manifest, "[[bin]]");
    let bin_name = bin
        .iter()
        .find(|(k, _)| k == "name")
        .map(|(_, v)| v.as_str());
    assert_eq!(bin_name, Some("\"save-relay\""));
}

#[test]
fn windows_msvc_target_plan_emits_no_pdb_filename_collision_warning() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp = TempDir::create("msvc-pdb");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());

    let output = Command::new(cargo)
        .current_dir(root)
        .env_remove("CARGO_PROFILE_DEV_DEBUG")
        .args([
            "build",
            "--locked",
            "--target",
            "x86_64-pc-windows-msvc",
            "--target-dir",
        ])
        .arg(temp.path())
        .output()
        .expect("invoke cargo build for x86_64-pc-windows-msvc");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("output filename collision"),
        "unexpected filename collision warning:\n{stderr}"
    );
    assert!(
        !stderr.contains("save_relay.pdb"),
        "unexpected save_relay.pdb warning:\n{stderr}"
    );
    if cfg!(all(
        target_os = "windows",
        target_arch = "x86_64",
        target_env = "msvc"
    )) {
        assert!(
            output.status.success(),
            "cargo build failed on Windows MSVC:\n{stderr}"
        );
    }
}
