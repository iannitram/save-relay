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

#[test]
fn every_exported_function_is_called_by_the_jni_shim_and_the_swift_wrapper() {
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let swift = read("bindings/ios/SaveRelay.swift");
    let names = header_functions();
    assert!(names.len() >= 17, "{names:?}");
    // The sink function is used inside the http callbacks; `free` inside `take`.
    for name in &names {
        let call = format!("{name}(");
        assert!(jni.contains(&call), "save_relay_jni.c never calls {name}");
        assert!(swift.contains(&call), "SaveRelay.swift never calls {name}");
    }
}

/// `Java_org_saverelay_SaveRelay_<name>` -> number of Java parameters (those after env, thiz).
fn jni_natives(jni: &str) -> BTreeMap<String, usize> {
    let mut found = BTreeMap::new();
    for part in jni.split("Java_org_saverelay_SaveRelay_").skip(1) {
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
    let jni = jni_natives(&read("bindings/android/src/main/cpp/save_relay_jni.c"));
    let kotlin = kotlin_externals(&read(
        "bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt",
    ));
    assert_eq!(jni, kotlin);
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
        "gameFilesProgress",
        "gameFilesCancel",
        "gameFilesCleanup",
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

/// Field names of the header's `typedef struct <name> { ... }`, in order.
fn header_struct_fields(name: &str) -> Vec<String> {
    let mut header = read("include/save_relay.h");
    while let Some(start) = header.find("/*") {
        let end = start + header[start..].find("*/").expect("unterminated comment") + 2;
        header.replace_range(start..end, " ");
    }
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
                None => field
                    .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .next()
                    .unwrap(),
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
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    let swift = read("bindings/ios/SaveRelay.swift");
    let natives = kotlin_externals(&kotlin);
    let names = header_functions();
    assert!(names.len() >= 17, "{names:?}");
    for name in names {
        let wrapped = name.strip_prefix("save_relay_").unwrap();
        // The sink function is called inside the http callbacks, not wrapped for apps.
        if wrapped == "http_respond" {
            continue;
        }
        let native = {
            let c = camel(wrapped);
            format!("native{}{}", c[..1].to_uppercase(), &c[1..])
        };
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
        // `init` is the constructor, `free` is called by `take`; the rest are public methods.
        if matches!(wrapped, "init" | "free") {
            assert!(
                kotlin.contains(&format!("{native}(")),
                "SaveRelay.kt never calls {native}"
            );
            continue;
        }
        let method = camel(wrapped);
        if wrapped == "game_files_version" {
            assert!(
                swift.contains("func nativeGameFilesVersion("),
                "Swift lacks {method}"
            );
        } else {
            assert!(
                swift.contains(&format!("func {method}(")),
                "Swift lacks {method} for {name}"
            );
        }
        assert!(
            kotlin.contains(&format!("fun {method}(")),
            "Kotlin lacks {method} for {name}"
        );
        assert!(
            kotlin.contains(&format!("{native}(")) && swift.contains(&format!("{name}(")),
            "a wrapper of {name} does not reach it"
        );
    }
    // `init` has no method of its own: Swift calls it from its initializer.
    assert!(swift.contains("save_relay_init("));
}

#[test]
fn the_wrappers_mirror_the_host_struct_field_for_field() {
    let fields = header_struct_fields("SaveRelayHost");
    assert_eq!(fields.len(), 9, "{fields:?}");

    // Swift builds it with a labelled initializer: same labels, same order.
    let swift = read("bindings/ios/SaveRelay.swift");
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

    // The JNI shim builds it with a positional initializer: the n-th value is the n-th field.
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let values: Vec<String> = bracketed(&jni, "SaveRelayHost native = {", '{', '}')
        .split(',')
        .map(|value| value.split_whitespace().collect::<Vec<_>>().join(""))
        .collect();
    assert_eq!(
        values.len(),
        fields.len(),
        "the JNI initializer has {values:?} for fields {fields:?}"
    );
    for (field, value) in fields.iter().zip(&values).skip(1) {
        // `cred_get` is `host_credential_get` here; the folders are `home_text` and so on.
        let expected = field.replace("cred_", "credential_");
        assert!(
            value.contains(&expected),
            "JNI initializer: `{value}` is not where the header has `{field}`"
        );
    }

    // The Kotlin interface has one method per callback, named as the JNI shim looks it up.
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelayHost.kt");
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
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let swift = read("bindings/ios/SaveRelay.swift");
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelayHost.kt");
    for field in &fields {
        assert!(
            jni.contains(&format!("request->{field}")),
            "the JNI shim never reads {field}"
        );
        assert!(
            swift.contains(&format!("raw.{field}")),
            "SaveRelay.swift never reads {field}"
        );
    }
    // What the apps see: every field but the length (carried by the array) under its camel name.
    let public: Vec<String> = fields
        .iter()
        .filter(|f| *f != "body_len")
        .map(|f| camel(f))
        .collect();
    let kotlin_params: Vec<String> = bracketed(&kotlin, "fun http(", '(', ')')
        .split(',')
        .filter(|p| !p.trim().is_empty())
        .map(|p| p.split_once(':').unwrap().0.trim().to_string())
        .collect();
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
        .map(|line| line.split(':').next().unwrap().to_string())
        .collect();
    assert_eq!(swift_props, public, "SaveRelayRequest properties");
}
