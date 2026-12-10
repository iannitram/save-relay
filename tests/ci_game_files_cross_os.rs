//! The installer's command line runs against a real WebDAV server on all three operating systems
//! (SR-GF-CI-1, M19): the `integration` job's Windows and macOS legs run
//! `tests/cli_game_files_webdav.rs` (ignored by default) against rclone, as the Linux leg does
//! against Nextcloud. Plain text checks of the workflow and the test file; std only.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The text of the `integration:` job, up to the next job at the same indent.
fn integration_job() -> String {
    let workflow = read(".github/workflows/check.yml");
    let mut out = String::new();
    let mut inside = false;
    for line in workflow.lines() {
        if line == "  integration:" {
            inside = true;
            continue;
        }
        if inside && !line.is_empty() && !line.starts_with("   ") && !line.starts_with('#') {
            break;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    assert!(inside, "check.yml has no `integration:` job");
    out
}

/// The text of one step of the integration job, from its `- name:` line to the next step.
fn step(job: &str, name_part: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in job.lines() {
        let is_step = line.trim_start().starts_with("- name:");
        if is_step && line.contains(name_part) {
            inside = true;
        } else if is_step && inside {
            break;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[test]
fn the_cli_game_files_test_file_exists_and_is_ignored_by_default() {
    let text = read("tests/cli_game_files_webdav.rs");
    assert!(
        text.contains("#[ignore"),
        "the WebDAV game-files CLI test must be #[ignore]d"
    );
}

#[test]
fn windows_and_macos_legs_run_it_against_rclone() {
    let job = integration_job();
    for os in ["Windows", "macOS"] {
        let leg = step(&job, &format!("Integration tests ({os}"));
        assert!(
            !leg.is_empty(),
            "no `Integration tests ({os}, ...)` step in the integration job"
        );
        assert!(
            leg.contains("--test cli_game_files_webdav"),
            "the {os} leg does not run `cargo test --test cli_game_files_webdav -- --ignored`"
        );
    }
}
