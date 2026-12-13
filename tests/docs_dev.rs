//! Developer documentation checks (#381 part B): locks the slot-suffixed game id docs in
//! `include/save_relay.h` and `docs/manifest.md`, the glossary terms in `GLOSSARY.md`, the
//! ADR index and files under `docs/adr/`, and the Swift wrapper types in `docs/ios.md` against
//! the code.

use save_relay::cli::{parse, Command};
use save_relay::gamefiles::manifest::check_app_id;
use save_relay::manifest::check_id;
use std::collections::BTreeSet;

fn read(relative: &str) -> String {
    let path = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{relative}: {error}"))
        .replace("\r\n", "\n")
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn header_and_manifest_doc_match_cli_slot_suffix_and_limits() {
    // Code truth: `src/cli.rs` builds `{id}-slot-{slot}` for slots 1..=10, and `check_id`
    // enforces a 64-byte bound on the resulting suffixed id.
    let cli_src = read("src/cli.rs");
    assert!(
        cli_src.contains("format!(\"{id}-slot-{slot}\")"),
        "src/cli.rs selected_game should build <id>-slot-<slot>"
    );
    for slot in ["1", "10"] {
        let parsed = parse(&strings(&["pull", "demo-game", "--slot", slot]))
            .unwrap_or_else(|e| panic!("--slot {slot} should parse: {e}"));
        match parsed.command {
            Command::Pull { game, .. } => assert_eq!(game.id, format!("demo-game-slot-{slot}")),
            other => panic!("expected Pull, got {other:?}"),
        }
    }
    for bad in ["0", "11"] {
        assert!(
            parse(&strings(&["pull", "demo-game", "--slot", bad])).is_err(),
            "--slot {bad} must be rejected"
        );
    }
    let max_base = "a".repeat(56);
    assert!(
        check_id(&format!("{max_base}-slot-10")).is_ok(),
        "56-char base + -slot-10 (64 chars) fits check_id"
    );
    let too_long_base = "a".repeat(57);
    assert!(
        check_id(&format!("{too_long_base}-slot-10")).is_err(),
        "57-char base + -slot-10 (65 chars) exceeds check_id"
    );

    let header = read("include/save_relay.h");
    for needle in [
        "GAME IDS AND SLOTS.",
        "<game id>-slot-<n>",
        "1 to 10",
        "64-character limit",
        "56 characters",
        "save_relay_history",
        "data.game",
    ] {
        assert!(
            header.contains(needle),
            "include/save_relay.h lacks slot documentation: {needle}"
        );
    }

    let manifest_doc = read("docs/manifest.md");
    for needle in [
        "<game id>-slot-<n>",
        "1\nto 10",
        "64-character id rule",
        "56 characters",
        "save_relay_history",
    ] {
        assert!(
            manifest_doc.contains(needle),
            "docs/manifest.md lacks slot documentation: {needle}"
        );
    }
}

#[test]
fn glossary_defines_app_id_game_id_and_newer_terms() {
    let glossary = read("GLOSSARY.md");
    let terms: BTreeSet<String> = glossary
        .lines()
        .filter(|line| {
            line.starts_with("| ") && !line.starts_with("| Term ") && !line.starts_with("|---")
        })
        .filter_map(|line| line.split('|').nth(1))
        .map(|cell| cell.trim().to_lowercase())
        .collect();

    for expected in [
        "game id",
        "app id",
        "slot id",
        "strict scope",
        "checkpoint",
        "push waiting",
        "game files",
        "publisher",
        "layout",
        "host os",
        "legacy root",
        "installer checkpoint",
        "open-elsewhere mark (mark)",
        "envelope",
        "interface version",
        "host",
    ] {
        assert!(
            terms.contains(expected),
            "GLOSSARY.md lacks term '{expected}' (found {terms:?})"
        );
    }

    // Examples cited in GLOSSARY.md satisfy the real Rust validators, and app id allows
    // characters/lengths that game id rejects.
    for game_id_example in [
        "uncharted-1",
        "uncharted-shared-1",
        "steam-1234560",
        "relay-check",
        "demo-game-slot-1",
        "ffi-game-slot-2",
    ] {
        assert!(
            glossary.contains(&format!("`{game_id_example}`")),
            "GLOSSARY.md should cite game id example `{game_id_example}`"
        );
        assert!(
            check_id(game_id_example).is_ok(),
            "game id example `{game_id_example}` must pass manifest::check_id"
        );
    }
    for app_id_example in ["example-game", "uncharted-1-ios"] {
        assert!(
            glossary.contains(&format!("`{app_id_example}`")),
            "GLOSSARY.md should cite app id example `{app_id_example}`"
        );
        assert!(
            check_app_id(app_id_example).is_ok(),
            "app id example `{app_id_example}` must pass gamefiles::manifest::check_app_id"
        );
    }
    assert!(check_app_id("app.with_dot").is_ok());
    assert!(check_id("app.with_dot").is_err());
}

#[test]
fn new_adrs_exist_follow_format_and_are_listed() {
    let adr_readme = read("docs/adr/README.md");
    let adr_dir = format!("{}/docs/adr", env!("CARGO_MANIFEST_DIR"));
    let mut adr_files = Vec::new();
    for entry in std::fs::read_dir(&adr_dir).expect("docs/adr exists") {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if name.len() > 8 && name[..4].bytes().all(|b| b.is_ascii_digit()) && name.ends_with(".md")
        {
            adr_files.push(name);
        }
    }
    adr_files.sort();
    assert!(
        adr_files.len() >= 11,
        "expected at least 11 ADRs, got {adr_files:?}"
    );

    for file in &adr_files {
        assert!(
            adr_readme.contains(file),
            "docs/adr/README.md must list {file}"
        );
    }

    let expected: [(&str, &str, &[&str]); 4] = [
        (
            "0008-game-files-installer.md",
            "# 0008:",
            &[
                "src/gamefiles/",
                "HostOs",
                "storage_full",
                "destination_conflict",
                "#371",
            ],
        ),
        (
            "0009-slot-suffixed-game-ids.md",
            "# 0009:",
            &[
                "selected_game",
                "<game id>-slot-<n>",
                "check_id",
                "#240",
                "#313",
            ],
        ),
        (
            "0010-strict-manifest-scope.md",
            "# 0010:",
            &["strict_scope", "check_strict_scope", "format", "#303"],
        ),
        (
            "0011-launcher-contract.md",
            "# 0011:",
            &[
                "run_with_net",
                "save_relay_checkpoint",
                "save_relay_push_bounded",
                "push_waiting",
                "#302",
                "#364",
                "#365",
                "#373",
            ],
        ),
    ];

    for (file, heading, needles) in expected {
        let text = read(&format!("docs/adr/{file}"));
        assert!(
            text.starts_with(heading),
            "docs/adr/{file} should start with {heading}"
        );
        for section in [
            "**Decided:**",
            "## What was decided",
            "## Why",
            "## Ruled out",
        ] {
            assert!(
                text.contains(section),
                "docs/adr/{file} lacks section {section}"
            );
        }
        for needle in needles {
            assert!(
                text.contains(needle),
                "docs/adr/{file} lacks expected detail: {needle}"
            );
        }
    }
}

/// Extract every `public [final] (class|struct|protocol) <Name>` declared in a Swift source file.
fn public_swift_types(source: &str) -> Vec<String> {
    let mut types = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("public ") else {
            continue;
        };
        let rest = rest.strip_prefix("final ").unwrap_or(rest);
        let after_kind = rest
            .strip_prefix("class ")
            .or_else(|| rest.strip_prefix("struct "))
            .or_else(|| rest.strip_prefix("protocol "));
        if let Some(after) = after_kind {
            let name: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                types.push(name);
            }
        }
    }
    types
}

#[test]
fn ios_guide_matches_swift_wrapper_and_states_unverified() {
    let swift = read("bindings/ios/SaveRelay.swift");
    let modulemap = read("bindings/ios/module.modulemap");
    let ios_doc = read("docs/ios.md");

    let swift_types = public_swift_types(&swift);
    assert!(
        swift_types.len() >= 6,
        "expected >= 6 public Swift types in SaveRelay.swift, got {swift_types:?}"
    );
    for ty in &swift_types {
        assert!(
            ios_doc.contains(ty),
            "docs/ios.md must document public Swift type {ty}"
        );
    }

    assert!(modulemap.contains("module SaveRelayC"));
    assert!(ios_doc.contains("SaveRelayC"));

    for symbol in [
        "expectedInterfaceVersion",
        "interfaceVersion()",
        "gameFilesVersion",
        "errorDownloadHostBlocked",
        "kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly",
        "checkpoint(",
        "pushBounded(",
        "gameFilesDownload(",
        "gameFilesCancel()",
        "applicationWillTerminate",
    ] {
        assert!(
            swift.contains(symbol),
            "SaveRelay.swift should contain {symbol}"
        );
        assert!(
            ios_doc.contains(symbol),
            "docs/ios.md should document {symbol}"
        );
    }

    let lower = ios_doc.to_lowercase();
    assert!(
        lower.contains("not device-verified"),
        "docs/ios.md must clearly state iOS is not device-verified"
    );
    assert!(
        !lower.contains("verified on an iphone") && !lower.contains("verified on ios"),
        "docs/ios.md must not claim an unrecorded iOS device run"
    );
}

#[test]
fn ios_build_floor_and_worker_match_the_release_and_ffi() {
    let workflow = read(".github/workflows/release.yml");
    let ios_job = workflow
        .split_once("\n  ios:\n")
        .unwrap()
        .1
        .split_once("\n  verify:\n")
        .unwrap()
        .0;
    let doc = read("docs/ios.md");
    let floor = ios_job
        .split_once("IPHONEOS_DEPLOYMENT_TARGET: \"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    assert!(doc.contains(&format!("IPHONEOS_DEPLOYMENT_TARGET: \"{floor}\"")));
    assert!(doc.contains(&format!("IPHONEOS_DEPLOYMENT_TARGET={floor} cargo build")));
    assert!(ios_job.contains(&format!("-target arm64-apple-ios{floor}")));

    let ffi = read("src/ffi.rs");
    let bounded = ffi
        .split_once("fn save_relay_push_bounded(")
        .unwrap()
        .1
        .split_once("#[no_mangle]")
        .unwrap()
        .0;
    assert!(bounded.contains("session::run_bounded("));
    let session = read("src/session.rs");
    let run_bounded = session
        .split_once("pub fn run_bounded<")
        .unwrap()
        .1
        .split_once("\npub fn ")
        .unwrap()
        .0;
    assert!(run_bounded.contains("thread::Builder::new()"));
    assert!(run_bounded.contains(".spawn(move ||"));
    assert!(doc.contains("`pushBounded` starts a worker thread"));
    assert!(!doc.contains("library creates no threads"));
}

#[test]
fn installer_adr_matches_range_validation_and_error_classes() {
    use save_relay::error::{Class, Error};
    use save_relay::gamefiles::{engine::validate, RangeAnswer};

    let answer = RangeAnswer {
        status: 206,
        content_range: Some("bytes 0-1/8".into()),
        content_encoding: None,
        content_type: None,
        identity: Some("rev-1".into()),
        body: vec![0; 2],
    };
    // A valid response may be shorter than the requested four bytes.
    assert!(validate(answer.clone(), 0, 4, 8).is_ok());
    let wrong_total = validate(answer, 0, 4, 9).unwrap_err();
    assert_eq!(wrong_total.code(), "remote_changed");
    assert_eq!(wrong_total.class(), Class::Fatal);
    let revised = Error::RemoteRevised("different provider version".into());
    assert_eq!(revised.code(), wrong_total.code());
    assert_eq!(revised.class(), Class::Retryable);

    let adr = read("docs/adr/0008-game-files-installer.md");
    for fact in [
        "shorter chunks are allowed",
        "total-size mismatch is `remote_changed` (class `fatal`)",
        "`remote_changed` (class `retryable`)",
        "`session.json` is written at run start and on completion",
        "final chunk is verified and published without a new offset checkpoint",
    ] {
        assert!(adr.contains(fact), "installer ADR lacks {fact}");
    }
}

#[test]
fn scope_and_recovery_docs_preserve_bookkeeping_and_normal_sync_rules() {
    let scope = read("docs/adr/0010-strict-manifest-scope.md");
    assert!(scope.contains("Local bookkeeping may already have changed"));
    assert!(scope.contains("selected history entry"));
    let sync = read("src/sync.rs");
    let exit_flag = sync.find(".mark_push_waiting(id, s.now)").unwrap();
    let scope_check = sync
        .find("check_strict_scope(game, &state.save_set())?")
        .unwrap();
    assert!(exit_flag < scope_check);

    // The marker is reported by status; it is not an input to the sync planner.
    // In particular, a mark elsewhere must still hold a pull with pending local changes.
    use save_relay::plan::{decide_with_mark, Decision, Intent, ServerView};
    use save_relay::presence::Hold;
    use save_relay::scan::{FileEntry, SaveSet};
    let local = SaveSet {
        files: vec![FileEntry {
            path: "progress.sav".into(),
            size: 1,
            mtime: 0,
            sha256: "a".repeat(64),
        }],
    };
    assert_eq!(
        decide_with_mark(
            Intent::Launch,
            &Hold::Free,
            false,
            &local,
            None,
            &ServerView::Empty
        ),
        Decision::Push
    );
    assert_eq!(
        decide_with_mark(
            Intent::Launch,
            &Hold::Elsewhere {
                device: "other-device".into(),
                since: "2026-12-05T00:00:00Z".into()
            },
            false,
            &local,
            None,
            &ServerView::Empty,
        ),
        Decision::Held
    );
    for path in ["docs/ios.md", "docs/adr/0011-launcher-contract.md"] {
        assert!(read(path).contains("normal sync rules"), "{path}");
    }
    // Errors have no data object, so requiring data.game in every envelope is impossible.
    let error: serde_json::Value = serde_json::from_str(&save_relay::api::failure(
        "pull",
        &save_relay::error::Error::NotSetUp,
    ))
    .unwrap();
    assert!(error.get("data").is_none());
    for path in [
        "include/save_relay.h",
        "docs/manifest.md",
        "docs/adr/0009-slot-suffixed-game-ids.md",
    ] {
        assert!(
            read(path).contains("Error envelopes have no `data.game`"),
            "{path}"
        );
    }
}

#[test]
fn dev_docs_have_no_private_details() {
    for path in [
        "GLOSSARY.md",
        "docs/manifest.md",
        "docs/ios.md",
        "docs/adr/README.md",
        "docs/adr/0008-game-files-installer.md",
        "docs/adr/0009-slot-suffixed-game-ids.md",
        "docs/adr/0010-strict-manifest-scope.md",
        "docs/adr/0011-launcher-contract.md",
    ] {
        let text = read(path);
        for private in ["/home/", "C:\\Users", "@gmail", "@example"] {
            assert!(
                !text.contains(private),
                "{path} must not contain private detail marker {private}"
            );
        }
    }
}
