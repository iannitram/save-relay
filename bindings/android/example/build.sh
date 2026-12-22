#!/usr/bin/env bash
# The debug Android harness APK (#484): a test-only app that runs save-relay checks on a device.
# It is never shipped in a release. It needs no Gradle: kotlinc to a jar, d8 to classes.dex,
# aapt2 to a base APK, zip for the native library, zipalign, and a throwaway debug key from
# keytool, signed and verified by apksigner.
#
# Inputs (environment):
#   AAR          the .aar `scripts/android-aar.sh build` wrote (classes.jar and the .so come from it)
#   ANDROID_JAR  the SDK platform's android.jar to compile and link against (android-35)
#   BUILD_TOOLS  the SDK's build-tools/<ver> folder (aapt2, d8, zipalign, apksigner)
#   KOTLINC      the Kotlin compiler
#   OUT_DIR      where save-relay-check.apk goes (default: build/example)
#   JAVA_HOME    a JDK 17, for keytool (optional: keytool from PATH otherwise)
#
# The debug key is made in a scratch folder and never committed: it is a debug key for a debug app.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"

die() { echo "error: $*" >&2; exit 1; }
step() { echo "+ $*" >&2; }

aar="${AAR:?AAR is not set: the .aar from scripts/android-aar.sh build}"
android_jar="${ANDROID_JAR:?ANDROID_JAR is not set: the SDK platform android.jar}"
build_tools="${BUILD_TOOLS:?BUILD_TOOLS is not set: the SDK build-tools/<ver> folder}"
kotlinc="${KOTLINC:?KOTLINC is not set: the Kotlin compiler}"
out="${OUT_DIR:-build/example}"

[ -f "$aar" ] || die "no .aar at $aar"
[ -f "$android_jar" ] || die "no android.jar at $android_jar"
[ -d "$build_tools" ] || die "no build-tools folder at $build_tools"
[ -x "$kotlinc" ] || die "no kotlinc at $kotlinc"

aapt2="$build_tools/aapt2"
d8="$build_tools/d8"
zipalign="$build_tools/zipalign"
apksigner="$build_tools/apksigner"
for tool in "$aapt2" "$d8" "$zipalign" "$apksigner"; do
  [ -x "$tool" ] || die "no build tool at $tool"
done

if [ -n "${JAVA_HOME:-}" ]; then
  keytool="$JAVA_HOME/bin/keytool"
  [ -x "$keytool" ] || die "no keytool at $keytool (point JAVA_HOME at a JDK 17)"
else
  keytool="$(command -v keytool || true)"
  [ -n "$keytool" ] || die "no keytool on PATH (set JAVA_HOME to a JDK 17)"
fi

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

step "unzip $aar"
unzip -q "$aar" -d "$scratch/aar"
classes_jar="$scratch/aar/classes.jar"
native_lib="$scratch/aar/jni/arm64-v8a/libsave_relay.so"
[ -f "$classes_jar" ] || die "the .aar at $aar has no classes.jar"
[ -f "$native_lib" ] || die "the .aar at $aar has no jni/arm64-v8a/libsave_relay.so"

step "kotlinc the harness against classes.jar and android.jar"
"$kotlinc" -no-jdk -no-reflect -jvm-target 1.8 -include-runtime \
  -classpath "$android_jar:$classes_jar" \
  -d "$scratch/harness.jar" \
  "$here/src/org/saverelay/example/CheckActivity.kt" \
  "$here/src/org/saverelay/example/CleartextTestHost.kt" \
  "$here/src/org/saverelay/example/SignInReturn.kt"

step "d8 harness.jar and classes.jar to classes.dex"
mkdir -p "$scratch/dex"
"$d8" --release --min-api 29 --lib "$android_jar" \
  --output "$scratch/dex" "$scratch/harness.jar" "$classes_jar"
[ -f "$scratch/dex/classes.dex" ] || die "d8 wrote no classes.dex"

# No resources: aapt2 links a manifest-only APK. If a build-tools version insists on a res
# folder, compile an empty one to res.zip and add it here (and --auto-add-overlay).
step "aapt2 link the manifest"
"$aapt2" link -o "$scratch/base.apk" --manifest "$here/AndroidManifest.xml" -I "$android_jar"

step "add classes.dex and the native library to the apk"
(cd "$scratch/dex" && zip -q "$scratch/base.apk" classes.dex)
mkdir -p "$scratch/lib/arm64-v8a"
cp "$native_lib" "$scratch/lib/arm64-v8a/libsave_relay.so"
# Store the .so uncompressed so zipalign can align it to 16 KB pages for Android 15 devices.
(cd "$scratch" && zip -q -0 "$scratch/base.apk" lib/arm64-v8a/libsave_relay.so)

step "zipalign (16 KB pages for the .so)"
"$zipalign" -f -P 16 4 "$scratch/base.apk" "$scratch/aligned.apk"

step "make a throwaway debug key"
key_pass="save-relay-debug" # a debug key for a debug app; not a secret
key_alias="save-relay-debug"
"$keytool" -genkeypair -keystore "$scratch/debug.p12" -storetype PKCS12 \
  -storepass "$key_pass" -keypass "$key_pass" -alias "$key_alias" \
  -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=save-relay debug"

step "sign with apksigner"
mkdir -p "$out"
"$apksigner" sign --ks "$scratch/debug.p12" --ks-key-alias "$key_alias" \
  --ks-pass "pass:$key_pass" --key-pass "pass:$key_pass" \
  --out "$out/save-relay-check.apk" "$scratch/aligned.apk"

step "verify the signature"
"$apksigner" verify --verbose "$out/save-relay-check.apk"

echo "wrote $out/save-relay-check.apk"
