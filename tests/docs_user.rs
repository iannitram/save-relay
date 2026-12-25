//! User-facing documentation facts backed by the current implementation (#381, part A).
use save_relay::{cli, gamefiles, webdav};

fn read(path: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn readme_has_install_and_remove_for_each_distribution() {
    let doc = read("README.md");
    for heading in [
        "### Windows",
        "### macOS (Apple Silicon)",
        "### Linux and SteamOS Desktop Mode",
        "### SteamOS Game Mode (Decky)",
        "### Games that bundle save-relay (including Android and iOS)",
    ] {
        let section = doc
            .split_once(heading)
            .unwrap_or_else(|| panic!("missing {heading}"))
            .1
            .split("\n### ")
            .next()
            .unwrap();
        assert!(section.contains("Install:"), "{heading}: install steps");
        assert!(section.contains("Remove:"), "{heading}: remove steps");
    }
    for command in ["uninstall", "uninstall --forget", "uninstall --dry-run"] {
        let args: Vec<String> = command.split_whitespace().map(str::to_string).collect();
        assert!(cli::parse(&args).is_ok(), "{command} must exist");
    }
    assert!(doc.contains("`save-relay uninstall`"));
    for fact in ["SmartScreen", "unsigned", "Gatekeeper", "quarantine"] {
        assert!(doc.contains(fact), "README lacks {fact}");
    }
}

#[test]
fn readme_platform_floors_match_release_inputs() {
    let doc = read("README.md");
    let release = read(".github/workflows/release.yml");
    for target in [
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-unknown-linux-musl",
        "aarch64-linux-android",
        "aarch64-apple-ios",
    ] {
        assert!(doc.contains(target), "README lacks {target}");
        assert!(
            release.contains(target),
            "release no longer builds {target}"
        );
    }
    assert!(release.contains("MACOSX_DEPLOYMENT_TARGET: \"11.0\""));
    assert!(release.contains("IPHONEOS_DEPLOYMENT_TARGET: \"15.0\""));
    assert!(read("scripts/android-aar.sh").contains("MIN_SDK=29"));
    for fact in [
        "macOS 11.0",
        "iOS 15.0",
        "Android 10 / API 29",
        "Minimum Windows version is not stated",
        "Minimum distribution/kernel version is not stated",
        "Minimum SteamOS and Decky Loader versions are not stated",
    ] {
        assert!(doc.contains(fact), "README lacks {fact}");
    }
}

#[test]
fn android_does_not_claim_a_device_run() {
    let doc = read("docs/android.md").to_lowercase();
    assert!(!doc.contains("verified on"));
    assert!(doc.contains("no recorded android device run"));
    assert!(doc.contains("minimum api level: 29"));
    assert!(doc.contains("arm64-v8a"));
}

#[test]
fn every_named_c_function_in_assets_exists_in_ffi() {
    let doc = read("docs/assets.md");
    let ffi = read("src/ffi.rs");
    let mut count = 0;
    for tail in doc.split("save_relay_").skip(1) {
        let end = tail
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(tail.len());
        let name = format!("save_relay_{}", &tail[..end]);
        // A wildcard describing the family (save_relay_game_files_*) is not a call.
        if name.ends_with('_') {
            continue;
        }
        assert!(
            ffi.contains(&format!("fn {name}(")),
            "unknown C call {name}"
        );
        count += 1;
    }
    assert!(count >= 10, "assets guide names the actual C interface");
    for name in [
        "save_relay_game_files_plan",
        "save_relay_game_files_download",
        "save_relay_game_files_progress",
        "save_relay_game_files_cancel",
        "save_relay_game_files_cleanup",
        "save_relay_game_files_plan_legacy",
        "save_relay_game_files_download_legacy",
        "save_relay_game_files_download_read_only",
        "save_relay_game_files_publish_external",
        "save_relay_game_files_version",
    ] {
        assert!(doc.contains(&format!("`{name}`")), "document {name}");
    }
}

#[test]
fn assets_example_and_chunk_limits_match_the_engine() {
    let doc = read("docs/assets.md");
    let json = doc.split_once("```json\n").unwrap().1;
    let json = json.split_once("```").unwrap().0;
    let manifest = gamefiles::manifest::parse(json.as_bytes(), "example-game")
        .expect("the documented manifest parses");
    assert_eq!(manifest.total_bytes, 3);
    assert_eq!(gamefiles::DEFAULT_CHUNK, 4 * 1024 * 1024);
    assert_eq!(gamefiles::MAX_CHUNK, 32 * 1024 * 1024);
    assert_eq!(gamefiles::range_response_bound(1), 64 * 1024);
    for fact in [
        "default chunk is 4 MiB",
        "maximum is 32 MiB",
        "state_dir/lock",
        "no account identifier or tokens",
        "without first hashing the prefix",
        "game-files interface version 7",
    ] {
        assert!(doc.contains(fact), "assets guide lacks {fact}");
    }
}

#[test]
fn services_explains_http_warning_and_private_ca_limits() {
    let doc = read("docs/services.md");
    assert!(webdav::files_url("http://cloud.example.org", "me").is_ok());
    assert!(webdav::http_warning("http://cloud.example.org").is_some());
    for local in [
        "http://localhost",
        "http://192.168.1.20",
        "http://[fd00::1]",
    ] {
        assert_eq!(webdav::http_warning(local), None);
    }
    for fact in [
        "plain `http://`",
        "unencrypted",
        "not a separate JSON field",
        "custom/private CA",
        "redirects(0)",
        "## Game-file downloads",
    ] {
        assert!(doc.contains(fact), "services guide lacks {fact}");
    }
    assert!(read("src/http.rs").contains(".redirects(0)"));
    assert!(!doc.contains("## Planned game-file downloads"));
}

#[test]
fn privacy_covers_uploads_mobile_hosts_and_shared_dropbox_scope() {
    let doc = read("docs/PRIVACY.md");
    for fact in [
        "relative file paths",
        "SHA-256",
        "save cards",
        "picture",
        "Android and iOS",
        "FileCredentialStore",
        "share this folder",
        "content.dropboxapi.com",
        "does not encrypt files before upload",
        "webdav-transport-security-k15",
    ] {
        assert!(doc.contains(fact), "privacy policy lacks {fact}");
    }
    assert!(read("src/card.rs").contains("pub picture: Option<String>"));
    assert!(read("src/dropbox.rs").contains("content.dropboxapi.com"));
}

#[test]
fn security_has_private_advisory_route_and_source_backed_threats() {
    let doc = read("SECURITY.md");
    assert!(doc.contains("https://github.com/iannitram/save-relay/security/advisories/new"));
    for fact in [
        "GitHub private security advisory",
        "## Scope",
        "## Threat model",
        "Cloud service",
        "manifest",
        "Download host",
        "local file/link swap",
        "panel on localhost",
        "Stored sign-in tokens",
    ] {
        assert!(doc.contains(fact), "security policy lacks {fact}");
    }
    for source in [
        "src/transfer.rs",
        "src/http.rs",
        "src/gamefiles/manifest.rs",
        "src/gamefiles/engine.rs",
        "src/gamefiles/fsx.rs",
        "src/panel.rs",
        "src/creds.rs",
        "src/service.rs",
        "src/ffi.rs",
    ] {
        assert!(doc.contains(&format!("]({source})")), "cite {source}");
        assert!(!read(source).is_empty());
    }
    // The existing CI runs every integration test, including this file.
    let check_yml = read(".github/workflows/check.yml");
    let runs_direct = check_yml.contains("- run: cargo test\n");
    let runs_logged = check_yml
        .contains("run: bash .github/scripts/run-logged.sh \"cargo test\" cargo test\n")
        && {
            let wrapper = read(".github/scripts/run-logged.sh");
            wrapper.contains("\"$@\" 2>&1 | tee") && wrapper.contains("exit \"${PIPESTATUS[0]}\"")
        };
    assert!(
        runs_direct || runs_logged,
        ".github/workflows/check.yml must run unfiltered `cargo test`"
    );
}
