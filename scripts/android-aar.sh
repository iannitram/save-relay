#!/usr/bin/env bash
# The Android release asset (#375, M20): `save-relay-<version>-aarch64-linux-android.aar`.
#
#   scripts/android-aar.sh build        builds the library and the wrapper, writes the .aar
#   scripts/android-aar.sh check AAR    checks an .aar: its entries, the .so, and a caller
#                                       compiled against the unpacked classes.jar
#
# The release workflow runs both (`android` job in .github/workflows/release.yml); they run the
# same way on a Linux machine with the NDK, an SDK platform and kotlinc.
#
# Inputs (environment):
#   VERSION           the asset's version (build only), as the release workflow's `prepare` job
#   ANDROID_NDK_HOME  the NDK root (the workflow pins 27.3.13750724)
#   ANDROID_JAR       the SDK platform's android.jar the Kotlin compiles against (android-35)
#   KOTLINC           the Kotlin compiler (default: kotlinc on PATH)
#   OUT_DIR           where the .aar goes (default: dist)
#   CARGO_TARGET_DIR  cargo's usual target directory (default: target)
#
# The .aar holds one shared library, jni/arm64-v8a/libsave_relay.so: the JNI file
# (bindings/android/src/main/cpp/save_relay_jni.c) linked with the static C interface
# (`--no-default-features --features ffi,hub`), named for SaveRelayLibrary.kt's default library name ("save_relay").
# The Kotlin standard library is not inside: the app depends on it, as every Kotlin app does.
set -euo pipefail

# Android 10. The floor of the phone ports that use save-relay (ACNH-Universal, Azahar); docs/android.md.
MIN_SDK=29
ABI=arm64-v8a
TARGET=aarch64-linux-android
LIB=save_relay
KOTLIN_SRC=bindings/android/src/main/kotlin/org/saverelay
JNI_SRC=bindings/android/src/main/cpp/save_relay_jni.c

die() { echo "error: $*" >&2; exit 1; }

# Temporary folders, removed on exit.
SCRATCH=()
cleanup() { if [ "${#SCRATCH[@]}" -gt 0 ]; then rm -rf "${SCRATCH[@]}"; fi; }
trap cleanup EXIT

cd "$(dirname "$0")/.."

ndk_bin() {
  local bin="${ANDROID_NDK_HOME:?ANDROID_NDK_HOME is not set}/toolchains/llvm/prebuilt/linux-x86_64/bin"
  [ -x "$bin/${TARGET}${MIN_SDK}-clang" ] || die "no ${TARGET}${MIN_SDK}-clang under $bin"
  echo "$bin"
}

need_jar() {
  [ -f "${ANDROID_JAR:?ANDROID_JAR is not set}" ] || die "no android.jar at $ANDROID_JAR"
}

kotlinc_bin() { echo "${KOTLINC:-kotlinc}"; }

build() {
  local version="${VERSION:?VERSION is not set}"
  local bin; bin="$(ndk_bin)"
  need_jar
  local kotlinc; kotlinc="$(kotlinc_bin)"
  local out="${OUT_DIR:-dist}"
  local target_dir="${CARGO_TARGET_DIR:-target}"
  mkdir -p "$out"
  out="$(cd "$out" && pwd)"
  local name="save-relay-${version}-${TARGET}.aar"

  # 1. The C interface as a static library, built by the NDK's clang for ring's C and the link.
  CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$bin/${TARGET}${MIN_SDK}-clang" \
  CC_aarch64_linux_android="$bin/${TARGET}${MIN_SDK}-clang" \
  AR_aarch64_linux_android="$bin/llvm-ar" \
    cargo build --locked --release --lib --target "$TARGET" --no-default-features --features ffi,hub
  local staticlib="$target_dir/$TARGET/release/lib${LIB}.a"
  [ -f "$staticlib" ] || die "cargo did not write $staticlib"

  local stage; stage="$(mktemp -d)"
  SCRATCH+=("$stage")
  mkdir -p "$stage/obj" "$stage/classes" "$stage/aar/jni/$ABI" \
    "$stage/aar/sources/kotlin/org/saverelay" "$stage/aar/sources/cpp" "$stage/aar/sources/include"

  # 2. The JNI file and the static library as one shared library. Only the JNI entry points are
  # exported (JNIEXPORT); the Rust symbols stay inside (--exclude-libs). 16 KB pages for
  # Android 15 devices that use them; --no-undefined so a missing symbol fails here, not on a phone.
  "$bin/${TARGET}${MIN_SDK}-clang" -c -fPIC -O2 -I include "$JNI_SRC" -o "$stage/obj/save_relay_jni.o"
  "$bin/${TARGET}${MIN_SDK}-clang" -shared -o "$stage/aar/jni/$ABI/lib${LIB}.so" \
    "$stage/obj/save_relay_jni.o" "$staticlib" \
    -Wl,-soname,"lib${LIB}.so" -Wl,--no-undefined -Wl,--gc-sections -Wl,--exclude-libs,ALL \
    -Wl,-z,max-page-size=16384 -Wl,-z,noexecstack \
    -llog -ldl -lm
  "$bin/llvm-strip" --strip-unneeded "$stage/aar/jni/$ABI/lib${LIB}.so"

  # 3. The Kotlin wrapper against the platform's android.jar, without the JDK. A module name of
  # its own, so its META-INF/*.kotlin_module never clashes with an app's `main` module.
  "$kotlinc" -no-jdk -no-reflect -jvm-target 1.8 -module-name save-relay \
    -classpath "$ANDROID_JAR" -d "$stage/classes" "$KOTLIN_SRC"/*.kt
  (cd "$stage/classes" && zip -q -r -X "$stage/aar/classes.jar" .)

  # 4. The rest of the archive: the manifest (INTERNET: the hosts reach the services and the
  # loopback sign-in opens a ServerSocket), an empty R.txt (no resources), the licences and the
  # sources the binary parts are built from, so an app can read them.
  cat > "$stage/aar/AndroidManifest.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="org.saverelay">
    <uses-sdk android:minSdkVersion="${MIN_SDK}" />
    <uses-permission android:name="android.permission.INTERNET" />
    <uses-permission android:name="android.permission.CHANGE_WIFI_MULTICAST_STATE" />
</manifest>
EOF
  : > "$stage/aar/R.txt"
  cp LICENSE NOTICE "$stage/aar/"
  cp "$KOTLIN_SRC"/*.kt "$stage/aar/sources/kotlin/org/saverelay/"
  cp "$JNI_SRC" "$stage/aar/sources/cpp/"
  cp include/save_relay.h "$stage/aar/sources/include/"

  rm -f "$out/$name"
  (cd "$stage/aar" && zip -q -r -X "$out/$name" AndroidManifest.xml classes.jar R.txt jni LICENSE NOTICE sources)
  unzip -l "$out/$name"
  echo "wrote $out/$name"
}

check() {
  local aar="${1:?usage: android-aar.sh check AAR}"
  [ -f "$aar" ] || die "no file $aar"
  local bin; bin="$(ndk_bin)"
  need_jar
  local kotlinc; kotlinc="$(kotlinc_bin)"
  local dir; dir="$(mktemp -d)"
  SCRATCH+=("$dir")
  unzip -q "$aar" -d "$dir"

  local so="jni/$ABI/lib${LIB}.so"
  local f
  for f in AndroidManifest.xml classes.jar R.txt "$so" LICENSE NOTICE \
           sources/kotlin/org/saverelay/SaveRelay.kt sources/kotlin/org/saverelay/SaveRelayLibrary.kt \
           sources/kotlin/org/saverelay/SaveRelayHost.kt \
           sources/kotlin/org/saverelay/HubMulticastLock.kt \
           sources/kotlin/org/saverelay/HttpUrlConnectionHost.kt sources/kotlin/org/saverelay/LoopbackSignIn.kt \
           sources/cpp/save_relay_jni.c sources/include/save_relay.h; do
    [ -f "$dir/$f" ] || die "the .aar lacks $f"
  done
  [ "$(find "$dir/jni" -name '*.so' | wc -l)" -eq 1 ] || die "the .aar must hold exactly one .so"
  grep -q 'package="org.saverelay"' "$dir/AndroidManifest.xml" || die "the manifest's package is not org.saverelay"
  grep -q "android:minSdkVersion=\"${MIN_SDK}\"" "$dir/AndroidManifest.xml" || die "the manifest's minSdkVersion is not ${MIN_SDK}"
  grep -q 'android.permission.CHANGE_WIFI_MULTICAST_STATE' "$dir/AndroidManifest.xml" || die "the manifest lacks CHANGE_WIFI_MULTICAST_STATE"

  # The name the wrapper loads by default is the file's name.
  local loaded
  loaded="$(sed -n 's/.*const val DEFAULT_NAME = "\([^"]*\)".*/\1/p' "$dir/sources/kotlin/org/saverelay/SaveRelayLibrary.kt")"
  [ "$loaded" = "$LIB" ] || die "SaveRelayLibrary.kt defaults to \"$loaded\", the .aar carries lib${LIB}.so"
  unzip -l "$dir/classes.jar" | grep -q 'org/saverelay/SaveRelay.class' || die "classes.jar lacks org/saverelay/SaveRelay.class"
  if unzip -l "$dir/classes.jar" | grep -q ' kotlin/'; then die "classes.jar carries the Kotlin standard library"; fi

  # The .so: 64-bit AArch64, its own soname, 16 KB aligned, and a JNI entry for every external fun.
  local header dynamic symbols
  header="$("$bin/llvm-readelf" -h "$dir/$so")"
  echo "$header" | grep -E 'Class:|Machine:|Type:'
  echo "$header" | grep -q 'Class:.*ELF64' || die "the .so is not ELF64"
  echo "$header" | grep -q 'Machine:.*AArch64' || die "the .so is not AArch64"
  dynamic="$("$bin/llvm-readelf" -d "$dir/$so")"
  echo "$dynamic" | grep -E 'NEEDED|SONAME'
  echo "$dynamic" | grep -q "Library soname: \[lib${LIB}.so\]" || die "the .so's soname is not lib${LIB}.so"
  if "$bin/llvm-readelf" -lW "$dir/$so" | awk '$1 == "LOAD" && $NF != "0x4000" { bad = 1 } END { exit !bad }'; then
    die "a LOAD segment of the .so is not 16 KB aligned"
  fi
  symbols="$("$bin/llvm-readelf" --dyn-syms -W "$dir/$so" | awk '$5 == "GLOBAL" && $7 != "UND" { print $8 }')"
  echo "$symbols" | grep -qx JNI_OnLoad || die "the .so does not export JNI_OnLoad"
  local fun missing=0 count=0
  while IFS= read -r fun; do
    count=$((count + 1))
    if ! echo "$symbols" | grep -qx "Java_org_saverelay_SaveRelay_${fun}"; then
      echo "missing: Java_org_saverelay_SaveRelay_${fun}" >&2
      missing=1
    fi
  done < <(sed -n 's/.*external fun \([A-Za-z0-9_]*\)(.*/\1/p' "$dir/sources/kotlin/org/saverelay/SaveRelay.kt")
  [ "$count" -gt 0 ] || die "found no external fun in SaveRelay.kt"
  [ "$missing" -eq 0 ] || die "the .so lacks JNI entries for SaveRelay.kt"
  echo "exports JNI_OnLoad and all $count Java_org_saverelay_SaveRelay_* entries"
  if echo "$symbols" | grep -q '^save_relay_'; then die "the .so exports the C interface's symbols"; fi

  # A caller compiled against the unpacked classes.jar alone (with android.jar), as an app would.
  mkdir -p "$dir/caller/src" "$dir/caller/out"
  cat > "$dir/caller/src/Caller.kt" <<'EOF'
package org.saverelay.check

import android.content.Context
import java.io.File
import org.saverelay.FileCredentialStore
import org.saverelay.HttpUrlConnectionHost
import org.saverelay.LoopbackSignIn
import org.saverelay.SaveRelay
import org.saverelay.SaveRelayHost
import org.saverelay.hubDiscover
import org.saverelay.hubPull

fun connect(files: File): String {
    val host: SaveRelayHost = HttpUrlConnectionHost(FileCredentialStore(File(files, "save-relay-credentials")))
    SaveRelay(files.path, "$files/relay-data", "$files/relay-config", null, host).use { relay ->
        val signIn = LoopbackSignIn(relay, "intent://signed-in#Intent;scheme=check;end", LoopbackSignIn.Words(appName = "Check"))
        signIn.setForeground(true)
        val gen = signIn.start("dropbox", device = "Android") { _ -> }
        signIn.cancel(gen)
        return relay.pull(null, null) + relay.status(null, null) + relay.gameFilesVersion() + SaveRelay.GAME_FILES_VERSION +
            relay.hubVersion() + SaveRelay.HUB_VERSION + relay.hubPaired("check-game") + relay.hubProgress() + relay.hubCancel()
    }
}

fun discoverOnPhone(context: Context, relay: SaveRelay, files: File): String =
    relay.hubDiscover(context, "check-game", 1500) +
        relay.hubPull(context, "check-game", null, "$files/dest", "$files/state")
EOF
  "$kotlinc" -no-jdk -no-reflect -jvm-target 1.8 \
    -classpath "$ANDROID_JAR:$dir/classes.jar" -d "$dir/caller/out" "$dir/caller/src/Caller.kt"
  [ -f "$dir/caller/out/org/saverelay/check/CallerKt.class" ] || die "the caller did not compile"
  echo "a caller compiles against the unpacked classes.jar"
  echo "ok: $aar"
}

case "${1:-}" in
  build) build ;;
  check) shift; check "$@" ;;
  *) die "usage: android-aar.sh build | check AAR" ;;
esac
