//! The debug Android harness (#484): the manifest, the activity's checks and the build script's
//! inputs stay what `docs/android.md` says. Text only; no Android tool runs here.

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

const MANIFEST: &str = "bindings/android/example/AndroidManifest.xml";
const ACTIVITY: &str = "bindings/android/example/src/org/saverelay/example/CheckActivity.kt";
const BUILD: &str = "bindings/android/example/build.sh";
const DOC: &str = "docs/android.md";

#[test]
fn the_manifest_can_reach_the_network_and_is_started_by_adb() {
    let manifest = read(MANIFEST);
    assert!(
        manifest.contains(r#"android:name="android.permission.INTERNET""#),
        "the manifest must declare the INTERNET permission"
    );
    assert!(
        manifest.contains(r#"android:minSdkVersion="29""#),
        "the manifest's minSdkVersion must be 29"
    );
    assert!(
        manifest.contains(r#"android:targetSdkVersion="35""#),
        "the manifest's targetSdkVersion must be 35"
    );
    assert!(
        manifest.contains(r#"android:debuggable="true""#),
        "the harness is a debug app"
    );
    assert!(
        manifest.contains(r#"android:extractNativeLibs="true""#),
        "the harness extracts the native library"
    );
    assert!(
        !manifest.contains("android.intent.category.LAUNCHER"),
        "the activity has no launcher category: adb starts it by component"
    );

    let activity = manifest
        .split("<activity")
        .nth(1)
        .expect("the manifest declares an activity");
    let activity = &activity[..activity.find('>').expect("the activity tag ends")];
    assert!(
        activity.contains(r#"android:name=".CheckActivity""#),
        "the manifest must declare .CheckActivity"
    );
    assert!(
        activity.contains(r#"android:exported="true""#),
        ".CheckActivity must be exported so `am start` from adb can reach it"
    );
}

/// The check names on the docs' `Checks:` line, each in backticks.
fn documented_checks(docs: &str) -> Vec<String> {
    let line = docs
        .lines()
        .find(|line| line.trim_start().starts_with("Checks:"))
        .expect("docs/android.md has a line that starts with `Checks:`");
    let mut names = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else { break };
        names.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    names
}

#[test]
fn the_activity_handles_every_check_the_docs_name() {
    let docs = read(DOC);
    assert!(
        docs.contains("## The debug harness (device checks over adb)"),
        "docs/android.md must have the debug harness section"
    );
    let checks = documented_checks(&docs);
    assert!(!checks.is_empty(), "docs/android.md names no checks");
    let activity = read(ACTIVITY);
    for check in &checks {
        assert!(
            activity.contains(check.as_str()),
            "CheckActivity.kt does not handle the documented check {check}"
        );
    }
}

/// The input names a script's header lists, one per line as `#   NAME  description`.
fn header_inputs(script: &str) -> Vec<String> {
    let body_at = script
        .find("set -euo pipefail")
        .expect("build.sh starts with set -euo pipefail");
    let mut names = Vec::new();
    for line in script[..body_at].lines() {
        let Some(rest) = line.strip_prefix("#   ") else {
            continue;
        };
        let Some(first) = rest.split_whitespace().next() else {
            continue;
        };
        if first.len() > 1 && first.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            names.push(first.to_string());
        }
    }
    names
}

#[test]
fn the_build_script_uses_every_input_its_header_names() {
    let script = read(BUILD);
    let body_at = script
        .find("set -euo pipefail")
        .expect("build.sh starts with set -euo pipefail");
    let body = &script[body_at..];
    let inputs = header_inputs(&script);
    for name in [
        "AAR",
        "ANDROID_JAR",
        "BUILD_TOOLS",
        "KOTLINC",
        "OUT_DIR",
        "JAVA_HOME",
    ] {
        assert!(
            inputs.iter().any(|input| input == name),
            "build.sh's header does not name the input {name}"
        );
    }
    for name in &inputs {
        assert!(
            body.contains(name.as_str()),
            "build.sh names the input {name} but does not use it"
        );
    }
}

/// Every regular file below `root`, as paths relative to the working directory.
fn files_under(root: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(root)];
    while let Some(dir) = dirs.pop() {
        let entries =
            std::fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
                .path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                out.push(path.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    out
}

/// #594: the cleartext host is a debug-only socket client. Android's cleartext switch and network
/// security config stay out of every manifest and script, `CleartextTestHost` is referenced only
/// inside `bindings/android/example/`, and the example's build compiles it.
#[test]
fn the_cleartext_host_stays_in_the_example_app() {
    for root in ["bindings", "scripts"] {
        for path in files_under(root) {
            let text =
                std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
            for word in ["usesCleartextTraffic", "networkSecurityConfig"] {
                assert!(
                    !text.contains(word),
                    "{path} names {word}; the harness sends cleartext through its own socket only"
                );
            }
            if path.starts_with("bindings/android/example/") {
                continue;
            }
            assert!(
                !text.contains("CleartextTestHost"),
                "{path} references CleartextTestHost outside bindings/android/example/"
            );
        }
    }
    let build = read(BUILD);
    assert!(
        build.contains("CleartextTestHost.kt"),
        "build.sh must compile CleartextTestHost.kt"
    );
}

/// The text of a Kotlin declaration, from `start` up to `end` (or the file's end).
fn declaration<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("CheckActivity.kt has no `{start}`"));
    let rest = &text[from..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

/// #594: the harness names `setup`, `pull` and `push` in its `CHECKS` set and its `list`
/// envelope, validates a game id with the documented regex, and `docs/android.md` names them.
#[test]
fn the_activity_names_the_setup_pull_and_push_checks() {
    let activity = read(ACTIVITY);
    let checks = declaration(&activity, "val CHECKS", "val GAME_ID");
    let list = declaration(&activity, "const val LIST_ENVELOPE", "\n    }");
    let docs = read(DOC);
    let documented = documented_checks(&docs);
    for check in ["setup", "pull", "push"] {
        let quoted = format!("\"{check}\"");
        assert!(
            checks.contains(&quoted),
            "CheckActivity.kt's CHECKS does not name {check}"
        );
        assert!(
            list.contains(&format!("\\\"{check}\\\"")),
            "CheckActivity.kt's LIST_ENVELOPE does not name {check}"
        );
        assert!(
            documented.iter().any(|name| name == check),
            "docs/android.md does not name the {check} check"
        );
    }
    assert!(
        activity.contains(r#"Regex("[a-z0-9][a-z0-9-]{0,63}")"#),
        "CheckActivity.kt's GAME_ID must be the regex [a-z0-9][a-z0-9-]{{0,63}}"
    );
}

/// CI's first real build of the APK failed because a comment in the manifest held `--es`: XML
/// forbids `--` inside a comment, and aapt2 answers "not well-formed". Check every comment.
#[test]
fn no_xml_comment_in_the_manifest_holds_a_double_dash() {
    let manifest = read(MANIFEST);
    let mut rest = manifest.as_str();
    let mut comments = 0;
    while let Some(start) = rest.find("<!--") {
        let after = &rest[start + 4..];
        let end = after
            .find("-->")
            .expect("an XML comment in the manifest is never closed");
        let body = &after[..end];
        assert!(
            !body.contains("--"),
            "an XML comment may not contain `--` (aapt2: not well-formed): {body}"
        );
        assert!(
            !body.ends_with('-'),
            "an XML comment may not end with `-`: {body}"
        );
        comments += 1;
        rest = &after[end + 3..];
    }
    assert!(comments > 0, "the manifest has its header comment");
}

const README: &str = "bindings/android/example/README.md";

/// The word that follows each `marker` in `text`.
fn words_after<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    text.split(marker)
        .skip(1)
        .map(|rest| {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// #389: every check and extra the harness README types is one `CheckActivity.kt` has.
#[test]
fn the_readme_uses_only_checks_and_extras_the_activity_has() {
    let readme = read(README);
    let activity = read(ACTIVITY);
    let known = declaration(&activity, "val CHECKS", "val GAME_ID");
    let checks = words_after(&readme, "--es check ");
    for needed in ["interfaceVersion", "setup", "pull", "push"] {
        assert!(checks.contains(&needed), "the README never runs {needed}");
    }
    for check in &checks {
        assert!(
            known.contains(&format!("\"{check}\"")),
            "the README runs a check the activity does not have: {check}"
        );
    }
    for extra in words_after(&readme, "--es ") {
        assert!(
            activity.contains(&format!("getStringExtra(\"{extra}\")")),
            "the README passes an extra the activity does not read: {extra}"
        );
    }
}

/// #389: the README's build step sets the variables `build.sh` reads, and no other.
#[test]
fn the_readme_builds_with_the_variables_the_script_reads() {
    let readme = read(README);
    let inputs = header_inputs(&read(BUILD));
    let block = readme
        .split("```")
        .find(|block| block.contains("bash bindings/android/example/build.sh"))
        .expect("the README runs build.sh in a code block");
    let set: Vec<&str> = block
        .split_whitespace()
        .filter_map(|word| word.split_once('=').map(|(name, _)| name))
        .collect();
    for name in &set {
        assert!(
            inputs.iter().any(|input| input == name),
            "the README sets {name}, which build.sh does not read"
        );
    }
    for name in ["AAR", "ANDROID_JAR", "BUILD_TOOLS", "KOTLINC"] {
        assert!(set.contains(&name), "the README does not set {name}");
    }
    assert!(
        read(DOC).contains("../bindings/android/example/README.md"),
        "docs/android.md must link the harness README"
    );
}

/// #388, #389: the credential store is not separated by the XDG folders, so the sign-in steps ask
/// for a throwaway account; and both device runs show which files hold the secret.
#[test]
fn the_readme_protects_real_sign_ins_and_checks_where_the_secret_is() {
    let readme = read(README);
    let (nextcloud, sign_in) = readme
        .split_once("## Dropbox and Google Drive sign-in")
        .expect("the README has the sign-in section");
    assert!(!readme.contains("your own setup is not touched"));
    assert!(nextcloud.contains("**not the sign-in**"));
    let warning = sign_in
        .find("**Use a throwaway Dropbox or Google account**")
        .expect("the sign-in steps ask for a throwaway account");
    let first_step = sign_in.find("```sh").expect("the sign-in steps");
    assert!(warning < first_step, "the warning comes before the steps");
    for section in [nextcloud, sign_in] {
        assert!(
            section.contains("grep -rlF"),
            "no check of where the secret is"
        );
        assert!(section.contains("only line must be `files/save-relay-credentials`"));
    }
    let credentials = r#"FileCredentialStore(File(files, "save-relay-credentials"))"#;
    assert!(read(ACTIVITY).contains(credentials));
}

const SIGN_IN_RETURN: &str = "bindings/android/example/src/org/saverelay/example/SignInReturn.kt";

/// #388: the two sign-in checks are in `CHECKS`, the `list` envelope and the docs.
#[test]
fn the_activity_names_the_sign_in_checks() {
    let activity = read(ACTIVITY);
    let checks = declaration(&activity, "val CHECKS", "val GAME_ID");
    let list = declaration(&activity, "const val LIST_ENVELOPE", "\n    }");
    let documented = documented_checks(&read(DOC));
    for check in ["signIn", "signInCancel"] {
        assert!(checks.contains(&format!("\"{check}\"")), "CHECKS: {check}");
        assert!(
            list.contains(&format!("\\\"{check}\\\"")),
            "LIST_ENVELOPE does not name {check}"
        );
        assert!(
            documented.iter().any(|name| name == check),
            "docs/android.md does not name the {check} check"
        );
    }
    let readme = read(README);
    for service in ["dropbox", "gdrive"] {
        assert!(
            readme.contains(&format!("--es check signIn --es service {service}")),
            "the README does not sign in to {service}"
        );
    }
}

/// #388: the browser's way back is the one `BROWSABLE` activity, which only forwards the `Uri`;
/// that return intent has no `check`, so `CheckActivity` runs nothing for it.
#[test]
fn only_sign_in_return_can_be_opened_from_a_browser() {
    let manifest = read(MANIFEST);
    let browsable: Vec<&str> = manifest
        .split("<activity")
        .skip(1)
        .filter(|activity| {
            let body = &activity[..activity.find("</activity>").unwrap_or(activity.len())];
            // A self-closing activity ends at its first `/>`, before any filter of the next one.
            let tag_end = body.find('>').unwrap_or(body.len());
            !body[..tag_end].ends_with('/') && body.contains("android.intent.category.BROWSABLE")
        })
        .collect();
    assert_eq!(browsable.len(), 1, "one activity with a BROWSABLE filter");
    assert!(browsable[0].contains(r#"android:name=".SignInReturn""#));
    assert_eq!(
        manifest
            .matches("android.intent.category.BROWSABLE")
            .count(),
        1
    );

    let forward = read(SIGN_IN_RETURN);
    assert!(forward.contains("CheckActivity::class.java"));
    for word in ["putExtra", "getStringExtra", "putExtras", "Log."] {
        assert!(!forward.contains(word), "SignInReturn uses {word}");
    }
    let activity = read(ACTIVITY);
    let dispatch = declaration(&activity, "private fun dispatch", "\n    }\n");
    let no_check = declaration(dispatch, "if (check == null) {", "\n        }\n");
    let steps: Vec<&str> = no_check.lines().skip(1).map(str::trim).collect();
    assert_eq!(
        steps,
        ["finishIfIdle()", "return"],
        "an intent without a check extra starts nothing and leaves no blank activity"
    );
    let idle = declaration(&activity, "private fun finishIfIdle", "\n    }\n");
    for waiting in ["inFlight", "downloadJobActive", "signInActive"] {
        assert!(idle.contains(waiting), "finishIfIdle ignores {waiting}");
    }
    assert!(read(BUILD).contains("SignInReturn.kt"), "build.sh");
}

/// #388: sign-in goes through `LoopbackSignIn`, which is told when the activity is in front, and
/// a wrong service answers `usage` before any `SaveRelay` is made.
#[test]
fn the_sign_in_check_uses_the_loopback_helper() {
    let activity = read(ACTIVITY);
    assert!(activity.contains("LoopbackSignIn("));
    for (callback, call) in [
        ("override fun onResume()", "setSignInForeground(true)"),
        ("override fun onPause()", "setSignInForeground(false)"),
    ] {
        let body = declaration(&activity, callback, "\n    }");
        assert!(body.contains(call), "{callback} does not call {call}");
    }
    assert!(activity.contains("signInInstance?.setForeground(active)"));
    let check = declaration(&activity, "fun signInEnvelope", "\n    private fun ");
    let usage = check.find("\"usage\"").expect("signIn answers usage");
    for make in ["sharedSignIn(", "sharedRelay("] {
        let at = check.find(make).unwrap_or_else(|| panic!("no {make}"));
        assert!(usage < at, "usage must come before {make}");
    }
}
