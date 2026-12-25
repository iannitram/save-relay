//! The installer contract is worded once (#371): pause, the layout, the legacy root and the
//! free-space check read the same in `SPEC.md`, `docs/assets.md`, the C header and the two
//! wrappers. This reads the files; it fails when one of them drifts.

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// Text with comment markers, quotes, code marks and line breaks removed, so the same sentence
/// compares equal in Markdown, a C comment and a Kotlin or Swift comment.
fn plain(text: &str) -> String {
    let mut words = Vec::new();
    for line in text.lines() {
        let line = line.trim_start();
        let line = line
            .strip_prefix("///")
            .or_else(|| line.strip_prefix("//"))
            .or_else(|| line.strip_prefix("*"))
            .unwrap_or(line);
        words.extend(line.split_whitespace().map(str::to_string));
    }
    words.join(" ").replace(['"', '`'], "")
}

const PAUSE: &str = "Pause is cancel: there is no separate pause call and no paused state. \
A cancel stops the download after the chunk in flight is durable and keeps the checkpoint, \
and the next download call continues from it; only cleanup discards the checkpoint. \
One download runs at a time per process; a second answers busy.";

#[test]
fn pause_is_worded_the_same_in_the_spec_the_design_the_header_and_the_wrappers() {
    for path in [
        "SPEC.md",
        "docs/assets.md",
        "include/save_relay.h",
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
        "bindings/ios/SaveRelay.swift",
    ] {
        let text = plain(&read(path));
        assert_eq!(
            text.matches(PAUSE).count(),
            1,
            "{path} must state the pause wording exactly once"
        );
    }
    // No file promises a pause the library does not have.
    for path in ["SPEC.md", "docs/assets.md", "include/save_relay.h"] {
        let text = plain(&read(path)).to_lowercase();
        for stale in ["pause as a state", "separate paused", "pause/cancel"] {
            assert!(!text.contains(stale), "{path} still says '{stale}'");
        }
    }
}

#[test]
fn the_header_documents_each_item_of_the_installer_contract() {
    let header = plain(&read("include/save_relay.h"));
    for needle in [
        // The standard layout, with the OS chosen by the host.
        "LAYOUT. The standard layout is game-files/<app_id>/<os>/manifest.json",
        "the host decides it, never a manifest",
        // The flat layout of version 1, read in place.
        "the flat layout of version 1 is read in place",
        // The legacy root, from the phone.
        "LEGACY ROOT.",
        "acnh-universal-game/android",
        "there is no migration",
        "save_relay_game_files_plan_legacy(",
        "save_relay_game_files_download_legacy(",
        "save_relay_game_files_download_read_only(",
        "A partial legacy folder",
        // Free space and a full account.
        "FREE SPACE.",
        "storage_full (class fatal",
        "account_full",
        // The version that carries them.
        "The version of the game-files interface above: 7.",
    ] {
        assert!(header.contains(needle), "the header lacks: {needle}");
    }
}

#[test]
fn the_spec_and_the_design_name_the_same_layout_codes_and_calls() {
    let spec = plain(&read("SPEC.md"));
    let design = plain(&read("docs/assets.md"));
    for needle in ["game-files/<app>/<os>/", "storage_full", "account_full"] {
        assert!(spec.contains(needle), "SPEC.md lacks: {needle}");
    }
    for needle in [
        "game-files/<app-id>/<os>/manifest.json",
        "save_relay_game_files_plan_legacy",
        "save_relay_game_files_download_legacy",
        "save_relay_game_files_download_read_only",
        "gameFilesPlanLegacy",
        "save_relay_game_files_publish_external",
        "storage_full",
        "account_full",
        "game-files interface version 7",
    ] {
        assert!(design.contains(needle), "docs/assets.md lacks: {needle}");
    }
}
