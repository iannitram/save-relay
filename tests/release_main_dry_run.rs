//! Locked tests for #615: the release dry run also runs on every push to `main`, while secrets,
//! the protected `release` environment and the release attach stay gated on a `v*` tag.
//!
//! Text checks over `.github/workflows/release.yml` and `docs/code-map.md`. Line endings are
//! normalized because a Windows checkout may have CRLF.

/// The release workflow, CRLF normalized.
fn workflow() -> String {
    include_str!("../.github/workflows/release.yml").replace("\r\n", "\n")
}

/// The code map, CRLF normalized.
fn code_map() -> String {
    include_str!("../docs/code-map.md").replace("\r\n", "\n")
}

/// The lines under `header` (a line whose trimmed text is `header`) that are indented deeper than
/// it, up to the next line at the same or a shallower indent.
fn indented_block<'a>(lines: &[&'a str], header: &str) -> Vec<&'a str> {
    let mut block = Vec::new();
    let mut header_indent = None;
    for &line in lines {
        match header_indent {
            None => {
                if line.trim() == header {
                    header_indent = Some(line.len() - line.trim_start().len());
                }
            }
            Some(indent) => {
                if line.trim().is_empty() || line.len() - line.trim_start().len() > indent {
                    block.push(line);
                } else {
                    break;
                }
            }
        }
    }
    block
}

/// A line is tag-gated when it tests either the ref prefix or the ref type.
fn has_tag_test(line: &str) -> bool {
    line.contains("startsWith(github.ref, 'refs/tags/')")
        || line.contains("github.ref_type == 'tag'")
}

/// A line that reads an actual secret reference (`secrets.<NAME>`), not a sentence ending in
/// "secrets." or an inline comment.
fn reads_a_secret(line: &str) -> bool {
    let mut rest = line;
    while let Some(at) = rest.find("secrets.") {
        let after = &rest[at + "secrets.".len()..];
        match after.chars().next() {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => return true,
            _ => rest = after,
        }
    }
    false
}

/// Comment lines cannot run anything, so the gating checks below only look at YAML.
fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

/// Whether the workflow's `push` trigger already builds on `main`. Until it does, a plain
/// `github.event_name == 'push'` can only be a tag, so the tag-gating checks do not apply yet.
fn push_trigger_builds_main(lines: &[&str]) -> bool {
    let on_block = indented_block(lines, "on:");
    let push = indented_block(&on_block, "push:").join("\n");
    push.contains("branches:") && push.contains("main")
}

#[test]
fn release_runs_on_pushes_to_main() {
    let text = workflow();
    let lines: Vec<&str> = text.lines().collect();
    let on_block = indented_block(&lines, "on:");
    assert!(!on_block.is_empty(), "release.yml has an `on:` block");
    let push = indented_block(&on_block, "push:");
    assert!(!push.is_empty(), "the `on:` block has a `push:` trigger");
    let push = push.join("\n");
    assert!(push.contains("tags:"), "the push trigger lists tags:");
    assert!(push.contains("v*"), "the push trigger builds on a v* tag");
    assert!(
        push.contains("branches:"),
        "the push trigger lists branches:\n{push}"
    );
    assert!(
        push.contains("main"),
        "the push trigger builds on main:\n{push}"
    );
}

#[test]
fn only_a_tag_run_reads_a_secret_or_attaches_a_release() {
    let text = workflow();
    let lines: Vec<&str> = text.lines().collect();

    // Until a push to main is enabled, every `event_name == 'push'` is a tag, so there is nothing
    // to gate. Adding the branches trigger without moving the gating is what this test forbids.
    if !push_trigger_builds_main(&lines) {
        return;
    }

    let mut ungated_push = Vec::new();
    let mut ungated_secret = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        if is_comment(line) {
            continue;
        }
        if line.contains("github.event_name == 'push'") && !has_tag_test(line) {
            ungated_push.push(format!("line {}: {}", n + 1, line.trim()));
        }
        if reads_a_secret(line) && !line.contains("secrets.GITHUB_TOKEN") && !has_tag_test(line) {
            ungated_secret.push(format!("line {}: {}", n + 1, line.trim()));
        }
    }
    assert!(
        ungated_push.is_empty(),
        "these lines treat a main push like a tag push:\n{}",
        ungated_push.join("\n")
    );
    assert!(
        ungated_secret.is_empty(),
        "these lines read a secret without a tag test:\n{}",
        ungated_secret.join("\n")
    );

    let attach = lines
        .iter()
        .position(|line| line.contains("Attach to the GitHub release"))
        .expect("release.yml has the Attach to the GitHub release step");
    let condition = lines[attach..]
        .iter()
        .take(6)
        .find(|line| line.trim_start().starts_with("if:"))
        .expect("the attach step has an `if:`");
    assert!(
        has_tag_test(condition),
        "the attach step must run only for a tag: {}",
        condition.trim()
    );
}

#[test]
fn the_main_dry_run_never_cancels() {
    let text = workflow();
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("cancel-in-progress:"))
        .expect("release.yml sets cancel-in-progress");
    assert_eq!(
        line.trim(),
        "cancel-in-progress: ${{ github.event_name == 'pull_request' }}",
        "a push to main must not cancel a running dry run"
    );
}

#[test]
fn code_map_says_the_dry_run_runs_on_main() {
    let map = code_map();
    let stale = "The release dry run does not run on pushes to `main`";
    assert!(!map.contains(stale), "code-map.md still says: {stale}");
    let row = map
        .lines()
        .find(|line| line.starts_with("| `.github/workflows/release.yml`"))
        .expect("code-map.md has the release.yml row");
    assert!(
        row.contains("push to `main`") || row.contains("pushes to `main`"),
        "the release.yml row must say the dry run also runs on main: {row}"
    );
}
