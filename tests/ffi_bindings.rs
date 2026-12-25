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
//!
//! The Java twin of the Kotlin wrapper (`bindings/android-java/`, #507) is held to the same header:
//! its natives match the JNI shim by name, type and order, each export is reached from the public
//! method, each public Kotlin method has a Java one that calls the same natives with the same
//! arguments, its constants equal the header's, and each of those checks has a test that breaks the
//! source and sees it named. The session calls (`SaveRelaySession.kt`) have no Java twin.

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
        "gameFilesDownloadReadOnly",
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

/// All six arguments have one type, so a swap in the JNI shim or the Swift wrapper compiles:
/// both must pass them in the header's order.
#[test]
fn the_read_only_download_passes_its_arguments_in_the_headers_order() {
    let compact = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let header = compact(&read("include/save_relay.h"));
    assert!(header.contains(
        "save_relay_game_files_download_read_only(constchar*app_id,constchar*dest_dir,\
         constchar*state_dir,constchar*legacy_root,constchar*expect_build_ids,\
         constchar*expect_abi);"
    ));
    let jni = compact(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let shim = jni
        .split("Java_org_saverelay_SaveRelay_nativeGameFilesDownloadReadOnly(")
        .nth(1)
        .expect("save_relay_jni.c lacks nativeGameFilesDownloadReadOnly");
    let shim = shim.split("JNIEXPORT").next().unwrap();
    for part in [
        "jbyteArrayapp,jbyteArraydest,jbyteArraystate,jbyteArrayroot,\
         jbyteArrayexpect_build_ids,jbyteArrayexpect_abi)",
        "{enter_utf8(env,app),enter_utf8(env,dest),enter_utf8(env,state),enter_utf8(env,root),\
         enter_utf8(env,expect_build_ids),enter_utf8(env,expect_abi),}",
        "save_relay_game_files_download_read_only(args[0].text,args[1].text,args[2].text,\
         args[3].text,args[4].text,args[5].text)",
    ] {
        assert!(shim.contains(part), "the JNI shim lacks {part}");
    }
    let swift = compact(&read("bindings/ios/SaveRelay.swift"));
    let wrapper = swift
        .split("funcgameFilesDownloadReadOnly(")
        .nth(1)
        .expect("SaveRelay.swift lacks gameFilesDownloadReadOnly");
    let wrapper = wrapper.split("publicfunc").next().unwrap();
    for part in [
        "withOptionalCString(appId){appPointerin",
        "withOptionalCString(destDir){destPointerin",
        "withOptionalCString(stateDir){statePointerin",
        "withOptionalCString(legacyRoot){rootPointerin",
        "withOptionalCString(jsonStringArray(expectBuildIds)){expectBuildIdsPointerin",
        "withOptionalCString(expectAbi){expectAbiPointerin",
        "save_relay_game_files_download_read_only(appPointer,destPointer,statePointer,\
         rootPointer,expectBuildIdsPointer,expectAbiPointer)",
    ] {
        assert!(wrapper.contains(part), "the Swift wrapper lacks {part}");
    }
}

/// The Android job and service path goes through `SaveRelayGameFilesEngine`, so it can ask
/// for a read-only install too, and still makes the plain call by default.
#[test]
fn the_worker_engine_can_ask_for_a_read_only_download() {
    let worker = read("bindings/android/src/main/kotlin/org/saverelay/GameFilesWorker.kt");
    let engine = worker
        .split("class SaveRelayGameFilesEngine")
        .nth(1)
        .expect("GameFilesWorker.kt lacks SaveRelayGameFilesEngine");
    let engine = engine.split("companion object").next().unwrap();
    assert!(engine.contains("readOnly: Boolean = false"));
    assert!(engine.contains("relay.gameFilesDownloadReadOnly(appId, destDir, stateDir)"));
    assert!(engine.contains("relay.gameFilesDownload(appId, destDir, stateDir)"));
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

// The Java twin (#507). The checks are functions over source text, so the same code judges the real
// files and deliberately broken copies of them.

const JAVA_SRC: &str = "bindings/android-java/src/main/java/org/saverelay";

/// Phone save-sync session exports (#514): `SaveRelaySession.kt` wraps them for Android. The Java
/// twin covers `SaveRelay.kt` only (#507), so a Java app has no session controller.
const JAVA_SESSION_EXEMPTIONS: &[&str] = &[
    "save_relay_session_after_game",
    "save_relay_session_background",
    "save_relay_session_before_game",
    "save_relay_session_resume",
    "save_relay_session_status",
    "save_relay_session_sync_now",
];

#[derive(Debug, PartialEq)]
struct Native {
    is_static: bool,
    ret: String,
    params: Vec<String>,
}

#[derive(Clone)]
struct JavaSources {
    header_names: Vec<String>,
    jni: String,
    kotlin: String,
    relay: String,
    bridge: String,
}

fn java_file(name: &str) -> String {
    without_comments(&read(&format!("{JAVA_SRC}/{name}.java")))
}

fn java_sources() -> JavaSources {
    JavaSources {
        header_names: header_functions(),
        jni: without_comments(&read("bindings/android/src/main/cpp/save_relay_jni.c")),
        kotlin: without_comments(&read(
            "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
        )),
        relay: java_file("SaveRelay"),
        bridge: java_file("JniHostBridge"),
    }
}

/// The same text with the inside of every string and char literal replaced by `_`, byte for byte,
/// so brackets and words inside a literal are not read as code.
fn blank_literals(text: &str) -> String {
    let mut out = text.as_bytes().to_vec();
    let mut quote = None;
    let mut i = 0;
    while i < out.len() {
        match quote {
            Some(q) if out[i] == q => quote = None,
            Some(_) => {
                if out[i] == b'\\' && i + 1 < out.len() {
                    out[i] = b'_';
                    i += 1;
                }
                out[i] = b'_';
            }
            None if out[i] == b'"' || out[i] == b'\'' => quote = Some(out[i]),
            None => {}
        }
        i += 1;
    }
    String::from_utf8(out).expect("whole characters are replaced")
}

/// Index of the bracket that closes the one at `open` (in text with blanked literals).
fn matching(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let (start, end) = (bytes[open], if bytes[open] == b'(' { b')' } else { b'}' });
    let mut depth = 0;
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        if b == start {
            depth += 1;
        } else if b == end {
            depth -= 1;
            if depth == 0 {
                return i;
            }
        }
    }
    panic!("unclosed bracket in {}", &text[open..]);
}

/// The top-level comma-separated parts of an argument or parameter list, empty ones dropped.
fn top_level_parts(list: &str) -> Vec<String> {
    let blank = blank_literals(list);
    let mut parts = Vec::new();
    let (mut depth, mut from) = (0, 0);
    for (i, c) in blank.char_indices() {
        match c {
            '(' | '<' | '{' => depth += 1,
            ')' | '>' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(list[from..i].trim().to_string());
                from = i + 1;
            }
            _ => {}
        }
    }
    parts.push(list[from..].trim().to_string());
    parts.retain(|part| !part.is_empty());
    parts
}

struct JavaMethod {
    modifiers: String,
    params: Vec<(String, String)>,
    body: String,
}

/// Every declaration of `name` in comment-stripped Java: a name followed by a parameter list and
/// either a body or (for a native) `;`, preceded by its modifiers and type.
fn java_methods(source: &str, name: &str) -> Vec<JavaMethod> {
    let blank = blank_literals(source);
    let call = format!("{name}(");
    let mut found = Vec::new();
    let mut search = 0;
    while let Some(rel) = blank[search..].find(&call) {
        let pos = search + rel;
        search = pos + call.len();
        let from = blank[..pos].rfind([';', '{', '}']).map_or(0, |i| i + 1);
        let modifiers = blank[from..pos].trim();
        let modifiers = modifiers
            .trim_start_matches("@Override")
            .trim_start()
            .to_string();
        let declares = matches!(
            modifiers.split_whitespace().next(),
            Some("public" | "private" | "static")
        ) && !modifiers.contains(['=', '(', '.'])
            && blank[..pos].ends_with([' ', '\n']);
        if !declares {
            continue;
        }
        let open = pos + name.len();
        let close = matching(&blank, open);
        let params = top_level_parts(&source[open + 1..close])
            .iter()
            .map(|p| {
                let mut words: Vec<&str> = p.split_whitespace().collect();
                let param = words.pop().expect("a parameter name").to_string();
                words.retain(|w| *w != "final");
                (words.join(" "), param)
            })
            .collect();
        let after = blank[close + 1..].trim_start();
        let body = if after.starts_with(';') {
            String::new()
        } else {
            let brace = close + 1 + blank[close + 1..].find('{').expect("a method body");
            source[brace + 1..matching(&blank, brace)].to_string()
        };
        found.push(JavaMethod {
            modifiers,
            params,
            body,
        });
    }
    found
}

/// Every `native` declaration of the Java class. One in a form this does not read is a problem.
fn java_natives(source: &str) -> (BTreeMap<String, Native>, Vec<String>) {
    let blank = blank_literals(source);
    let (mut natives, mut problems) = (BTreeMap::new(), Vec::new());
    for statement in blank.split([';', '{', '}']) {
        let words: Vec<&str> = statement.split_whitespace().collect();
        if !words.contains(&"native") {
            continue;
        }
        let parsed = statement.split_once('(').and_then(|(head, rest)| {
            let params = rest.rsplit_once(')')?.0;
            let head: Vec<&str> = head.split_whitespace().collect();
            let (is_static, ret, name) = match head.as_slice() {
                ["private", "native", ret, name] => (false, ret, name),
                ["private", "static", "native", ret, name] => (true, ret, name),
                _ => return None,
            };
            let params = top_level_parts(params)
                .iter()
                .map(|p| {
                    p.rsplit_once(char::is_whitespace)
                        .map(|(t, _)| t.trim().to_string())
                })
                .collect::<Option<Vec<_>>>()?;
            Some((
                name.to_string(),
                Native {
                    is_static,
                    ret: ret.to_string(),
                    params,
                },
            ))
        });
        match parsed {
            Some((name, native)) => {
                if natives.insert(name.clone(), native).is_some() {
                    problems.push(format!("Java overloads the native {name}"));
                }
            }
            None => problems.push(format!(
                "unreadable native declaration: {}",
                statement.trim()
            )),
        }
    }
    (natives, problems)
}

fn java_type(jni_type: &str) -> String {
    match jni_type {
        "jbyteArray" => "byte[]",
        "jlong" => "long",
        "jint" => "int",
        "jboolean" => "boolean",
        "jobject" => "JniHostBridge",
        "void" => "void",
        other => other,
    }
    .to_string()
}

/// The Java signature each JNI function of `prefix` implements.
fn jni_signatures(jni: &str, prefix: &str) -> BTreeMap<String, Native> {
    let mut found = BTreeMap::new();
    for part in jni.split("JNIEXPORT").skip(1) {
        let Some((head, rest)) = part.split_once('(') else {
            continue;
        };
        let words: Vec<&str> = head.split_whitespace().collect();
        let Some(name) = words.last().and_then(|w| w.strip_prefix(prefix)) else {
            continue;
        };
        let params = top_level_parts(rest.split_once(')').unwrap().0);
        let is_static = params[1].starts_with("jclass");
        found.insert(
            name.to_string(),
            Native {
                is_static,
                ret: java_type(words[0]),
                params: params[2..]
                    .iter()
                    .map(|p| java_type(p.split_whitespace().next().unwrap()))
                    .collect(),
            },
        );
    }
    found
}

fn native_name(export: &str) -> String {
    let wrapped = camel(export.strip_prefix("save_relay_").unwrap());
    format!("native{}{}", wrapped[..1].to_uppercase(), &wrapped[1..])
}

struct KotlinMethod<'a> {
    name: String,
    /// The Java type a caller sees.
    ret: String,
    /// Java type and name, as in `JavaMethod`.
    params: Vec<(String, String)>,
    body: &'a str,
}

/// The Java type of a Kotlin one. A type this does not know stays as it is, so it matches only a
/// Java type of the same name. Java has no nullable types: only a boxed primitive shows the `?`.
fn java_type_of_kotlin(kotlin_type: &str) -> String {
    match kotlin_type.trim() {
        "" | "Unit" => "void",
        "Int" => "int",
        "Long" => "long",
        "Boolean" => "boolean",
        "Int?" => "Integer",
        "Long?" => "Long",
        "Boolean?" => "Boolean",
        "ByteArray" | "ByteArray?" => "byte[]",
        other => other.strip_suffix('?').unwrap_or(other),
    }
    .to_string()
}

/// The public methods of the Kotlin `SaveRelay` class and its companion: signature, and body
/// text up to the next member.
fn kotlin_public_methods(kotlin: &str) -> Vec<KotlinMethod<'_>> {
    let class = kotlin.split("internal class JniHostBridge").next().unwrap();
    class
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("override ").unwrap_or(line);
            let (name, _) = line.strip_prefix("fun ")?.split_once('(')?;
            Some(name.to_string())
        })
        .map(|name| {
            let at = class.find(&format!("fun {name}(")).unwrap();
            let open = at + 4 + name.len();
            let close = matching(&blank_literals(class), open);
            let params = top_level_parts(&class[open + 1..close])
                .iter()
                .map(|p| {
                    let (param, rest) = p.split_once(':').unwrap();
                    let kotlin_type = rest.split('=').next().unwrap();
                    (java_type_of_kotlin(kotlin_type), param.trim().to_string())
                })
                .collect();
            let after = &class[close + 1..];
            let ret = after[..after.find(['=', '{']).unwrap()].trim();
            KotlinMethod {
                ret: java_type_of_kotlin(ret.strip_prefix(':').unwrap_or(ret)),
                params,
                body: kotlin_method_body(class, &name),
                name,
            }
        })
        .collect()
}

/// The arguments of each `native...(` call in a method body, written one way for both languages
/// (the UTF-8 encoding and `new` dropped), so a swapped or missing argument shows.
fn native_calls(body: &str) -> BTreeMap<String, Vec<String>> {
    let blank = blank_literals(body);
    let mut calls = BTreeMap::new();
    for (pos, _) in blank.match_indices("native") {
        if blank[..pos].chars().next_back().is_some_and(is_ident) {
            continue;
        }
        let name: String = blank[pos..].chars().take_while(|&c| is_ident(c)).collect();
        let open = pos + name.len();
        if !blank[open..].starts_with('(') {
            continue;
        }
        let args = top_level_parts(&body[open + 1..matching(&blank, open)])
            .iter()
            .map(|arg| {
                let arg = arg
                    .replace("if (accept) 1 else 0", "accept ? 1 : 0")
                    .replace("new ", "")
                    .replace("?.encodeToByteArray()", "")
                    .replace(".encodeToByteArray()", "");
                let arg: String = arg.split_whitespace().collect();
                match arg.strip_prefix("utf8(").and_then(|a| a.strip_suffix(')')) {
                    Some(inner) => inner.to_string(),
                    None => arg,
                }
            })
            .collect();
        calls.insert(name, args);
    }
    calls
}

/// The arguments of the `host.name(...)` call in a host bridge, written one way for both languages
/// (the UTF-8 decoding dropped).
fn host_call(bridge: &str, name: &str) -> Option<Vec<String>> {
    let blank = blank_literals(bridge);
    let call = format!("host.{name}(");
    let open = blank.find(&call)? + call.len() - 1;
    let args = top_level_parts(&bridge[open + 1..matching(&blank, open)])
        .iter()
        .map(|arg| {
            let arg: String = arg.split_whitespace().collect();
            let arg = arg.strip_prefix("headers==null?null:").unwrap_or(&arg);
            let arg = arg
                .replace("?.decodeToString()", "")
                .replace(".decodeToString()", "");
            match arg.strip_prefix("text(").and_then(|a| a.strip_suffix(')')) {
                Some(inner) => inner.to_string(),
                None => arg,
            }
        })
        .collect();
    Some(args)
}

/// Whether a Java host bridge method's only `return` is its `host.name(...)` call, unaltered, so
/// the host's answer (a store that refused, say) reaches the library.
fn returns_host_call(body: &str, name: &str) -> bool {
    let blank = blank_literals(body);
    let call = format!("return host.{name}(");
    blank.matches("return").count() == 1
        && blank.find(&call).is_some_and(|pos| {
            let close = matching(&blank, pos + call.len() - 1);
            blank[close + 1..].trim_start().starts_with(';')
        })
}

/// Each `trackedDownload("command"` of a method body.
fn tracked_command(body: &str) -> Option<&str> {
    body.split_once("trackedDownload(")
        .map(|(_, rest)| rest.split('"').nth(1).unwrap())
}

/// Everything the Java wrapper gets wrong against the header, the JNI shim and the Kotlin wrapper.
fn java_parity_problems(sources: &JavaSources) -> Vec<String> {
    let JavaSources {
        header_names,
        jni,
        kotlin,
        relay,
        bridge,
    } = sources;
    let (natives, mut problems) = java_natives(relay);
    let shim = jni_signatures(jni, "Java_org_saverelay_SaveRelay_");
    for (name, signature) in &shim {
        match natives.get(name) {
            None => problems.push(format!("Java lacks the native {name} of the JNI shim")),
            Some(java) if java != signature => problems.push(format!(
                "Java declares {name} as {java:?}, the JNI shim as {signature:?}"
            )),
            Some(_) => {}
        }
    }
    for name in natives.keys().filter(|n| !shim.contains_key(*n)) {
        problems.push(format!("Java declares {name}, which the JNI shim lacks"));
    }

    for export in header_names {
        let wrapped = export.strip_prefix("save_relay_").unwrap();
        if wrapped == "http_respond" {
            continue;
        }
        if wrapped.starts_with("session_") {
            if !JAVA_SESSION_EXEMPTIONS.contains(&export.as_str()) {
                problems.push(format!("session export {export} has no Java exemption"));
            }
            continue;
        }
        let native = native_name(export);
        if !natives.contains_key(&native) {
            problems.push(format!("Java lacks {native} for {export}"));
            continue;
        }
        let (method, visibility) = match wrapped {
            "init" => ("SaveRelay".to_string(), "public"),
            "free" => ("take".to_string(), "private"),
            _ => (camel(wrapped), "public"),
        };
        let calls_it = java_methods(relay, &method)
            .iter()
            .filter(|m| m.modifiers.starts_with(visibility))
            .any(|m| native_calls(&m.body).contains_key(&native));
        if !calls_it {
            problems.push(format!("Java {method} never calls {native} for {export}"));
        }
    }
    for exempted in JAVA_SESSION_EXEMPTIONS {
        if !header_names.iter().any(|n| n == exempted) {
            problems.push(format!("stale Java exemption {exempted}"));
        }
    }

    // What an app sees: every public Kotlin method, with the same parameter names and types, the
    // same return type, native calls and arguments, and the same download command.
    for kotlin_method in kotlin_public_methods(kotlin) {
        let KotlinMethod {
            name: method,
            ret,
            params,
            body,
        } = kotlin_method;
        let java = java_methods(relay, &method);
        let names: Vec<&str> = params.iter().map(|p| p.1.as_str()).collect();
        let Some(java) = java.iter().find(|m| {
            m.modifiers.starts_with("public")
                && m.params
                    .iter()
                    .map(|p| p.1.as_str())
                    .eq(names.iter().copied())
        }) else {
            problems.push(format!("Java lacks public {method}({})", names.join(", ")));
            continue;
        };
        let java_ret = java.modifiers.split_whitespace().last().unwrap_or_default();
        if java_ret != ret {
            problems.push(format!("Java {method} returns {java_ret}, Kotlin {ret}"));
        }
        if java.params != params {
            problems.push(format!(
                "Java {method} takes {:?}, Kotlin {params:?}",
                java.params
            ));
        }
        let (kotlin_calls, java_calls) = (native_calls(body), native_calls(&java.body));
        if kotlin_calls != java_calls {
            problems.push(format!(
                "Java {method} calls {java_calls:?}, Kotlin calls {kotlin_calls:?}"
            ));
        }
        if tracked_command(body) != tracked_command(&java.body) {
            problems.push(format!(
                "Java {method} tracks {:?}, Kotlin {:?}",
                tracked_command(&java.body),
                tracked_command(body)
            ));
        }
    }
    let init_args = |source: &str| native_calls(source).remove("nativeInit");
    let constructor = java_methods(relay, "SaveRelay")
        .into_iter()
        .map(|m| m.body)
        .collect::<String>();
    let kotlin_init = kotlin
        .split("val initialized: String")
        .nth(1)
        .and_then(|rest| rest.split("val isReady").next())
        .unwrap_or_default();
    if init_args(&constructor) != init_args(kotlin_init) {
        problems.push("the Java constructor passes nativeInit other arguments than Kotlin".into());
    }

    // The host callbacks the shim looks up by name and descriptor on the object of nativeInit.
    let init = jni
        .split("Java_org_saverelay_SaveRelay_nativeInit(")
        .nth(1)
        .and_then(|rest| rest.split("JNIEXPORT").next())
        .unwrap_or_default();
    let mut lookups = 0;
    for part in init.split("GetMethodID(").skip(1) {
        let literals: Vec<&str> = part.split('"').collect();
        let (name, descriptor) = (literals[1], literals[3]);
        lookups += 1;
        let found = java_methods(bridge, name).iter().any(|m| {
            let ret = m.modifiers.split_whitespace().last().unwrap_or_default();
            let params: String = m.params.iter().map(|p| java_descriptor(&p.0)).collect();
            format!("({params}){}", java_descriptor(ret)) == descriptor
        });
        if !found {
            problems.push(format!("JniHostBridge.java has no {name}{descriptor}"));
        }
        let kotlin_bridge = kotlin
            .split_once("internal class JniHostBridge")
            .map_or("", |(_, rest)| rest);
        let (java_args, kotlin_args) = (host_call(bridge, name), host_call(kotlin_bridge, name));
        if java_args.is_none() || java_args != kotlin_args {
            problems.push(format!(
                "JniHostBridge.java calls host.{name} with {java_args:?}, Kotlin with {kotlin_args:?}"
            ));
        }
        if !java_methods(bridge, name)
            .iter()
            .all(|m| returns_host_call(&m.body, name))
        {
            problems.push(format!(
                "JniHostBridge.java does not return what host.{name} answers"
            ));
        }
    }
    if lookups != 4 {
        problems.push(format!(
            "expected 4 host lookups in nativeInit, found {lookups}"
        ));
    }
    problems
}

fn java_descriptor(java_type: &str) -> String {
    match java_type {
        "byte[]" => "[B",
        "long" => "J",
        "int" => "I",
        "boolean" => "Z",
        "void" => "V",
        other => other,
    }
    .to_string()
}

#[test]
fn the_java_wrapper_matches_the_header_the_jni_shim_and_the_kotlin_wrapper() {
    let sources = java_sources();
    assert_eq!(java_natives(&sources.relay).0.len(), 52);
    assert_eq!(
        jni_signatures(&sources.jni, "Java_org_saverelay_SaveRelay_").len(),
        52
    );
    let methods = kotlin_public_methods(&sources.kotlin);
    assert!(methods.len() >= 50, "read only {} methods", methods.len());
    assert_eq!(java_parity_problems(&sources), Vec::<String>::new());
}

fn replaced(text: &str, from: &str, to: &str) -> String {
    assert!(text.contains(from), "nothing to break: `{from}`");
    text.replacen(from, to, 1)
}

fn assert_caught(sources: &JavaSources, expected: &str) {
    let problems = java_parity_problems(sources);
    assert!(
        problems.iter().any(|p| p.contains(expected)),
        "`{expected}` not reported: {problems:#?}"
    );
}

#[test]
fn java_parity_catches_each_mismatch() {
    let real = java_sources();
    let relay = |from: &str, to: &str, expected: &str| {
        let mut broken = real.clone();
        broken.relay = without_comments(&replaced(&real.relay, from, to));
        assert_caught(&broken, expected);
    };
    // A native missing, added, or declared in a way that would link and then misbehave.
    relay(
        "private native long nativeRemark(byte[] game);",
        "",
        "Java lacks the native nativeRemark",
    );
    relay(
        "private native long nativeWhereOpen();",
        "private native long nativeWhereOpen(); private native long nativeBogus();",
        "Java declares nativeBogus",
    );
    relay(
        "private native long nativeRemark(byte[] game);",
        "private native long nativeRemark(String game);",
        "Java declares nativeRemark as",
    );
    relay(
        "private native long nativeRemark(byte[] game);",
        "private native int nativeRemark(byte[] game);",
        "Java declares nativeRemark as",
    );
    relay(
        "private native long nativeHubPairFinish(int accept);",
        "private native long nativeHubPairFinish(boolean accept);",
        "Java declares nativeHubPairFinish as",
    );
    relay(
        "private static native int nativeInterfaceVersion();",
        "private native int nativeInterfaceVersion();",
        "Java declares nativeInterfaceVersion as",
    );
    relay(
        "private native long nativeWhereOpen();",
        "public native long nativeWhereOpen();",
        "unreadable native declaration",
    );
    // A public method missing, renamed, calling something else, or passing arguments wrongly.
    relay(
        "public String remark(String game)",
        "public String remarked(String game)",
        "Java remark never calls nativeRemark",
    );
    relay(
        "take(nativeRemark(utf8(game)))",
        "take(nativeWhereOpen())",
        "Java remark never calls nativeRemark",
    );
    relay(
        "take(nativeRemark(utf8(game)))",
        "\"\" /* take(nativeRemark(utf8(game))) */",
        "Java remark never calls nativeRemark",
    );
    relay(
        "nativeStatus(utf8(manifestJson), utf8(savesDir))",
        "nativeStatus(utf8(savesDir), utf8(manifestJson))",
        "Java status calls",
    );
    relay(
        "trackedDownload(\"hub-pull\"",
        "trackedDownload(\"game-files-download\"",
        "Java hubPull tracks",
    );
    relay(
        "public String hubProgress()",
        "String hubProgress()",
        "Java lacks public hubProgress()",
    );
    relay(
        "utf8(data),",
        "utf8(config),",
        "constructor passes nativeInit",
    );
    // A public type that differs, though the names and the native call agree.
    relay(
        "public int hubVersion()",
        "public long hubVersion()",
        "Java hubVersion returns long, Kotlin int",
    );
    relay(
        "String resolve, int timeoutMs)",
        "String resolve, long timeoutMs)",
        "Java pushBounded takes",
    );
    // The host callbacks.
    for (from, to, expected) in [
        (
            "credentialSet(byte[]",
            "credentialPut(byte[]",
            "no credentialSet",
        ),
        (
            "byte[] account, byte[] secret",
            "byte[] account, String secret",
            "no credentialSet",
        ),
        ("long maxResponseBytes", "int maxResponseBytes", "no http"),
        (
            "text(account), text(secret)",
            "text(secret), text(account)",
            "calls host.credentialSet with",
        ),
        (
            "return host.credentialSet(text(account), text(secret));",
            "host.credentialSet(text(account), text(secret)); return true;",
            "does not return what host.credentialSet answers",
        ),
        (
            "return host.credentialDelete(text(account));",
            "return host.credentialDelete(text(account)) || true;",
            "does not return what host.credentialDelete answers",
        ),
    ] {
        let mut broken = real.clone();
        broken.bridge = replaced(&real.bridge, from, to);
        assert_caught(&broken, expected);
    }
    // The other side moves: a new export, a new native, a new Kotlin method, a dead exemption.
    let mut broken = real.clone();
    broken.header_names.push("save_relay_bogus".into());
    assert_caught(&broken, "Java lacks nativeBogus for save_relay_bogus");

    let mut broken = real.clone();
    broken.jni.push_str(
        "\nJNIEXPORT jlong JNICALL\nJava_org_saverelay_SaveRelay_nativeBogus(JNIEnv *env, jobject thiz) {}\n",
    );
    assert_caught(&broken, "Java lacks the native nativeBogus");

    let mut broken = real.clone();
    broken.kotlin = replaced(
        &real.kotlin,
        "    fun whereOpen()",
        "    fun bogus(): String = take(nativeWhereOpen())\n\n    fun whereOpen()",
    );
    assert_caught(&broken, "Java lacks public bogus()");

    let mut broken = real.clone();
    broken
        .header_names
        .retain(|n| n != "save_relay_session_resume");
    assert_caught(&broken, "stale Java exemption save_relay_session_resume");

    let mut broken = real.clone();
    broken.header_names.push("save_relay_session_bogus".into());
    assert_caught(&broken, "session export save_relay_session_bogus");
}

/// The Kotlin half of the same promise: a native of the JNI shim missing from the Kotlin wrapper
/// makes the maps the Kotlin parity test compares differ.
#[test]
fn a_native_missing_from_the_kotlin_wrapper_is_caught() {
    let jni = jni_natives_for(
        &read("bindings/android/src/main/cpp/save_relay_jni.c"),
        "Java_org_saverelay_SaveRelay_",
    );
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    let broken = replaced(
        &kotlin,
        "private external fun nativeRemark(",
        "private fun gone(",
    );
    assert_ne!(jni, kotlin_externals(&broken));
}

/// The number that follows `marker`.
fn number_after(text: &str, marker: &str) -> String {
    let number: String = text
        .split_once(marker)
        .unwrap_or_else(|| panic!("no `{marker}`"))
        .1
        .trim_start_matches([' ', ':', '=', '*', '\n'])
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    assert!(!number.is_empty(), "no number after `{marker}`");
    number
}

/// Each constant both wrappers publish, against the header.
fn constant_problems(header: &str, kotlin: &str, java: &str) -> Vec<String> {
    let numbers = [
        (
            "INTERFACE_VERSION",
            number_after(header, "save sync and game files"),
        ),
        (
            "GAME_FILES_VERSION",
            number_after(header, "The version of the game-files interface above"),
        ),
        (
            "HUB_VERSION",
            number_after(header, "#define SAVE_RELAY_HUB_VERSION"),
        ),
        (
            "FINAL_PUSH_TIMEOUT_MS",
            number_after(kotlin, "const val FINAL_PUSH_TIMEOUT_MS"),
        ),
    ];
    let mut problems = Vec::new();
    for (name, value) in numbers {
        let kotlin_has = [
            format!("const val {name} = {value}\n"),
            format!("const val {name}: Int = {value}\n"),
        ];
        if !kotlin_has.iter().any(|line| kotlin.contains(line.as_str())) {
            problems.push(format!("Kotlin {name} is not {value}"));
        }
        if !java.contains(&format!("public static final int {name} = {value};")) {
            problems.push(format!("Java {name} is not {value}"));
        }
    }
    for (name, code) in [
        ("ERROR_DOWNLOAD_HOST_BLOCKED", "download_host_blocked"),
        ("ERROR_BUSY", "busy"),
        ("ERROR_INCOMPATIBLE_GAME_FILES", "incompatible_game_files"),
    ] {
        let quoted = format!("\"{code}\"");
        if !header.contains(&quoted) {
            problems.push(format!("the header lacks {quoted}"));
        }
        if !kotlin.contains(&format!("const val {name} = {quoted}")) {
            problems.push(format!("Kotlin {name} is not {quoted}"));
        }
        if !java.contains(&format!("public static final String {name} = {quoted};")) {
            problems.push(format!("Java {name} is not {quoted}"));
        }
    }
    problems
}

#[test]
fn the_java_and_kotlin_constants_equal_the_header() {
    let header = read("include/save_relay.h");
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    let java = java_file("SaveRelay");
    assert_eq!(
        constant_problems(&header, &kotlin, &java),
        Vec::<String>::new()
    );
    for (from, to, expected) in [
        (
            "GAME_FILES_VERSION = 7;",
            "GAME_FILES_VERSION = 70;",
            "Java GAME_FILES_VERSION",
        ),
        (
            "\"download_host_blocked\"",
            "\"download_blocked\"",
            "Java ERROR_DOWNLOAD_HOST_BLOCKED",
        ),
    ] {
        let broken = replaced(&java, from, to);
        let problems = constant_problems(&header, &kotlin, &broken);
        assert!(
            problems.iter().any(|p| p.contains(expected)),
            "{problems:?}"
        );
    }
    let moved = replaced(
        &header,
        "game-files interface above: 7.",
        "game-files interface above: 8.",
    );
    let problems = constant_problems(&moved, &kotlin, &java);
    assert!(problems.contains(&"Java GAME_FILES_VERSION is not 8".to_string()));
    assert!(problems.contains(&"Kotlin GAME_FILES_VERSION is not 8".to_string()));
}

/// What a source text check can hold the other Java files to: the host interface, the library
/// name rules, no Android or Kotlin dependency, and nothing javac would need more than
/// `android.jar` for.
#[test]
fn the_java_sources_load_like_kotlin_and_need_only_android_jar() {
    let library = java_file("SaveRelayLibrary");
    let relay = java_file("SaveRelay");
    let aar_sh = read("scripts/android-aar.sh");
    assert!(library.contains("public static final String DEFAULT_NAME = \"save_relay\";"));
    assert!(aar_sh.contains("\nLIB=save_relay\n"));
    assert!(
        !relay.contains("loadLibrary"),
        "only SaveRelayLibrary loads"
    );
    assert!(
        !relay.contains("static {"),
        "useLibrary must be able to run first"
    );
    for method in ["SaveRelay", "interfaceVersion"] {
        assert!(
            java_methods(&relay, method)
                .iter()
                .any(|m| m.body.contains("SaveRelayLibrary.ensureLoaded();")),
            "{method} must load the library"
        );
    }

    let mut files: Vec<String> = std::fs::read_dir(JAVA_SRC)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    for file in &files {
        let name = file.strip_suffix(".java").expect("only Java sources");
        let head = read(&format!("{JAVA_SRC}/{file}"));
        let head = head.split("package org.saverelay;").next().unwrap();
        for needle in ["MIT", "save-relay", "ACNH-Universal"] {
            assert!(head.contains(needle), "{file}'s header lacks {needle}");
        }
        let code = blank_literals(&java_file(name));
        // Lambdas and method references need build-tools' stubs on javac's classpath.
        for banned in ["->", "::", "import android.", "kotlin."] {
            assert!(!code.contains(banned), "{file} holds `{banned}`");
        }
        assert!(
            aar_sh.contains(file.as_str()),
            "scripts/android-aar.sh does not check for {file}"
        );
    }

    let host = java_file("SaveRelayHost");
    let http: Vec<&str> = bracketed(&host, "byte[] http(", '(', ')')
        .split(',')
        .map(|p| p.split_whitespace().last().unwrap())
        .collect();
    let fields: Vec<String> = header_struct_fields("SaveRelayHttpRequest")
        .iter()
        .filter(|f| *f != "body_len")
        .map(|f| camel(f))
        .collect();
    assert_eq!(http, fields, "SaveRelayHost.http parameters");
    let folders: Vec<String> = header_struct_fields("SaveRelayHost")
        .into_iter()
        .filter(|f| matches!(f.as_str(), "home" | "data" | "config" | "documents"))
        .collect();
    let constructor = java_methods(&relay, "SaveRelay");
    let params: Vec<&String> = constructor[0].params.iter().map(|p| &p.1).collect();
    assert_eq!(&params[..folders.len()], folders.iter().collect::<Vec<_>>());
}
