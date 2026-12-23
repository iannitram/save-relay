//! Documentation contract tests for `docs/hub.md`, `docs/adr/0012-saves-and-installs-on-two-clouds.md`,
//! and `docs/adr/0013-home-network-hub.md` (#621, #709).

use std::collections::BTreeSet;
use std::path::Path;

/// Read a repository-relative UTF-8 text file with normalized `\n` line endings.
fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// Extract relative Markdown link targets `[label](target)` outside fenced code blocks.
fn relative_markdown_targets(markdown: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = line.as_bytes();
        let mut idx = 0;
        while idx + 3 < bytes.len() {
            if bytes[idx] == b']' && bytes[idx + 1] == b'(' {
                let start = idx + 2;
                if let Some(rel_end) = line[start..].find(')') {
                    let raw = line[start..start + rel_end].trim();
                    let path_part = raw.split('#').next().unwrap_or("").trim();
                    if !path_part.is_empty()
                        && !path_part.starts_with("http://")
                        && !path_part.starts_with("https://")
                        && !path_part.starts_with("mailto:")
                    {
                        targets.push(path_part.to_string());
                    }
                    idx = start + rel_end + 1;
                    continue;
                }
            }
            idx += 1;
        }
    }
    targets
}

/// Extract string-literal subcommand arms from `pub(super) fn parse` in `src/cli/hub.rs`.
fn parsed_hub_subcommands_from_source(cli_hub_src: &str) -> BTreeSet<String> {
    let body = cli_hub_src
        .split_once("pub(super) fn parse(")
        .expect("src/cli/hub.rs defines pub(super) fn parse")
        .1;
    let match_body = body
        .split_once("match *sub {")
        .expect("src/cli/hub.rs matches *sub")
        .1;
    let mut subs = BTreeSet::new();
    for line in match_body.lines() {
        let trimmed = line.trim_start();
        // Top-level subcommand arms in `match *sub` are indented 8 spaces: `"find" => {`.
        if line.starts_with("        \"") && !line.starts_with("            ") {
            if let Some(rest) = trimmed.strip_prefix('"') {
                if let Some((token, after)) = rest.split_once('"') {
                    if after.trim_start().starts_with("=>")
                        && token.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                    {
                        subs.insert(token.to_string());
                    }
                }
            }
        }
        if line.starts_with('}') {
            break;
        }
    }
    subs
}

/// Verify `docs/hub.md` states device-verification status, links #533 and #536, and contains no non-credit ACNH text.
#[test]
fn hub_guide_states_verification_status_and_keeps_acnh_to_credit_only() {
    let hub_doc = read("docs/hub.md");
    let lower = hub_doc.to_lowercase();

    assert!(
        lower.contains("not yet device-verified"),
        "docs/hub.md must state the hub is not yet device-verified"
    );
    assert!(
        !lower.contains("verified on"),
        "docs/hub.md must not claim an unrecorded device verification"
    );
    for issue in ["#533", "#536"] {
        assert!(
            hub_doc.contains(issue),
            "docs/hub.md must link device check issue {issue}"
        );
    }

    let acnh_lines: Vec<(usize, &str)> = hub_doc
        .lines()
        .enumerate()
        .filter(|(_, line)| line.to_ascii_lowercase().contains("acnh"))
        .collect();
    assert!(
        !acnh_lines.is_empty(),
        "docs/hub.md should credit iannitram/ACNH-Universal"
    );
    for (idx, line) in &acnh_lines {
        assert!(
            line.contains("Credit:") && line.contains("iannitram/ACNH-Universal"),
            "docs/hub.md line {} mentions acnh outside an attribution line: {line}",
            idx + 1
        );
    }
}

/// Verify `docs/hub.md` documents all 10 hub subcommands and flags, plus every subcommand present in `src/cli/hub.rs`.
#[test]
fn hub_guide_documents_every_hub_subcommand_and_flag() {
    let hub_doc = read("docs/hub.md");
    let cli_hub_src = read("src/cli/hub.rs");

    let source_subs = parsed_hub_subcommands_from_source(&cli_hub_src);
    assert!(
        source_subs.len() >= 7,
        "expected at least 7 parsed hub subcommands in src/cli/hub.rs, got {source_subs:?}"
    );

    let mut required_subs = source_subs;
    for sub in [
        "publish", "serve", "find", "pair", "paired", "pull", "peers", "forget", "report", "fleet",
    ] {
        required_subs.insert(sub.to_string());
    }

    for sub in &required_subs {
        let full = format!("save-relay hub {sub}");
        assert!(
            hub_doc.contains(&full),
            "docs/hub.md must document `{full}`"
        );
    }

    for needle in [
        "--app <id>",
        "--os <os>",
        "--from <dir>",
        "--build-id <id>",
        "--name <name>",
        "--address <ip:port>",
        "--pair",
        "--wait-ms <n>",
        "--hub <name>",
        "--dest <dir>",
        "--state <dir>",
        "<name>",
        "save-relay hub serve   --app <id> --name <name> --address <ip:port> [--pair]",
        "save_relay_hub_version()",
        "save_relay_hub_discover(app_id, timeout_ms)",
        "save_relay_hub_paired(app_id)",
        "save_relay_hub_pair_start(app_id, address, hub_name)",
        "save_relay_hub_pair_finish(accept)",
        "save_relay_hub_pull(app_id, address, dest_dir, state_dir)",
        "relay.hubDiscover(context, appId, timeoutMs)",
        "relay.hubPaired(appId)",
        "relay.hubPairStart(appId, address, hubName)",
        "relay.hubPairFinish(accept)",
        "relay.hubPull(context, appId, address, destDir, stateDir)",
        "save_relay_game_files_progress",
        "save_relay_game_files_cancel",
        "hubVersion",
        "hubDiscover",
        "hubPaired",
        "hubPairStart",
        "hubPairFinish",
        "hubPull",
        "hubProgress",
        "hubCancel",
        "WifiManager.MulticastLock",
        "hub.log",
        "1 MiB",
    ] {
        assert!(
            hub_doc.contains(needle),
            "docs/hub.md lacks required detail: {needle}"
        );
    }

    let android_doc = read("docs/android.md");
    for sig in [
        "save_relay_hub_discover(app_id, timeout_ms)",
        "save_relay_hub_paired(app_id)",
        "save_relay_hub_pair_start(app_id, address, hub_name)",
        "save_relay_hub_pair_finish(accept)",
        "save_relay_hub_pull(app_id, address, dest_dir, state_dir)",
        "relay.hubDiscover(context, appId, timeoutMs)",
        "relay.hubPaired(appId)",
        "relay.hubPairStart(appId, address, hubName)",
        "relay.hubPairFinish(accept)",
        "relay.hubPull(context, appId, address, destDir, stateDir)",
        "HubMulticastLock",
    ] {
        assert!(
            android_doc.contains(sig),
            "docs/android.md lacks exact shipped hub signature: {sig}"
        );
    }
}

/// Verify `cli::usage()` hub lines and live `save_relay::hub` constants match `docs/hub.md` and ADR 0013.
#[cfg(feature = "hub")]
#[test]
fn hub_guide_and_adr_match_live_cli_usage_and_wire_constants() {
    use std::net::IpAddr;

    let hub_doc = read("docs/hub.md");
    let adr_0013 = read("docs/adr/0013-home-network-hub.md");
    let usage = save_relay::cli::usage();

    let mut usage_subs = BTreeSet::new();
    for line in usage.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("hub ") {
            if let Some(sub) = rest.split_whitespace().next() {
                usage_subs.insert(sub.to_string());
            }
        }
    }
    assert!(
        usage_subs.len() >= 7,
        "cli::usage() should list hub subcommands when feature `hub` is enabled, got {usage_subs:?}"
    );
    for sub in &usage_subs {
        let full = format!("save-relay hub {sub}");
        assert!(
            hub_doc.contains(&full),
            "cli::usage() lists `hub {sub}`, which is missing from docs/hub.md"
        );
    }

    assert_eq!(save_relay::hub::SERVICE, "_save-relay._tcp.local.");
    assert_eq!(save_relay::hub::PEERS_FILE, "peers.json");
    assert_eq!(save_relay::hub::HUB_FILE, "hub.json");
    assert_eq!(save_relay::hub::CHUNK_SIZE, 64 * 1024);
    assert_eq!(save_relay::hub::MAX_CONNECTIONS, 32);
    assert_eq!(save_relay::hub::CODE_LIFETIME.as_secs(), 5 * 60);
    assert_eq!(save_relay::hub::PAIR_WAIT.as_secs(), 2 * 60);
    assert_eq!(save_relay::hub::MAX_FAILED_ATTEMPTS, 3);
    assert_eq!(save_relay::hub::REQUEST_TIMEOUT.as_secs(), 10);

    for allowed in [
        "127.0.0.1",
        "10.0.0.5",
        "172.16.4.9",
        "192.168.1.20",
        "169.254.10.20",
        "100.64.0.1",
        "100.101.102.103",
        "::1",
        "fd7a:115c:a1e0::1",
        "fe80::1",
    ] {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(
            save_relay::hub::is_home_network(ip),
            "{allowed} must be accepted by hub::is_home_network"
        );
    }
    for refused in ["8.8.8.8", "2001:4860:4860::8888", "::ffff:192.168.1.1"] {
        let ip: IpAddr = refused.parse().unwrap();
        assert!(
            !save_relay::hub::is_home_network(ip),
            "{refused} must be rejected by hub::is_home_network"
        );
    }

    for doc in [&hub_doc, &adr_0013] {
        for needle in [
            save_relay::hub::SERVICE,
            save_relay::hub::PEERS_FILE,
            save_relay::hub::HUB_FILE,
            "100.64.0.0/10",
            "fc00::/7",
            "::ffff:",
            "is_home_network",
            "ChaCha20-Poly1305",
            "X25519",
            "HKDF",
            "CredentialStore",
            "64 KiB",
            "hub.log",
        ] {
            assert!(doc.contains(needle), "hub documentation lacks {needle}");
        }
    }
}

/// Verify relative Markdown links resolve and new docs contain no private paths or email addresses.
#[test]
fn hub_and_two_cloud_docs_links_resolve_and_carry_no_private_details() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let checked_docs = [
        "docs/hub.md",
        "docs/adr/0012-saves-and-installs-on-two-clouds.md",
        "docs/adr/0013-home-network-hub.md",
        "docs/adr/0002-storage-backends.md",
        "docs/adr/0005-3ds-direct-to-dropbox.md",
        "docs/adr/README.md",
        "docs/services.md",
        "docs/assets.md",
        "docs/android.md",
        "docs/PRIVACY.md",
        "SECURITY.md",
        "README.md",
    ];

    for rel in checked_docs {
        let content = read(rel);
        let parent = root.join(rel).parent().unwrap().to_path_buf();
        for target in relative_markdown_targets(&content) {
            let resolved = parent.join(&target);
            assert!(
                resolved.exists(),
                "{rel} links to missing relative path '{target}' (resolved {})",
                resolved.display()
            );
        }
    }

    for rel in [
        "docs/hub.md",
        "docs/adr/0012-saves-and-installs-on-two-clouds.md",
        "docs/adr/0013-home-network-hub.md",
    ] {
        let content = read(rel);
        for private in ["/home/", "C:\\Users", "@gmail", "@example"] {
            assert!(
                !content.contains(private),
                "{rel} must not contain private detail marker {private}"
            );
        }
    }
}
