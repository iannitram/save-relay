//! CHANGELOG.md's Unreleased section has a line for every PR merged since v1.0.0-rc.3
//! (issue: the CHANGELOG catch-up), newest first, and the released sections are untouched.

/// Line endings normalized: a Windows checkout may have CRLF.
fn changelog() -> String {
    include_str!("../CHANGELOG.md").replace("\r\n", "\n")
}

/// (issue, PR) merged since rc.3; a line may name either number. 0: name the PR (no issue, or
/// an issue two PRs share).
const MERGED: [(u32, u32); 29] = [
    (343, 344),
    (346, 350),
    (347, 351),
    (348, 352),
    (345, 354),
    (342, 358),
    (355, 359),
    (357, 361),
    (356, 362),
    (360, 363),
    (349, 366),
    (364, 367),
    (365, 368),
    (341, 369),
    (0, 400),
    (405, 406),
    (372, 407),
    (383, 408),
    (377, 410),
    (371, 411),
    (378, 412),
    (375, 413),
    (414, 415),
    (374, 417),
    (0, 418),
    (0, 419),
    (420, 421),
    (334, 426),
    (373, 424),
];

/// The text after `heading` up to the next `## ` heading.
fn section(heading: &str) -> String {
    let text = changelog();
    let start = text
        .find(heading)
        .unwrap_or_else(|| panic!("no `{heading}` in CHANGELOG.md"));
    let body = &text[start + heading.len()..];
    let end = body.find("\n## ").unwrap_or(body.len());
    body[..end].to_string()
}

fn unreleased() -> String {
    section("## Unreleased\n")
}

/// `#<n>` followed by something that is not a digit.
fn mentions(text: &str, n: u32) -> bool {
    let needle = format!("#{n}");
    text.match_indices(&needle).any(|(at, _)| {
        !text[at + needle.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    })
}

fn entries() -> Vec<String> {
    unreleased()
        .lines()
        .filter(|line| line.starts_with("- "))
        .map(String::from)
        .collect()
}

#[test]
fn every_pr_merged_since_rc3_has_a_line() {
    let text = unreleased();
    let missing: Vec<String> = MERGED
        .iter()
        .filter(|(issue, pr)| !mentions(&text, *pr) && (*issue == 0 || !mentions(&text, *issue)))
        .map(|(issue, pr)| format!("PR #{pr} (issue #{issue})"))
        .collect();
    assert!(missing.is_empty(), "no Unreleased line for {missing:?}");
}

#[test]
fn the_four_existing_lines_stay() {
    let text = unreleased();
    for start in [
        "- 2026-12-05 Installer contract gaps closed before the game-files C interface is frozen (#371",
        "- 2026-12-05 Owner ruling, relayed by the Project Manager: \"Keep the lock until quit (Recommended)\".",
        "- 2026-12-05 `save-relay uninstall [--forget] [--yes] [--dry-run]` (#383, K19)",
        "- 2026-12-05 Peer import for the 3DS console app (#405,",
    ] {
        assert!(text.contains(start), "lost: {start}");
    }
}

#[test]
fn each_line_starts_with_a_date() {
    for line in entries() {
        let date = line.get(2..12).unwrap_or("");
        let ok = date.len() == 10
            && date.chars().enumerate().all(|(i, c)| {
                if i == 4 || i == 7 {
                    c == '-'
                } else {
                    c.is_ascii_digit()
                }
            })
            && line.as_bytes().get(12) == Some(&b' ');
        assert!(ok, "no `- YYYY-MM-DD ` start: {line}");
    }
}

#[test]
fn newest_first() {
    let lines = entries();
    let dates: Vec<&str> = lines.iter().map(|line| &line[2..12]).collect();
    for pair in dates.windows(2) {
        assert!(pair[0] >= pair[1], "{} comes before {}", pair[0], pair[1]);
    }
}

#[test]
fn no_line_claims_a_device_check() {
    for line in entries() {
        let lower = line.to_lowercase();
        let claims = lower.contains("device-verified") && !lower.contains("not device-verified");
        assert!(!claims, "claims a device check: {line}");
        assert!(
            !lower.contains("verified on "),
            "claims a device check: {line}"
        );
    }
}

#[test]
fn the_released_sections_are_unchanged() {
    let rc3 = section("## v1.0.0-rc.3\n");
    assert!(rc3.starts_with("\n- 2026-11-26 PR #339 (`1bb84b8`; the commit title says #338)"));
    assert!(rc3.contains(
        "- 2026-11-22 PR #304 (`7bfe1df`): `PEERS.md`: upstream and peers at the repo root."
    ));
    assert!(section("## v1.0.0-rc.2\n")
        .starts_with("\n- 2026-11-18 v1.0.0-rc.2: the release now ships the iOS library (#288)"));
    assert!(
        section("## v1.0.0-rc.1\n").starts_with("\n- 2026-11-16 #36: Google (project `save-relay`")
    );
    let text = changelog();
    let unreleased_at = text.find("## Unreleased\n").unwrap();
    let rc3_at = text.find("## v1.0.0-rc.3\n").unwrap();
    assert!(unreleased_at < rc3_at, "Unreleased comes first");
}
