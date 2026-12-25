//! `save_relay_interface_version()` (#377, `docs/adr/0007-compatibility-rule.md`): the one number
//! for the whole C interface is the same in the header, the Rust constant, the JNI shim, the
//! Kotlin wrapper and the Swift wrapper. The wrappers cannot be compiled on every machine this
//! suite runs on (CI's `bindings` job does that), so the sources are read.

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{path}: {error}"))
        .replace("\r\n", "\n")
}

/// The decimal number right after `marker`, skipping `:`, `=` and spaces.
fn number_after(text: &str, marker: &str) -> String {
    text.split(marker)
        .nth(1)
        .unwrap_or_else(|| panic!("no {marker}"))
        .trim_start_matches([' ', ':', '='])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect()
}

#[test]
fn the_interface_version_is_the_same_everywhere() {
    let version = number_after(&read("src/ffi.rs"), "INTERFACE_VERSION: c_int");
    assert!(!version.is_empty());
    assert_eq!(
        number_after(
            &read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt"),
            "const val INTERFACE_VERSION"
        ),
        version
    );
    assert_eq!(
        number_after(
            &read("bindings/ios/SaveRelay.swift"),
            "static let expectedInterfaceVersion: Int32"
        ),
        version
    );
    // The header states the number in its comment: "...game files: 1."
    let header = read("include/save_relay.h");
    let comment = header
        .split("int save_relay_interface_version(void);")
        .next()
        .unwrap();
    assert!(
        comment.contains(&format!("game files: {version}.")),
        "the header comment names another version than {version}"
    );
}

#[test]
fn both_wrappers_and_the_jni_shim_reach_the_call() {
    let jni = read("bindings/android/src/main/cpp/save_relay_jni.c");
    assert!(jni.contains("Java_org_saverelay_SaveRelay_nativeInterfaceVersion("));
    let jni_sig = jni
        .split("Java_org_saverelay_SaveRelay_nativeInterfaceVersion(")
        .nth(1)
        .unwrap()
        .split(')')
        .next()
        .unwrap();
    assert!(
        jni_sig.contains("jclass"),
        "nativeInterfaceVersion must be a static JNI method taking jclass"
    );
    assert!(jni.contains("save_relay_interface_version()"));

    let kotlin = read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt");
    let companion = kotlin
        .split("companion object {")
        .nth(1)
        .expect("SaveRelay.kt lacks companion object");
    assert!(
        companion.contains(
            "@JvmStatic\n        fun interfaceVersion(): Int {\n            SaveRelayLibrary.ensureLoaded()\n            return nativeInterfaceVersion()\n        }"
        ),
        "SaveRelay.interfaceVersion() must be callable before creating a SaveRelay"
    );
    assert!(
        companion
            .contains("@JvmStatic\n        private external fun nativeInterfaceVersion(): Int"),
        "nativeInterfaceVersion() must be a @JvmStatic external in companion object"
    );

    let swift = read("bindings/ios/SaveRelay.swift");
    assert!(swift.contains("public static func interfaceVersion() -> Int32"));
    assert!(swift.contains("save_relay_interface_version()"));
}

/// The library answers the same number without `save_relay_init`.
#[cfg(feature = "ffi")]
#[test]
fn the_library_answers_the_version_before_init() {
    let expected: i32 = number_after(&read("src/ffi.rs"), "INTERFACE_VERSION: c_int")
        .parse()
        .unwrap();
    assert_eq!(save_relay::ffi::save_relay_interface_version(), expected);
    assert_eq!(expected, 1);
}

/// The game-files part of the interface is version 7 (#882) in the Rust constant, the header,
/// the Kotlin, Java and Swift wrappers, and the library call. The whole-interface version is unchanged.
#[cfg(feature = "ffi")]
#[test]
fn the_game_files_version_is_seven_everywhere() {
    let version = number_after(&read("src/ffi.rs"), "GAME_FILES_ABI_VERSION: c_int");
    assert_eq!(version, "7");
    assert_eq!(save_relay::ffi::save_relay_game_files_version(), 7);
    assert_eq!(
        number_after(
            &read("bindings/android/src/main/kotlin/org/saverelay/SaveRelay.kt"),
            "const val GAME_FILES_VERSION"
        ),
        version
    );
    assert_eq!(
        number_after(
            &read("bindings/android-java/src/main/java/org/saverelay/SaveRelay.java"),
            "public static final int GAME_FILES_VERSION"
        ),
        version
    );
    assert_eq!(
        number_after(
            &read("bindings/ios/SaveRelay.swift"),
            "static let gameFilesVersion: Int32"
        ),
        version
    );
    assert!(
        read("include/save_relay.h").contains("The version of the game-files interface above: 7.")
    );
}
