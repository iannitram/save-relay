//! The Kotlin and Swift wrappers and the JNI shim must agree with `include/save_relay.h`
//! (`tests/ffi_header.rs` ties the header to `src/ffi.rs`). The wrappers cannot be compiled on
//! every machine this suite runs on (CI's `bindings` job does that), so this reads the sources:
//! every exported function is reached from both wrappers, the JNI shim and the Kotlin `external`
//! declarations name the same functions with the same parameter counts, and the game-files
//! interface version is the same number everywhere. Every exported function has its native, its
//! Kotlin wrapper and its Swift wrapper (not only the game-files ones), and the structs the header
//! hands to the wrappers (`SaveRelayHost`, `SaveRelayHttpRequest`) are mirrored field for field:
//! the JNI shim's positional initializer, the Swift memberwise initializer, the fields each shim
//! reads, and the Kotlin `SaveRelayHost` callbacks. (`tests/ffi_header.rs` ties the structs to
//! `src/ffi.rs`.)

use std::collections::BTreeMap;

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

/// Names of the functions the header declares (`save_relay_*`), without the ones the wrappers
/// reach in their own way.
fn header_functions() -> Vec<String> {
    let mut header = read("include/save_relay.h");
    while let Some(start) = header.find("/*") {
        let end = start + header[start..].find("*/").expect("unterminated comment") + 2;
        header.replace_range(start..end, " ");
    }
    let mut names = Vec::new();
    for statement in header.split(';') {
        let statement = statement.trim();
        let Some(open) = statement.find('(') else {
            continue;
        };
        let before = &statement[..open];
        if let Some(name) = before
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
        {
            if name.starts_with("save_relay_") && !before.contains("typedef") {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

fn camel(snake: &str) -> String {
    snake
        .split('_')
        .enumerate()
        .map(|(i, part)| {
            if i == 0 {
                part.to_string()
            } else {
                part[..1].to_uppercase() + &part[1..]
            }
        })
        .collect()
}

/// Phone save-sync session controller C exports (#514): wrapped on Android by
/// `SaveRelaySession.kt` and `save_relay_jni.c` (#519). There is no Swift wrapper for them:
/// `SaveRelayLifecycle.swift` (#494) routes the iOS lifecycle through the save-sync calls.
const SWIFT_SESSION_EXEMPTIONS: &[&str] = &[
    "save_relay_session_after_game",
    "save_relay_session_background",
    "save_relay_session_before_game",
    "save_relay_session_resume",
    "save_relay_session_status",
    "save_relay_session_sync_now",
];

/// Phone home-network hub C exports (#532, #534, #535): wrapped on Android by `SaveRelay.kt`,
/// `HubMulticastLock.kt`, and `save_relay_jni.c`; ACNH has no iOS hub client and Swift hub calls
/// are not planned.
const SWIFT_HUB_EXEMPTIONS: &[&str] = &[
    "save_relay_hub_discover",
    "save_relay_hub_pair_finish",
    "save_relay_hub_pair_start",
    "save_relay_hub_paired",
    "save_relay_hub_pull",
    "save_relay_hub_version",
];

#[test]
fn every_exported_function_is_called_by_the_jni_shim_and_the_swift_wrapper() {
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let swift = read("bindings/ios/SaveRelay.swift");
    let names = header_functions();
    assert!(names.len() >= 25, "{names:?}");
    for exempted in SWIFT_SESSION_EXEMPTIONS
        .iter()
        .chain(SWIFT_HUB_EXEMPTIONS.iter())
    {
        assert!(
            names.iter().any(|n| n == exempted),
            "stale Swift exemption {exempted}"
        );
    }
    // The sink function is used inside the http callbacks; `free` inside `take`.
    for name in &names {
        let call = format!("{name}(");
        assert!(jni.contains(&call), "save_relay_jni.c never calls {name}");
        if SWIFT_SESSION_EXEMPTIONS.contains(&name.as_str())
            || SWIFT_HUB_EXEMPTIONS.contains(&name.as_str())
        {
            continue;
        }
        assert!(swift.contains(&call), "SaveRelay.swift never calls {name}");
    }
}

/// `<prefix><name>` -> number of Java parameters (those after env, thiz/clazz).
fn jni_natives_for(jni: &str, prefix: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for part in jni.split(prefix).skip(1) {
        let name: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        let params = part.split_once('(').unwrap().1.split_once(')').unwrap().0;
        let count = params.split(',').filter(|p| !p.trim().is_empty()).count();
        found.insert(name, count - 2);
    }
    found
}

fn kotlin_externals(kotlin: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for part in kotlin.split("private external fun ").skip(1) {
        let (name, rest) = part.split_once('(').unwrap();
        let params = rest.split_once(')').unwrap().0;
        let count = params.split(',').filter(|p| !p.trim().is_empty()).count();
        found.insert(name.to_string(), count);
    }
    found
}

#[test]
fn the_jni_shim_and_the_kotlin_externals_declare_the_same_natives() {
    let raw_jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let jni = jni_natives_for(&raw_jni, "Java_org_saverelay_SaveRelay_");
    let kotlin = kotlin_externals(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    assert_eq!(jni, kotlin);

    let session_jni = jni_natives_for(&raw_jni, "Java_org_saverelay_SaveRelaySession_");
    let session_kotlin = kotlin_externals(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelaySession.kt",
    ));
    assert_eq!(session_jni.len(), 6, "{session_jni:?}");
    assert_eq!(session_jni, session_kotlin);
}

#[test]
fn each_game_files_function_has_a_native_and_a_wrapper_in_both_languages() {
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    let swift = read("bindings/ios/SaveRelay.swift");
    let natives = kotlin_externals(&kotlin);
    for name in header_functions() {
        let wrapped = name.strip_prefix("save_relay_").unwrap();
        if !wrapped.contains("game_files") {
            continue;
        }
        // `save_relay_game_files_plan` -> `nativeGameFilesPlan`, and the compatibility
        // `save_relay_download_game_files` -> `nativeDownloadGameFiles`.
        let native = format!(
            "native{}",
            camel(wrapped)[..1].to_uppercase() + &camel(wrapped)[1..]
        );
        assert!(natives.contains_key(&native), "Kotlin lacks {native}");
        assert!(
            kotlin.contains(&format!("{native}(")),
            "SaveRelay.kt never calls {native}"
        );
    }
    // The public names the docs promise, in both wrappers.
    for method in [
        "gameFilesPlan",
        "gameFilesDownload",
        "gameFilesInstalled",
        "gameFilesPlanLegacy",
        "gameFilesDownloadLegacy",
        "gameFilesProgress",
        "gameFilesCancel",
        "gameFilesCleanup",
        "gameFilesPublishExternal",
        "downloadGameFiles",
        "gameFilesStatus",
    ] {
        assert!(
            kotlin.contains(&format!("fun {method}(")),
            "Kotlin {method}"
        );
        assert!(swift.contains(&format!("func {method}(")), "Swift {method}");
    }
    assert!(kotlin.contains("fun gameFilesVersion("));
    assert!(swift.contains("func nativeGameFilesVersion("));
}

#[test]
fn the_game_files_version_is_the_same_everywhere() {
    let rust = read("src/ffi.rs");
    let number = |text: &str, marker: &str| -> String {
        text.split(marker)
            .nth(1)
            .unwrap_or_else(|| panic!("no {marker}"))
            .trim_start_matches([' ', ':', '='])
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect()
    };
    let version = number(&rust, "GAME_FILES_ABI_VERSION: c_int");
    assert!(!version.is_empty());
    assert_eq!(
        number(
            &read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt"),
            "const val GAME_FILES_VERSION"
        ),
        version
    );
    assert_eq!(
        number(
            &read("bindings/ios/SaveRelay.swift"),
            "static let gameFilesVersion: Int32"
        ),
        version
    );
}

/// The game-files error code a host must tell apart from being offline (#420) is the same
/// string in the engine, the header and both wrappers.
#[test]
fn the_blocked_download_host_code_is_mirrored_in_the_header_and_both_wrappers() {
    let code = save_relay::Error::DownloadHostBlocked("example.test".into()).code();
    assert_eq!(code, "download_host_blocked");
    let quoted = format!("\"{code}\"");
    assert!(read("include/save_relay.h").contains(&quoted));
    let swift = read("bindings/ios/SaveRelay.swift");
    assert!(swift.contains(&format!("errorDownloadHostBlocked = {quoted}")));
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    assert!(kotlin.contains(&format!("ERROR_DOWNLOAD_HOST_BLOCKED = {quoted}")));
}

/// The `busy` error code is mirrored across the engine, header and both wrappers.
#[test]
fn the_busy_error_code_is_mirrored_in_the_header_and_both_wrappers() {
    let code = save_relay::Error::Busy("busy".into()).code();
    assert_eq!(code, "busy");
    let quoted = format!("\"{code}\"");
    assert!(read("include/save_relay.h").contains(&quoted));
    let swift = read("bindings/ios/SaveRelay.swift");
    assert!(swift.contains(&format!("errorBusy = {quoted}")));
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    assert!(kotlin.contains(&format!("ERROR_BUSY = {quoted}")));
}

/// Comments removed (outside string literals), so doc lines and `/* */` blocks never satisfy
/// a wrapper or field check.
fn without_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if in_string {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += 1;
                let escaped = text[i..].chars().next().unwrap();
                out.push(escaped);
                i += escaped.len_utf8();
            } else {
                if ch == '"' {
                    in_string = false;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if bytes[i..].starts_with(b"'\"'") {
            out.push_str("'\"'");
            i += 3;
        } else if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
        } else if bytes[i..].starts_with(b"/*") {
            let end = text[i + 2..].find("*/").expect("unterminated comment");
            out.push(' ');
            i += 2 + end + 2;
        } else if bytes[i..].starts_with(b"//") {
            match text[i + 2..].find('\n') {
                Some(nl) => i += 2 + nl,
                None => break,
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// True when `needle` appears in `haystack` not immediately followed by an identifier character
/// (so `request->body_len` does not satisfy `request->body`).
fn contains_ident(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let after = start + rel + needle.len();
        if !haystack[after..].chars().next().is_some_and(is_ident) {
            return true;
        }
        start += rel + 1;
    }
    false
}

/// The body of a non-external Kotlin method `fun <name>(...)` in comment-stripped source.
fn kotlin_method_body<'a>(source: &'a str, name: &str) -> &'a str {
    let marker = format!("fun {name}(");
    let mut search = 0;
    while let Some(rel) = source[search..].find(&marker) {
        let pos = search + rel;
        let line_start = source[..pos].rfind('\n').map_or(0, |i| i + 1);
        let prefix = &source[line_start..pos];
        if !prefix.contains("external") {
            let decl_indent = prefix.len() - prefix.trim_start().len();
            let rest = &source[pos + marker.len()..];
            let mut offset = 0;
            for line in rest.split_inclusive('\n') {
                if offset > 0 {
                    let trimmed = line.trim_start();
                    let indent = line.len() - trimmed.len();
                    let is_member = indent <= decl_indent
                        && (trimmed.starts_with("fun ")
                            || trimmed.starts_with("override ")
                            || trimmed.starts_with("private ")
                            || trimmed.starts_with("public ")
                            || trimmed.starts_with("val ")
                            || trimmed.starts_with("var ")
                            || trimmed.starts_with("companion ")
                            || trimmed.starts_with('}'));
                    if is_member {
                        return &rest[..offset];
                    }
                }
                offset += line.len();
            }
            return rest;
        }
        search = pos + marker.len();
    }
    panic!("Kotlin lacks {name}");
}

/// True when `native(` is called in comment-stripped Kotlin source outside `external fun` declarations.
fn kotlin_calls_native(source: &str, native: &str) -> bool {
    let call = format!("{native}(");
    let mut search = 0;
    while let Some(rel) = source[search..].find(&call) {
        let pos = search + rel;
        let line_start = source[..pos].rfind('\n').map_or(0, |i| i + 1);
        let prefix = &source[line_start..pos];
        let prev = source[..pos].chars().next_back();
        if !prefix.contains("external") && !prev.is_some_and(is_ident) {
            return true;
        }
        search = pos + call.len();
    }
    false
}

/// The `{ ... }` body of a Swift method or initializer starting at `marker` (ending in `(`).
fn swift_body<'a>(source: &'a str, marker: &str) -> &'a str {
    let start = source
        .find(marker)
        .unwrap_or_else(|| panic!("Swift lacks {marker}"));
    let params = bracketed(&source[start..], marker, '(', ')');
    let after_params = &source[start + marker.len() + params.len() + 1..];
    bracketed(after_params, "{", '{', '}')
}

/// Parameter names from a comma-separated `name: Type` list.
fn param_names(params: &str) -> Vec<String> {
    params
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            p.split_once(':')
                .unwrap_or_else(|| panic!("untyped parameter: {p}"))
                .0
                .split_whitespace()
                .last()
                .unwrap()
                .to_string()
        })
        .collect()
}

/// Field names of the header's `typedef struct <name> { ... }`, in order.
fn header_struct_fields(name: &str) -> Vec<String> {
    let header = without_comments(&read("include/save_relay.h"));
    let body = header
        .split(&format!("typedef struct {name} {{"))
        .nth(1)
        .unwrap_or_else(|| panic!("the header has no struct {name}"))
        .split('}')
        .next()
        .unwrap();
    body.split(';')
        .filter(|field| !field.trim().is_empty())
        .map(|field| {
            let field = field.trim();
            // `int (*cred_get)(...)` -> cred_get; `size_t body_len` -> body_len
            let name = match field.split_once("(*") {
                Some((_, rest)) => rest.split(')').next().unwrap(),
                None => field.rsplit(|c: char| !is_ident(c)).next().unwrap(),
            };
            name.to_string()
        })
        .collect()
}

/// The text between the bracket after `marker` and its matching close.
fn bracketed<'a>(text: &'a str, marker: &str, open: char, close: char) -> &'a str {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker} in the source"))
        + marker.len();
    let mut depth = 1;
    for (i, c) in text[start..].char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return &text[start..start + i];
            }
        }
    }
    panic!("unclosed {marker}");
}

#[test]
fn every_exported_function_has_a_native_a_kotlin_wrapper_and_a_swift_wrapper() {
    let jni = without_comments(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let kotlin = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    let session_kotlin = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelaySession.kt",
    ));
    let swift = without_comments(&read("bindings/ios/SaveRelay.swift"));
    let natives = kotlin_externals(&kotlin);
    let session_natives = kotlin_externals(&session_kotlin);
    let names = header_functions();
    assert!(names.len() >= 17, "{names:?}");
    let swift_class = swift
        .split("public final class SaveRelay {")
        .nth(1)
        .expect("SaveRelay.swift lacks class SaveRelay");
    for name in names {
        let wrapped = name.strip_prefix("save_relay_").unwrap();
        // The sink function is called inside the http callbacks, not wrapped for apps.
        if wrapped == "http_respond" {
            assert!(
                jni.contains("save_relay_http_respond(")
                    && swift.contains("save_relay_http_respond("),
                "a shim never calls {name}"
            );
            continue;
        }
        let native = {
            let c = camel(wrapped);
            format!("native{}{}", c[..1].to_uppercase(), &c[1..])
        };
        if wrapped.starts_with("session_") {
            assert!(
                SWIFT_SESSION_EXEMPTIONS.contains(&name.as_str()),
                "unexpected session export {name} missing from SWIFT_SESSION_EXEMPTIONS"
            );
            assert!(
                session_natives.contains_key(&native),
                "SaveRelaySession.kt lacks {native} for {name}"
            );
            let jni_name = format!("Java_org_saverelay_SaveRelaySession_{native}(");
            let body = jni
                .split(&jni_name)
                .nth(1)
                .unwrap_or_else(|| panic!("save_relay_jni.c lacks {jni_name}"))
                .split("JNIEXPORT")
                .next()
                .unwrap();
            assert!(
                body.contains(&format!("{name}(")),
                "{jni_name} never calls {name}"
            );
            assert!(
                kotlin_calls_native(&session_kotlin, &native),
                "SaveRelaySession.kt never calls {native} for {name}"
            );
            continue;
        }
        assert!(
            natives.contains_key(&native),
            "Kotlin lacks {native} for {name}"
        );
        // The JNI function of that native must be the one that calls the C function.
        let jni_name = format!("Java_org_saverelay_SaveRelay_{native}(");
        let body = jni
            .split(&jni_name)
            .nth(1)
            .unwrap_or_else(|| panic!("save_relay_jni.c lacks {jni_name}"))
            .split("JNIEXPORT")
            .next()
            .unwrap();
        assert!(
            body.contains(&format!("{name}(")),
            "{jni_name} never calls {name}"
        );
        // `init` is the constructor, `free` is called by `take`/`takeString`; the rest are public methods.
        if wrapped == "init" {
            assert!(
                kotlin_calls_native(&kotlin, &native),
                "SaveRelay.kt never calls {native}"
            );
            assert!(
                swift_body(swift_class, "public init(").contains("save_relay_init("),
                "SaveRelay.swift init never calls save_relay_init"
            );
            continue;
        }
        if wrapped == "free" {
            assert!(
                kotlin_method_body(&kotlin, "take").contains(&format!("{native}(")),
                "SaveRelay.kt take never calls {native}"
            );
            assert!(
                swift_body(&swift, "private func takeString(").contains("save_relay_free("),
                "SaveRelay.swift takeString never calls save_relay_free"
            );
            continue;
        }
        let method = camel(wrapped);
        let swift_method = if wrapped == "game_files_version" {
            "nativeGameFilesVersion"
        } else {
            &method
        };
        let kotlin_body = kotlin_method_body(&kotlin, &method);
        assert!(
            kotlin_body.contains(&format!("{native}(")),
            "Kotlin {method} never calls {native} for {name}"
        );
        if wrapped.starts_with("hub_") {
            assert!(
                SWIFT_HUB_EXEMPTIONS.contains(&name.as_str()),
                "unexpected hub export {name} missing from SWIFT_HUB_EXEMPTIONS"
            );
            continue;
        }
        // A wrapper that needs no instance (the C call works before `init`) is a `static func`.
        let swift_marker = if wrapped == "interface_version" {
            format!("public static func {swift_method}(")
        } else {
            format!("public func {swift_method}(")
        };
        let swift_fn_body = swift_body(swift_class, &swift_marker);
        assert!(
            swift_fn_body.contains(&format!("{name}(")),
            "Swift {swift_method} never calls {name}"
        );
    }

    // SaveRelaySession (#519) exposes the documented Android lifecycle surface and ask bridge.
    for method in [
        "beforeGame",
        "afterGame",
        "onPause",
        "onResume",
        "onDestroy",
        "syncNow",
        "status",
        "background",
        "resume",
        "answer",
    ] {
        assert!(
            session_kotlin.contains(&format!("fun {method}(")),
            "SaveRelaySession.kt lacks lifecycle/prompt method {method}"
        );
    }
    assert!(
        jni.contains(r#"GetMethodID(env, cls, "ask", "([B)[B")"#),
        "save_relay_jni.c must look up JniSessionAskBridge.ask([B)[B"
    );
}

#[test]
fn the_wrappers_mirror_the_host_struct_field_for_field() {
    let fields = header_struct_fields("SaveRelayHost");
    assert_eq!(fields.len(), 9, "{fields:?}");
    let folders: Vec<String> = fields
        .iter()
        .filter(|f| matches!(f.as_str(), "home" | "data" | "config" | "documents"))
        .cloned()
        .collect();
    assert_eq!(folders.len(), 4, "{folders:?}");

    // Swift builds it with a labelled initializer: same labels, same order.
    let swift = without_comments(&read("bindings/ios/SaveRelay.swift"));
    let labels: Vec<String> = bracketed(&swift, "SaveRelayHost(", '(', ')')
        .split(',')
        .map(|arg| {
            arg.split_once(':')
                .expect("an unlabelled argument")
                .0
                .trim()
                .to_string()
        })
        .collect();
    assert_eq!(
        labels, fields,
        "SaveRelay.swift fills SaveRelayHost differently"
    );
    let swift_class = swift
        .split("public final class SaveRelay {")
        .nth(1)
        .unwrap();
    let swift_init_params = param_names(bracketed(swift_class, "public init(", '(', ')'));
    assert_eq!(
        &swift_init_params[..folders.len()],
        folders.as_slice(),
        "SaveRelay.swift init folder parameters"
    );

    // The JNI shim builds it with a positional initializer: the n-th value is the n-th field.
    let jni = without_comments(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let values: Vec<String> = bracketed(&jni, "SaveRelayHost native = {", '{', '}')
        .split(',')
        .map(|value| value.split_whitespace().collect::<Vec<_>>().join(""))
        .collect();
    assert_eq!(
        values.len(),
        fields.len(),
        "the JNI initializer has {values:?} for fields {fields:?}"
    );
    assert_eq!(fields[0], "user_data");
    assert_eq!(
        values[0], "fresh",
        "JNI initializer slot 0 must pass the HostRef user_data"
    );
    for (field, value) in fields.iter().zip(&values).skip(1) {
        // `cred_get` is `host_credential_get` here; the folders are `home_text` and so on.
        let expected = field.replace("cred_", "credential_");
        assert!(
            value.contains(&expected),
            "JNI initializer: `{value}` is not where the header has `{field}`"
        );
    }

    // Kotlin passes the folder fields in the same order to nativeInit and declares one callback
    // method per host callback, named as the JNI shim looks it up.
    let kotlin_relay = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    let mut expected_kotlin_init = folders.clone();
    expected_kotlin_init.push("host".into());
    assert_eq!(
        param_names(bracketed(&kotlin_relay, "class SaveRelay(", '(', ')')),
        expected_kotlin_init,
        "SaveRelay.kt constructor folder parameters"
    );
    assert_eq!(
        param_names(bracketed(
            &kotlin_relay,
            "private external fun nativeInit(",
            '(',
            ')'
        )),
        expected_kotlin_init,
        "SaveRelay.kt nativeInit folder parameters"
    );

    let kotlin = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelayHost.kt",
    ));
    for field in fields
        .iter()
        .filter(|f| f.starts_with("cred_") || *f == "http")
    {
        let method = camel(&field.replace("cred_", "credential_"));
        assert!(
            kotlin.contains(&format!("fun {method}(")),
            "SaveRelayHost.kt lacks {method}"
        );
        assert!(
            jni.contains(&format!("\"{method}\"")),
            "save_relay_jni.c never looks up {method}"
        );
    }
}

#[test]
fn the_wrappers_read_every_http_request_field_and_name_it_the_same() {
    let fields = header_struct_fields("SaveRelayHttpRequest");
    assert_eq!(fields.len(), 6, "{fields:?}");
    let jni = without_comments(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let swift = without_comments(&read("bindings/ios/SaveRelay.swift"));
    let kotlin = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelayHost.kt",
    ));
    for field in &fields {
        assert!(
            contains_ident(&jni, &format!("request->{field}")),
            "the JNI shim never reads {field}"
        );
        assert!(
            contains_ident(&swift, &format!("raw.{field}")),
            "SaveRelay.swift never reads {field}"
        );
    }
    // What the apps see: every field but the length (carried by the array) under its camel name.
    let public: Vec<String> = fields
        .iter()
        .filter(|f| *f != "body_len")
        .map(|f| camel(f))
        .collect();
    let kotlin_params = param_names(bracketed(&kotlin, "fun http(", '(', ')'));
    assert_eq!(kotlin_params, public, "SaveRelayHost.http parameters");
    let swift_struct = swift
        .split("public struct SaveRelayRequest {")
        .nth(1)
        .unwrap()
        .split("public init")
        .next()
        .unwrap();
    let swift_props: Vec<String> = swift_struct
        .lines()
        .filter_map(|line| line.trim().strip_prefix("public let "))
        .map(|line| line.split(':').next().unwrap().trim().to_string())
        .collect();
    assert_eq!(swift_props, public, "SaveRelayRequest properties");
}

#[test]
fn parity_matchers_reject_declarations_comments_and_field_prefixes() {
    // `body_len` must not satisfy a read of `body`.
    assert!(!contains_ident("request->body_len", "request->body"));
    assert!(contains_ident("request->body != NULL", "request->body"));
    assert!(!contains_ident("raw.body_len", "raw.body"));
    assert!(contains_ident("let p = raw.body", "raw.body"));

    // An `external fun` declaration alone must not count as a call.
    let kotlin_only_decl = "\
class SaveRelay {
    fun pull(a: String?): String = \"\"
    private external fun nativePull(a: String?): Long
}
";
    assert!(!kotlin_calls_native(kotlin_only_decl, "nativePull"));
    assert!(!kotlin_method_body(kotlin_only_decl, "pull").contains("nativePull("));

    // Commented-out calls must not count.
    let swift_commented = without_comments(
        "public func pull() -> String {\n    // save_relay_pull(nil, nil, nil)\n    return \"\"\n}\n",
    );
    assert!(!swift_body(&swift_commented, "public func pull(").contains("save_relay_pull("));
}

#[test]
fn the_kotlin_wrapper_loads_the_default_library_lazily() {
    let library_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelayLibrary.kt",
    ));
    let relay_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    let aar_sh = read("scripts/android-aar.sh");

    let default_name = library_kt
        .split("const val DEFAULT_NAME")
        .nth(1)
        .expect("SaveRelayLibrary.kt lacks DEFAULT_NAME")
        .split('"')
        .nth(1)
        .expect("SaveRelayLibrary.kt DEFAULT_NAME is not a string literal");
    let aar_lib = aar_sh
        .lines()
        .find_map(|line| line.trim().strip_prefix("LIB="))
        .expect("scripts/android-aar.sh lacks LIB=")
        .trim_matches('"');
    assert_eq!(default_name, aar_lib);

    let session_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelaySession.kt",
    ));
    assert!(
        !relay_kt.contains("loadLibrary") && !session_kt.contains("loadLibrary"),
        "Kotlin wrappers must not call loadLibrary directly"
    );
    assert!(
        relay_kt.matches("SaveRelayLibrary.ensureLoaded()").count() >= 2,
        "SaveRelay.kt must call SaveRelayLibrary.ensureLoaded() in both init and interfaceVersion()"
    );
    assert!(
        session_kt.contains("SaveRelayLibrary.ensureLoaded()"),
        "SaveRelaySession.kt must call SaveRelayLibrary.ensureLoaded()"
    );
}

/// #779: JNI `NewStringUTF` / `GetStringUTFChars` speak Modified UTF-8 (which aborts CheckJNI or
/// fails `CStr::to_str` on 4-byte UTF-8 emoji), and HTTP/secret buffers in the JNI shim must be
/// explicitly wiped before `free` (K8).
#[test]
fn the_jni_shim_uses_standard_utf8_byte_arrays_and_wipes_buffers_before_free() {
    let jni = without_comments(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let relay_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));

    for forbidden in [
        "NewStringUTF",
        "GetStringUTFChars",
        "ReleaseStringUTFChars",
        "GetStringUTFRegion",
        "jstring",
    ] {
        assert!(
            !contains_ident(&jni, forbidden),
            "save_relay_jni.c must not use Modified UTF-8 JNI API `{forbidden}`"
        );
    }

    // Embedded NUL bytes in incoming UTF-8 byte arrays must be rejected rather than truncated.
    assert!(
        jni.contains("memchr(buf, '\\0', len)"),
        "save_relay_jni.c must reject embedded NUL bytes in incoming UTF-8 byte arrays"
    );

    // Explicit volatile zero-wipe helper (K8) must be used before freeing `header_text` and
    // temporary C strings.
    assert!(
        jni.contains("volatile uint8_t *"),
        "save_relay_jni.c must define a volatile byte-wipe helper"
    );
    assert!(
        jni.contains("wipe_and_free(header_text,"),
        "save_relay_jni.c must wipe header_text before freeing it"
    );
    assert!(
        !jni.contains("free(header_text)"),
        "save_relay_jni.c must not call bare free(header_text) without wiping first"
    );
    assert!(
        jni.contains("wipe_bytes(box->text,"),
        "save_relay_jni.c must wipe envelope text before save_relay_free/free"
    );

    let session_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelaySession.kt",
    ));

    // Every `private external fun` in SaveRelay.kt and SaveRelaySession.kt must marshal strings
    // as ByteArray, not String.
    for (file, kt) in [
        ("SaveRelay.kt", &relay_kt),
        ("SaveRelaySession.kt", &session_kt),
    ] {
        for decl in kt.split("private external fun ").skip(1) {
            let signature = decl.split('\n').take(12).collect::<Vec<_>>().join(" ");
            let sig_head = signature.split_once(')').unwrap().0;
            assert!(
                !contains_ident(sig_head, "String"),
                "{file} external fun still passes String over JNI: {sig_head}"
            );
            let after_params = signature.split_once(')').unwrap().1;
            let ret_line = after_params.lines().next().unwrap_or(after_params);
            assert!(
                !ret_line.trim_start().starts_with(": String"),
                "{file} external fun still returns String over JNI: {signature}"
            );
        }
        assert!(
            kt.contains("encodeToByteArray()") && kt.contains("decodeToString()"),
            "{file} must encode/decode UTF-8 byte arrays across JNI"
        );
    }
}

/// Verify Android hub bindings (#535): `HUB_VERSION` parity with `SAVE_RELAY_HUB_VERSION`,
/// `SaveRelay.kt` stays free of `android.*` imports so pure-JVM tests compile without `android.jar`,
/// `HubMulticastLock.kt` wires `WifiManager.MulticastLock` into `SaveRelay.hubDiscover(context, ...)`,
/// `hubPull` shares `trackedDownload`, and `scripts/android-aar.sh` packs `CHANGE_WIFI_MULTICAST_STATE`.
#[test]
fn android_hub_bindings_and_multicast_lock_seam_match_the_header_and_aar_script() {
    let header = read("include/save_relay.h");
    let relay_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    let multicast_kt = without_comments(&read(
        "bindings/android/src/main/kotlin/org/saverelay/HubMulticastLock.kt",
    ));
    let aar_sh = read("scripts/android-aar.sh");

    assert!(header.contains("#define SAVE_RELAY_HUB_VERSION 1"));
    assert!(
        relay_kt.contains("const val HUB_VERSION: Int = 1")
            || relay_kt.contains("const val HUB_VERSION = 1"),
        "SaveRelay.kt lacks const val HUB_VERSION = 1"
    );
    assert!(
        relay_kt.contains("setReferenceCounted(false)"),
        "SaveRelay.kt multicastLockProvider must set setReferenceCounted(false)"
    );
    assert!(
        !relay_kt.contains("import android."),
        "SaveRelay.kt must not import android.* classes so pure-JVM kotlinc tests compile without android.jar"
    );

    assert!(
        kotlin_method_body(&relay_kt, "hubPull").contains("trackedDownload(\"hub-pull\")"),
        "SaveRelay.hubPull must run under trackedDownload(\"hub-pull\")"
    );
    assert!(
        kotlin_method_body(&relay_kt, "hubProgress").contains("gameFilesProgress()"),
        "SaveRelay.hubProgress must delegate to gameFilesProgress()"
    );
    assert!(
        kotlin_method_body(&relay_kt, "hubCancel").contains("gameFilesCancel()"),
        "SaveRelay.hubCancel must delegate to gameFilesCancel()"
    );

    for required in [
        "import android.content.Context",
        "import android.net.wifi.WifiManager",
        "createMulticastLock(",
        "lock.setReferenceCounted(",
        "fun SaveRelay.hubDiscover(",
        "fun SaveRelay.hubPull(",
        "AndroidMulticastLockProvider(context)",
    ] {
        assert!(
            multicast_kt.contains(required),
            "HubMulticastLock.kt lacks `{required}`"
        );
    }

    for required in [
        "android.permission.CHANGE_WIFI_MULTICAST_STATE",
        "sources/kotlin/org/saverelay/HubMulticastLock.kt",
        "SaveRelay.HUB_VERSION",
        "relay.hubVersion()",
    ] {
        assert!(
            aar_sh.contains(required),
            "scripts/android-aar.sh lacks `{required}`"
        );
    }
}
