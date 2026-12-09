//! #501: build_id and nx_game_abi expectations in the C interface, JNI, Kotlin and Swift.
//!
//! Unconditional tests check the header, JNI shim, Kotlin wrapper, Swift wrapper and version
//! invariants by reading the source files (mirroring `ffi_header.rs`, `ffi_bindings.rs` and
//! `ffi_interface_version.rs`).
//!
//! `mod behaviour` exercises the four new C functions (`save_relay_game_files_plan_expecting`,
//! `save_relay_game_files_download_expecting`, `save_relay_game_files_plan_legacy_expecting`,
//! `save_relay_game_files_download_legacy_expecting`) against the local in-memory `RangeServer`.
//! Those tests require the four new `#[no_mangle]` functions in `src/ffi.rs` that the brief tells
//! Flint to add.

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn bracketed<'a>(text: &'a str, marker: &str, open: char, close: char) -> &'a str {
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("no {marker} in source"))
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
fn header_declares_expecting_functions_documents_version_and_errors_and_keeps_versions_unchanged() {
    let ffi = read("src/ffi.rs");
    let header = read("include/save_relay.h");
    let compact_header = compact(&header);

    // Existing version constants and existing function signatures remain unchanged (ADR 0007).
    assert!(ffi.contains("pub const INTERFACE_VERSION: c_int = 1;"));
    assert!(ffi.contains("pub const GAME_FILES_ABI_VERSION: c_int = 2;"));
    assert!(header.contains("interface, save sync and game files: 1."));
    assert!(header.contains("The version of the game-files interface above: 2."));

    for untouched in [
        "char *save_relay_game_files_plan(const char *app_id, const char *dest_dir, const char *state_dir);",
        "char *save_relay_game_files_download(const char *app_id, const char *dest_dir, const char *state_dir);",
        "char *save_relay_game_files_plan_legacy(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root);",
        "char *save_relay_game_files_download_legacy(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root);",
    ] {
        assert!(
            compact_header.contains(&compact(untouched)),
            "include/save_relay.h altered or removed existing declaration: {untouched}"
        );
    }

    // The four new expecting functions are declared in include/save_relay.h.
    for added in [
        "char *save_relay_game_files_plan_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *expect_build_ids, const char *expect_abi);",
        "char *save_relay_game_files_download_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *expect_build_ids, const char *expect_abi);",
        "char *save_relay_game_files_plan_legacy_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root, const char *expect_build_ids, const char *expect_abi);",
        "char *save_relay_game_files_download_legacy_expecting(const char *app_id, const char *dest_dir, const char *state_dir, const char *legacy_root, const char *expect_build_ids, const char *expect_abi);",
    ] {
        assert!(
            compact_header.contains(&compact(added)),
            "include/save_relay.h lacks declaration: {added}"
        );
    }

    // The header's VERSION paragraph documents the new functions and incompatible_game_files.
    let version_section = header
        .split("VERSION.")
        .nth(1)
        .expect("include/save_relay.h lacks VERSION.")
        .split("SERVICE.")
        .next()
        .expect("include/save_relay.h lacks SERVICE.");
    for needle in [
        "save_relay_game_files_plan_expecting",
        "save_relay_game_files_download_expecting",
        "save_relay_game_files_plan_legacy_expecting",
        "save_relay_game_files_download_legacy_expecting",
        "incompatible_game_files",
    ] {
        assert!(
            version_section.contains(needle),
            "header VERSION paragraph lacks {needle}"
        );
    }

    // The header's ERRORS paragraph documents incompatible_game_files.
    let errors_section = header
        .split("ERRORS.")
        .nth(1)
        .expect("include/save_relay.h lacks ERRORS.")
        .split("FREE SPACE.")
        .next()
        .expect("include/save_relay.h lacks FREE SPACE.");
    assert!(
        errors_section.contains("\"incompatible_game_files\""),
        "header ERRORS paragraph lacks \"incompatible_game_files\""
    );
}

#[test]
fn jni_shim_and_kotlin_wrapper_expose_expecting_methods_and_error_constant() {
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");

    assert!(kotlin.contains("const val INTERFACE_VERSION = 1"));
    assert!(kotlin.contains("const val GAME_FILES_VERSION = 2"));
    assert!(
        kotlin.contains("ERROR_INCOMPATIBLE_GAME_FILES = \"incompatible_game_files\""),
        "SaveRelay.kt lacks ERROR_INCOMPATIBLE_GAME_FILES"
    );

    let pairs = [
        (
            "nativeGameFilesPlanExpecting",
            "save_relay_game_files_plan_expecting",
            "gameFilesPlanExpecting",
            5usize,
            false,
        ),
        (
            "nativeGameFilesDownloadExpecting",
            "save_relay_game_files_download_expecting",
            "gameFilesDownloadExpecting",
            5usize,
            true,
        ),
        (
            "nativeGameFilesPlanLegacyExpecting",
            "save_relay_game_files_plan_legacy_expecting",
            "gameFilesPlanLegacyExpecting",
            6usize,
            false,
        ),
        (
            "nativeGameFilesDownloadLegacyExpecting",
            "save_relay_game_files_download_legacy_expecting",
            "gameFilesDownloadLegacyExpecting",
            6usize,
            true,
        ),
    ];

    for (native, c_fn, method, expected_java_params, is_download) in pairs {
        let jni_marker = format!("Java_org_saverelay_SaveRelay_{native}(");
        assert!(
            jni.contains(&jni_marker),
            "save_relay_jni.c lacks {jni_marker}"
        );
        let jni_params = bracketed(&jni, &jni_marker, '(', ')');
        let jni_count = jni_params
            .split(',')
            .filter(|p| !p.trim().is_empty())
            .count();
        assert_eq!(
            jni_count,
            expected_java_params + 2,
            "{jni_marker} parameter count"
        );
        let jni_body = bracketed(&jni[jni.find(&jni_marker).unwrap()..], "{", '{', '}');
        assert!(
            jni_body.contains(&format!("{c_fn}(")),
            "{jni_marker} must call {c_fn}"
        );

        let ext_marker = format!("private external fun {native}(");
        assert!(
            kotlin.contains(&ext_marker),
            "SaveRelay.kt lacks {ext_marker}"
        );
        let ext_params = bracketed(&kotlin, &ext_marker, '(', ')');
        let ext_count = ext_params
            .split(',')
            .filter(|p| !p.trim().is_empty())
            .count();
        assert_eq!(
            ext_count, expected_java_params,
            "{ext_marker} parameter count"
        );

        let fun_marker = format!("fun {method}(");
        assert!(
            kotlin.contains(&fun_marker),
            "SaveRelay.kt lacks {fun_marker}"
        );
        let after_fun = &kotlin[kotlin.find(&fun_marker).unwrap()..];
        let next_member = after_fun[fun_marker.len()..]
            .find("\n    fun ")
            .or_else(|| after_fun[fun_marker.len()..].find("\n    override fun "))
            .or_else(|| after_fun[fun_marker.len()..].find("\n    private "))
            .unwrap_or(after_fun.len() - fun_marker.len());
        let fun_body = &after_fun[..fun_marker.len() + next_member];
        assert!(
            fun_body.contains(&format!("{native}(")),
            "SaveRelay.kt {method} must call {native}"
        );
        if is_download {
            assert!(
                fun_body.contains("trackedDownload(\"game-files-download\")"),
                "SaveRelay.kt {method} must use trackedDownload(\"game-files-download\")"
            );
        }
    }
}

#[test]
fn swift_wrapper_exposes_expecting_methods_and_error_constant() {
    let swift = read("bindings/ios/SaveRelay.swift");

    assert!(swift.contains("public static let expectedInterfaceVersion: Int32 = 1"));
    assert!(swift.contains("public static let gameFilesVersion: Int32 = 2"));
    assert!(
        swift.contains("errorIncompatibleGameFiles = \"incompatible_game_files\""),
        "SaveRelay.swift lacks errorIncompatibleGameFiles"
    );

    for (method, c_fn) in [
        (
            "gameFilesPlanExpecting",
            "save_relay_game_files_plan_expecting",
        ),
        (
            "gameFilesDownloadExpecting",
            "save_relay_game_files_download_expecting",
        ),
        (
            "gameFilesPlanLegacyExpecting",
            "save_relay_game_files_plan_legacy_expecting",
        ),
        (
            "gameFilesDownloadLegacyExpecting",
            "save_relay_game_files_download_legacy_expecting",
        ),
    ] {
        let marker = format!("public func {method}(");
        assert!(swift.contains(&marker), "SaveRelay.swift lacks {marker}");
        let start = swift.find(&marker).unwrap();
        let params = bracketed(&swift[start..], &marker, '(', ')');
        let after_params = &swift[start + marker.len() + params.len() + 1..];
        let body = bracketed(after_params, "{", '{', '}');
        assert!(
            body.contains(&format!("{c_fn}(")),
            "SaveRelay.swift {method} must call {c_fn}"
        );
    }
}

#[cfg(all(feature = "ffi", feature = "http"))]
#[path = "support_gamefiles/mod.rs"]
mod support_gamefiles;

#[cfg(all(feature = "ffi", feature = "http"))]
mod behaviour {
    use super::support_gamefiles::*;
    use save_relay::clients::ClientSet;
    use save_relay::fake::SIGN_IN_CODE;
    // These four functions are added by Flint per FLINT-BRIEF.md (#501):
    use save_relay::ffi::{
        init_with_net, save_relay_free, save_relay_game_files_download,
        save_relay_game_files_download_expecting, save_relay_game_files_download_legacy_expecting,
        save_relay_game_files_plan, save_relay_game_files_plan_expecting,
        save_relay_game_files_plan_legacy_expecting, save_relay_game_files_progress,
        save_relay_game_files_version, save_relay_interface_version, save_relay_sign_in_finish,
        save_relay_sign_in_start, SaveRelayHost, SaveRelayHttpRequest, SaveRelayHttpSink,
    };
    use serde_json::Value;
    use std::collections::HashMap;
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::path::PathBuf;
    use std::sync::Mutex;

    static SERIAL: Mutex<()> = Mutex::new(());
    static SECRETS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

    unsafe extern "C" fn cred_get(
        _: *mut c_void,
        account: *const c_char,
        buf: *mut u8,
        cap: usize,
        len: *mut usize,
    ) -> c_int {
        let account = CStr::from_ptr(account).to_str().unwrap();
        match SECRETS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .get(account)
        {
            Some(secret) if secret.len() <= cap => {
                std::ptr::copy_nonoverlapping(secret.as_ptr(), buf, secret.len());
                *len = secret.len();
                0
            }
            Some(_) => 2,
            None => 1,
        }
    }

    unsafe extern "C" fn cred_set(
        _: *mut c_void,
        account: *const c_char,
        secret: *const c_char,
    ) -> c_int {
        SECRETS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(
                CStr::from_ptr(account).to_str().unwrap().into(),
                CStr::from_ptr(secret).to_str().unwrap().into(),
            );
        0
    }

    unsafe extern "C" fn cred_delete(_: *mut c_void, account: *const c_char) -> c_int {
        SECRETS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .remove(CStr::from_ptr(account).to_str().unwrap());
        0
    }

    unsafe extern "C" fn http(
        _: *mut c_void,
        _: *const SaveRelayHttpRequest,
        _: *mut SaveRelayHttpSink,
    ) -> c_int {
        9
    }

    fn c(text: &str) -> CString {
        CString::new(text).unwrap()
    }

    fn envelope(pointer: *mut c_char) -> Value {
        assert!(!pointer.is_null());
        let text = unsafe { CStr::from_ptr(pointer) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe { save_relay_free(pointer) };
        serde_json::from_str(&text).unwrap()
    }

    struct Rig {
        root: PathBuf,
        server: RangeServer,
        big: Vec<u8>,
        small: Vec<u8>,
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    fn setup_rig(name: &str) -> Rig {
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        SECRETS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .clear();
        let root = folder(name);
        let (home, data, config) = (root.join("h"), root.join("d"), root.join("c"));
        for dir in [&home, &data, &config] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let server = RangeServer::start();
        let paths = [&home, &data, &config].map(|p| c(p.to_str().unwrap()));
        let host = SaveRelayHost {
            user_data: std::ptr::null_mut(),
            home: paths[0].as_ptr(),
            data: paths[1].as_ptr(),
            config: paths[2].as_ptr(),
            documents: std::ptr::null(),
            cred_get: Some(cred_get),
            cred_set: Some(cred_set),
            cred_delete: Some(cred_delete),
            http: Some(http),
        };
        let init: Value = serde_json::from_str(&unsafe {
            init_with_net(&host, None, Some(server.transport()), ClientSet::shipped())
        })
        .unwrap();
        assert_eq!(init["ok"], true, "{init}");

        let started = envelope(unsafe {
            save_relay_sign_in_start(
                c("dropbox").as_ptr(),
                c("saverelay://oauth").as_ptr(),
                c("phone").as_ptr(),
                std::ptr::null(),
            )
        });
        let url = started["data"]["url"].as_str().unwrap();
        let sign_state = url
            .split("state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let redirect = format!("saverelay://oauth?code={SIGN_IN_CODE}&state={sign_state}");
        let finished = envelope(unsafe { save_relay_sign_in_finish(c(&redirect).as_ptr()) });
        assert_eq!(finished["ok"], true, "{finished}");

        Rig {
            root,
            server,
            big: body(11, 200_000),
            small: body(12, 1_500),
            _serial: serial,
        }
    }

    fn labeled_manifest(
        app: Option<&str>,
        build_id: Option<&str>,
        abi: Option<&str>,
        files: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let file_entries: Vec<Value> = files
            .iter()
            .map(|(path, bytes)| {
                serde_json::json!({
                    "path": path,
                    "size": bytes.len(),
                    "sha256": sha(bytes),
                })
            })
            .collect();
        let mut value = serde_json::json!({
            "version": 1,
            "files": file_entries,
        });
        if let Some(app) = app {
            value["app_id"] = Value::String(app.into());
        }
        if let Some(build_id) = build_id {
            value["build_id"] = Value::String(build_id.into());
        }
        if let Some(abi) = abi {
            value["nx_game_abi"] = Value::String(abi.into());
        }
        serde_json::to_vec(&value).unwrap()
    }

    fn put_labeled_game(
        server: &RangeServer,
        app: &str,
        build_id: Option<&str>,
        abi: Option<&str>,
        files: &[(&str, &[u8])],
    ) {
        server.put(
            &format!("game-files/{app}/{OS}/manifest.json"),
            labeled_manifest(Some(app), build_id, abi, files),
        );
        for (path, bytes) in files {
            server.put(
                &format!("game-files/{app}/{OS}/files/{path}"),
                bytes.to_vec(),
            );
        }
    }

    fn assert_no_payload_fetched(server: &RangeServer) {
        assert!(
            server.log().iter().all(|(_, range)| range.is_none()),
            "a payload byte was requested: {:?}",
            server.log()
        );
    }

    // Needs `save_relay_game_files_plan_expecting` and `save_relay_game_files_download_expecting`
    // in `src/ffi.rs`.
    #[test]
    fn mismatched_build_id_or_abi_returns_incompatible_envelope_and_fetches_no_payload() {
        let rig = setup_rig("ffi-exp-mismatch");
        put_labeled_game(
            &rig.server,
            "exp-app",
            Some("OTHER_BUILD"),
            Some("abi-v1"),
            &[("big.bin", &rig.big)],
        );
        let dest = rig.root.join("game-mismatch");
        let state = rig.root.join("state-mismatch");
        let (app_c, dest_c, state_c) = (
            c("exp-app"),
            c(dest.to_str().unwrap()),
            c(state.to_str().unwrap()),
        );

        // Mismatched build_id on plan_expecting.
        rig.server.clear_log();
        let plan = envelope(unsafe {
            save_relay_game_files_plan_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["THE_BUILD"]"#).as_ptr(),
                c("abi-v1").as_ptr(),
            )
        });
        assert_eq!(plan["ok"], false, "{plan}");
        assert_eq!(plan["command"], "game-files-plan");
        assert_eq!(plan["error"]["code"], "incompatible_game_files", "{plan}");
        assert_eq!(plan["error"]["class"], "fatal");
        let msg = plan["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("THE_BUILD") && msg.contains("OTHER_BUILD"),
            "{msg}"
        );
        assert_no_payload_fetched(&rig.server);
        assert!(!dest.exists());
        assert!(!state.exists());

        // Mismatched build_id on download_expecting.
        rig.server.clear_log();
        let dl = envelope(unsafe {
            save_relay_game_files_download_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["THE_BUILD"]"#).as_ptr(),
                c("abi-v1").as_ptr(),
            )
        });
        assert_eq!(dl["ok"], false, "{dl}");
        assert_eq!(dl["command"], "game-files-download");
        assert_eq!(dl["error"]["code"], "incompatible_game_files", "{dl}");
        assert_eq!(dl["error"]["class"], "fatal");
        assert_no_payload_fetched(&rig.server);
        assert!(!dest.exists());
        assert!(!state.exists());
        let progress = envelope(save_relay_game_files_progress());
        assert_eq!(progress["data"]["app_id"], "exp-app", "{progress}");
        assert_eq!(progress["data"]["state"], "error", "{progress}");

        // Mismatched ABI when build_id matches (case-insensitively).
        rig.server.clear_log();
        let bad_abi = envelope(unsafe {
            save_relay_game_files_download_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["other_build"]"#).as_ptr(),
                c("abi-v2").as_ptr(),
            )
        });
        assert_eq!(
            bad_abi["error"]["code"], "incompatible_game_files",
            "{bad_abi}"
        );
        assert_eq!(bad_abi["error"]["class"], "fatal");
        assert_no_payload_fetched(&rig.server);

        // Missing label when the host requires one.
        put_labeled_game(
            &rig.server,
            "exp-nolabel",
            None,
            None,
            &[("big.bin", &rig.big)],
        );
        let nolabel = c("exp-nolabel");
        rig.server.clear_log();
        let missing_build = envelope(unsafe {
            save_relay_game_files_plan_expecting(
                nolabel.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["THE_BUILD"]"#).as_ptr(),
                std::ptr::null(),
            )
        });
        assert_eq!(
            missing_build["error"]["code"], "incompatible_game_files",
            "{missing_build}"
        );
        assert_no_payload_fetched(&rig.server);

        rig.server.clear_log();
        let missing_abi = envelope(unsafe {
            save_relay_game_files_download_expecting(
                nolabel.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                std::ptr::null(),
                c("abi-v1").as_ptr(),
            )
        });
        assert_eq!(
            missing_abi["error"]["code"], "incompatible_game_files",
            "{missing_abi}"
        );
        assert_no_payload_fetched(&rig.server);
    }

    // Needs `save_relay_game_files_plan_expecting` and `save_relay_game_files_download_expecting`
    // in `src/ffi.rs`.
    #[test]
    fn matching_build_id_and_abi_downloads_and_untouched_calls_still_work() {
        assert_eq!(save_relay_interface_version(), 1);
        assert_eq!(save_relay_game_files_version(), 2);

        let rig = setup_rig("ffi-exp-match");
        put_labeled_game(
            &rig.server,
            "exp-ok",
            Some("Build-ABC"),
            Some("abi-v1"),
            &[("big.bin", &rig.big), ("sub/small.bin", &rig.small)],
        );
        let dest = rig.root.join("game-ok");
        let state = rig.root.join("state-ok");
        let (app_c, dest_c, state_c) = (
            c("exp-ok"),
            c(dest.to_str().unwrap()),
            c(state.to_str().unwrap()),
        );

        let plan = envelope(unsafe {
            save_relay_game_files_plan_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["other","bUILD-abc"]"#).as_ptr(),
                c("abi-v1").as_ptr(),
            )
        });
        assert_eq!(plan["ok"], true, "{plan}");
        assert_eq!(plan["data"]["build_id"], "Build-ABC");
        assert_eq!(plan["data"]["nx_game_abi"], "abi-v1");
        assert_eq!(plan["data"]["files_total"], 2);

        let dl = envelope(unsafe {
            save_relay_game_files_download_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                c(r#"["other","bUILD-abc"]"#).as_ptr(),
                c("abi-v1").as_ptr(),
            )
        });
        assert_eq!(dl["ok"], true, "{dl}");
        assert_eq!(dl["data"]["state"], "complete", "{dl}");
        assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), rig.big);
        assert_eq!(
            std::fs::read(dest.join("sub/small.bin")).unwrap(),
            rig.small
        );

        // Empty array / NULL / empty ABI skips the check.
        let dest_skip = rig.root.join("game-skip");
        let state_skip = rig.root.join("state-skip");
        let skip = envelope(unsafe {
            save_relay_game_files_download_expecting(
                app_c.as_ptr(),
                c(dest_skip.to_str().unwrap()).as_ptr(),
                c(state_skip.to_str().unwrap()).as_ptr(),
                c("[]").as_ptr(),
                c("").as_ptr(),
            )
        });
        assert_eq!(skip["ok"], true, "{skip}");
        assert_eq!(skip["data"]["state"], "complete", "{skip}");

        // Existing un-expecting functions remain untouched and work as before.
        let dest_old = rig.root.join("game-old");
        let state_old = rig.root.join("state-old");
        let old_plan = envelope(unsafe {
            save_relay_game_files_plan(
                app_c.as_ptr(),
                c(dest_old.to_str().unwrap()).as_ptr(),
                c(state_old.to_str().unwrap()).as_ptr(),
            )
        });
        assert_eq!(old_plan["ok"], true, "{old_plan}");
        let old_dl = envelope(unsafe {
            save_relay_game_files_download(
                app_c.as_ptr(),
                c(dest_old.to_str().unwrap()).as_ptr(),
                c(state_old.to_str().unwrap()).as_ptr(),
            )
        });
        assert_eq!(old_dl["ok"], true, "{old_dl}");
        assert_eq!(old_dl["data"]["state"], "complete", "{old_dl}");
    }

    // Needs `save_relay_game_files_plan_legacy_expecting` and
    // `save_relay_game_files_download_legacy_expecting` in `src/ffi.rs`.
    #[test]
    fn legacy_expecting_variants_check_expectations_and_download_from_legacy_root() {
        const LEGACY_ROOT: &str = "acnh-universal-game/android";
        let rig = setup_rig("ffi-exp-legacy");
        rig.server.put(
            &format!("{LEGACY_ROOT}/manifest.json"),
            labeled_manifest(
                None,
                Some("ACNH-Build-1"),
                Some("nx-1"),
                &[("lib/big.bin", &rig.big)],
            ),
        );
        rig.server
            .put(&format!("{LEGACY_ROOT}/lib/big.bin"), rig.big.clone());

        let dest = rig.root.join("game-legacy");
        let state = rig.root.join("state-legacy");
        let (app_c, dest_c, state_c, root_c) = (
            c("acnh"),
            c(dest.to_str().unwrap()),
            c(state.to_str().unwrap()),
            c(LEGACY_ROOT),
        );

        // Wrong build id via plan_legacy_expecting.
        rig.server.clear_log();
        let bad_plan = envelope(unsafe {
            save_relay_game_files_plan_legacy_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                root_c.as_ptr(),
                c(r#"["OTHER"]"#).as_ptr(),
                c("nx-1").as_ptr(),
            )
        });
        assert_eq!(
            bad_plan["error"]["code"], "incompatible_game_files",
            "{bad_plan}"
        );
        assert_eq!(bad_plan["error"]["class"], "fatal");
        assert_no_payload_fetched(&rig.server);

        // Wrong ABI via download_legacy_expecting.
        rig.server.clear_log();
        let bad_dl = envelope(unsafe {
            save_relay_game_files_download_legacy_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                root_c.as_ptr(),
                c(r#"["acnh-build-1"]"#).as_ptr(),
                c("nx-2").as_ptr(),
            )
        });
        assert_eq!(
            bad_dl["error"]["code"], "incompatible_game_files",
            "{bad_dl}"
        );
        assert_eq!(bad_dl["error"]["class"], "fatal");
        assert_no_payload_fetched(&rig.server);
        assert!(!dest.exists());

        // Matching build_id (case-insensitive) and ABI downloads from legacy root.
        let ok_plan = envelope(unsafe {
            save_relay_game_files_plan_legacy_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                root_c.as_ptr(),
                c(r#"["acnh-build-1"]"#).as_ptr(),
                c("nx-1").as_ptr(),
            )
        });
        assert_eq!(ok_plan["ok"], true, "{ok_plan}");
        assert_eq!(ok_plan["data"]["remote_root"], LEGACY_ROOT);

        let ok_dl = envelope(unsafe {
            save_relay_game_files_download_legacy_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                root_c.as_ptr(),
                c(r#"["acnh-build-1"]"#).as_ptr(),
                c("nx-1").as_ptr(),
            )
        });
        assert_eq!(ok_dl["ok"], true, "{ok_dl}");
        assert_eq!(ok_dl["data"]["state"], "complete", "{ok_dl}");
        assert_eq!(std::fs::read(dest.join("lib/big.bin")).unwrap(), rig.big);
    }

    // Needs `save_relay_game_files_plan_expecting` and `save_relay_game_files_download_expecting`
    // in `src/ffi.rs`.
    #[test]
    fn invalid_expect_build_ids_json_returns_usage_and_leaves_progress_unchanged() {
        let rig = setup_rig("ffi-exp-usage");
        put_labeled_game(
            &rig.server,
            "exp-usage",
            Some("B1"),
            Some("nx-1"),
            &[("small.bin", &rig.small)],
        );
        let dest = rig.root.join("game-usage");
        let state = rig.root.join("state-usage");
        let (app_c, dest_c, state_c) = (
            c("exp-usage"),
            c(dest.to_str().unwrap()),
            c(state.to_str().unwrap()),
        );

        let done = envelope(unsafe {
            save_relay_game_files_download_expecting(
                app_c.as_ptr(),
                dest_c.as_ptr(),
                state_c.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            )
        });
        assert_eq!(done["data"]["state"], "complete", "{done}");

        for bad_json in ["not-json", "{}", "[123]", "[\"\"]", ""] {
            let bad_c = c(bad_json);
            let plan_err = envelope(unsafe {
                save_relay_game_files_plan_expecting(
                    app_c.as_ptr(),
                    dest_c.as_ptr(),
                    state_c.as_ptr(),
                    bad_c.as_ptr(),
                    std::ptr::null(),
                )
            });
            assert_eq!(plan_err["ok"], false, "{bad_json}: {plan_err}");
            assert_eq!(plan_err["error"]["code"], "usage", "{bad_json}: {plan_err}");

            let dl_err = envelope(unsafe {
                save_relay_game_files_download_expecting(
                    app_c.as_ptr(),
                    dest_c.as_ptr(),
                    state_c.as_ptr(),
                    bad_c.as_ptr(),
                    std::ptr::null(),
                )
            });
            assert_eq!(dl_err["ok"], false, "{bad_json}: {dl_err}");
            assert_eq!(dl_err["error"]["code"], "usage", "{bad_json}: {dl_err}");
        }

        let after = envelope(save_relay_game_files_progress());
        assert_eq!(after["data"]["app_id"], "exp-usage", "{after}");
        assert_eq!(after["data"]["state"], "complete", "{after}");
    }
}
