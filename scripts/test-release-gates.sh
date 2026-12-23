#!/usr/bin/env bash
# Tests for the release gate scripts (#374): plain bash, no GitHub, no Mac needed.
#
# Usage: scripts/test-release-gates.sh   (from the repo root; check.yml runs it on Linux)
#
# Needs bash, jq, zip, unzip, od and sed. Every case builds its own files in a temporary folder
# (mktemp, so $TMPDIR) and removes them at the end.
#   - release-version-check.sh against copies of the three version files, edited per case;
#   - release-github-check.sh against a stub `gh` that answers with canned API JSON and runs the
#     script's own --jq filter through jq;
#   - release-mac-check.sh with --codesign-output and the files in tests/fixtures/release/:
#     codesign-adhoc.txt and codesign-unsigned.txt are recorded on an Apple silicon Mac from a
#     local release build (ad-hoc linker signature; then `codesign --remove-signature`), with the
#     path replaced; codesign-developer-id.txt is written by hand in codesign's format with a
#     made-up name and team id, because no Developer ID signature exists for this repo yet
#     (#287): replace it with a recorded one when there is. The binaries are stub Mach-O headers.
#     With RELEASE_TEST_MAC_BINARY set to a real arm64 build, on a Mac, codesign is run for real.
#   - release-assets-check.sh against a stub set of release assets;
#   - release-secret-guard.sh and release-notes.sh.
# Prints one line per case and exits 1 if any case fails.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
fixtures="$repo/tests/fixtures/release"
tmpdir="${TMPDIR:-/tmp}"
work="$(mktemp -d "${tmpdir%/}/release-gates.XXXXXX")"
trap 'rm -rf "$work"' EXIT

passed=0
failed=0

# expect <exit code> <text the output must hold, or ""> <description> <command>...
expect() {
  local want="$1" needle="$2" what="$3" out code line
  shift 3
  if out="$("$@" 2>&1)"; then code=0; else code=$?; fi
  if [ "$code" -eq "$want" ] && { [ -z "$needle" ] || grep -qF -- "$needle" <<<"$out"; }; then
    passed=$((passed + 1))
    echo "ok   $what"
  else
    failed=$((failed + 1))
    echo "FAIL $what (exit $code, wanted $want${needle:+, output holding \"$needle\"})"
    while IFS= read -r line; do printf '     | %s\n' "$line"; done <<<"$out"
  fi
}

# --- release-version-check.sh ---------------------------------------------------------------

version_root() {
  local dir="$work/version-$1" v="$2"
  mkdir -p "$dir/panel" "$dir/decky"
  sed "s/^version = \".*\"$/version = \"$v\"/" "$repo/Cargo.toml" >"$dir/Cargo.toml"
  for p in panel decky; do
    sed "s/^  \"version\": *\"[^\"]*\"/  \"version\": \"$v\"/" "$repo/$p/package.json" >"$dir/$p/package.json"
  done
  echo "$dir"
}

check_version="$here/release-version-check.sh"
root="$(version_root same 2.3.4-rc.1)"
expect 0 "matches all three" "version: tag equals all three files" bash "$check_version" v2.3.4-rc.1 "$root"
expect 1 "but the tag v2.3.4 needs 2.3.4" "version: final tag on rc files fails" bash "$check_version" v2.3.4 "$root"
expect 1 "is not v<major>" "version: malformed tag fails" bash "$check_version" 2.3.4-rc.1 "$root"
expect 1 "is not v<major>" "version: tag with a shell character fails" bash "$check_version" 'v2.3.4;x' "$root"
for file in Cargo.toml panel/package.json decky/package.json; do
  root="$(version_root "${file//\//-}" 2.3.4)"
  case "$file" in
    Cargo.toml) sed -i.bak 's/^version = "2.3.4"$/version = "2.3.5"/' "$root/$file" ;;
    *) sed -i.bak 's/^  "version": "2.3.4"/  "version": "2.3.5"/' "$root/$file" ;;
  esac
  expect 1 "$file is version 2.3.5" "version: mismatch in $file fails" bash "$check_version" v2.3.4 "$root"
done
expect 0 "" "version: this repo's three files agree" bash "$check_version" \
  "v$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)" "$repo"

# --- release-github-check.sh ----------------------------------------------------------------

cat >"$work/gh" <<'STUB'
#!/usr/bin/env bash
# A stub of `gh api <path> --jq <filter>`: canned JSON per path, then the caller's filter.
set -euo pipefail
[ "$1" = "api" ] || { echo "stub gh: only api" >&2; exit 2; }
path="$2"
filter="."
if [ "${3:-}" = "--jq" ]; then filter="$4"; fi
case "$path" in
  */compare/*)
    [ "${STUB_COMPARE:-identical}" = "404" ] && { echo "gh: Not Found (HTTP 404)" >&2; exit 1; }
    json="{\"status\":\"${STUB_COMPARE:-identical}\"}" ;;
  */actions/workflows/*/runs\?*)
    json="{\"total_count\":${STUB_GREEN:-1},\"workflow_runs\":[]}" ;;
  */deployment-branch-policies)
    case "${STUB_ENV:-tagonly}" in
      branch) json='{"total_count":2,"branch_policies":[{"name":"v*","type":"tag"},{"name":"main","type":"branch"}]}' ;;
      nopolicy) json='{"total_count":0,"branch_policies":[]}' ;;
      *) json='{"total_count":1,"branch_policies":[{"name":"v*","type":"tag"}]}' ;;
    esac ;;
  */environments/*)
    reviewers='[{"type":"required_reviewers","reviewers":[]}]'
    [ "${STUB_REVIEWERS:-1}" = "0" ] && reviewers='[]'
    case "${STUB_ENV:-tagonly}" in
      missing) echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
      open) json="{\"name\":\"release\",\"deployment_branch_policy\":null,\"protection_rules\":$reviewers}" ;;
      *) json="{\"name\":\"release\",\"deployment_branch_policy\":{\"protected_branches\":false,\"custom_branch_policies\":true},\"protection_rules\":$reviewers}" ;;
    esac ;;
  *) echo "stub gh: unexpected path $path" >&2; exit 2 ;;
esac
jq -r "$filter" <<<"$json"
STUB
chmod +x "$work/gh"

github() {
  env GH="$work/gh" "$@" bash "$here/release-github-check.sh" example/save-relay 0123456789abcdef0123456789abcdef01234567
}
expect 0 "deploys only from tags" "github: on main, green, tag-only environment passes" github
expect 0 "is on main (behind)" "github: an older commit of main passes" github STUB_COMPARE=behind
expect 0 "no required reviewer" "github: no reviewer is reported, not required" github STUB_REVIEWERS=0
expect 1 "is not on main" "github: a commit ahead of main fails" github STUB_COMPARE=ahead
expect 1 "is not on main" "github: a diverged commit fails" github STUB_COMPARE=diverged
expect 1 "could not compare" "github: an unknown commit fails" github STUB_COMPARE=404
expect 1 "no successful check.yml run" "github: a commit without a green check fails" github STUB_GREEN=0
expect 1 "could not be read" "github: a missing environment fails" github STUB_ENV=missing
expect 1 "does not restrict deployments" "github: an environment open to all branches fails" github STUB_ENV=open
expect 1 "lets branches deploy" "github: an environment that lets a branch deploy fails" github STUB_ENV=branch
expect 1 "has no deployment rule" "github: an environment with no rule fails" github STUB_ENV=nopolicy
expect 2 "not a commit sha" "github: a malformed sha is a usage error" \
  env GH="$work/gh" bash "$here/release-github-check.sh" example/save-relay 'main;x'

# --- release-mac-check.sh -------------------------------------------------------------------

# Stub executables: the first bytes are what the checks read.
printf '\317\372\355\376\014\000\000\001rest-of-an-arm64-binary' >"$work/arm64"
printf '\317\372\355\376\007\000\000\001rest-of-an-x86_64-binary' >"$work/x86_64"
printf '\312\376\272\276\000\000\000\002rest-of-a-universal-binary' >"$work/universal"
printf '\177ELF\002\001\001\000' >"$work/elf"
chmod +x "$work/arm64" "$work/x86_64" "$work/universal"
sed 's/flags=0x10000(runtime)/flags=0x0(none)/' "$fixtures/codesign-developer-id.txt" >"$work/devid-no-runtime.txt"
grep -v '^Timestamp=' "$fixtures/codesign-developer-id.txt" >"$work/devid-no-timestamp.txt"

mac() {
  bash "$here/release-mac-check.sh" "$work/$1" "$2" --codesign-output "$3"
}
expect 1 "but the Mac binary is adhoc" "mac: final version, ad-hoc signed, fails" mac arm64 1.0.0 "$fixtures/codesign-adhoc.txt"
expect 1 "but the Mac binary is unsigned" "mac: final version, unsigned, fails" mac arm64 1.0.0 "$fixtures/codesign-unsigned.txt"
expect 0 "pre-release" "mac: rc version, ad-hoc signed, passes" mac arm64 1.0.0-rc.3 "$fixtures/codesign-adhoc.txt"
expect 0 "pre-release" "mac: rc version, unsigned, passes" mac arm64 1.0.0-rc.3 "$fixtures/codesign-unsigned.txt"
expect 0 "pre-release" "mac: dry-run version, ad-hoc signed, passes" mac arm64 1.0.0-rc.3-dev.abc1234 "$fixtures/codesign-adhoc.txt"
expect 0 "signature developer-id, hardened runtime yes, secure timestamp yes" \
  "mac: final version, Developer ID signed (sample), passes" mac arm64 1.0.0 "$fixtures/codesign-developer-id.txt"
expect 0 "signature developer-id" "mac: rc version, Developer ID signed (sample), passes" \
  mac arm64 1.0.0-rc.4 "$fixtures/codesign-developer-id.txt"
expect 1 "lacks the hardened runtime" "mac: final version, Developer ID without runtime, fails" \
  mac arm64 1.0.0 "$work/devid-no-runtime.txt"
expect 1 "no secure timestamp" "mac: final version, Developer ID without timestamp, fails" \
  mac arm64 1.0.0 "$work/devid-no-timestamp.txt"
expect 1 "is x86_64" "mac: an Intel binary fails, even for an rc" mac x86_64 1.0.0-rc.3 "$fixtures/codesign-developer-id.txt"
expect 1 "is a universal binary" "mac: a universal binary fails, even for an rc" mac universal 1.0.0-rc.3 "$fixtures/codesign-developer-id.txt"
expect 1 "not an arm64 Mach-O" "mac: a Linux binary fails" mac elf 1.0.0-rc.3 "$fixtures/codesign-adhoc.txt"

if [ -n "${RELEASE_TEST_MAC_BINARY:-}" ] && [ "$(uname -s)" = "Darwin" ]; then
  # A real build from this Mac (ad-hoc linker signature): codesign runs for real.
  expect 1 "but the Mac binary is adhoc" "mac (live codesign): final version, local build, fails" \
    bash "$here/release-mac-check.sh" "$RELEASE_TEST_MAC_BINARY" 1.0.0
  expect 0 "pre-release" "mac (live codesign): rc version, local build, passes" \
    bash "$here/release-mac-check.sh" "$RELEASE_TEST_MAC_BINARY" 1.0.0-rc.3
  cp "$RELEASE_TEST_MAC_BINARY" "$work/live-unsigned"
  codesign --remove-signature "$work/live-unsigned"
  expect 1 "but the Mac binary is unsigned" "mac (live codesign): final version, signature removed, fails" \
    bash "$here/release-mac-check.sh" "$work/live-unsigned" 1.0.0
fi

# --- release-assets-check.sh ----------------------------------------------------------------

v=2.3.4
# make_dist <dir>: a full, good set of assets for version $v.
make_dist() {
  local dist="$1" stage
  stage="$(mktemp -d "$work/stage.XXXXXX")"
  mkdir -p "$dist"
  { printf '\177ELF\002\001\001\000'; cat "$repo/LICENSE" "$repo/NOTICE"; } >"$dist/save-relay-$v-x86_64-unknown-linux-musl"
  # The Windows checkout may turn LF into CRLF before include_str! reads the files.
  { printf 'MZ'; cat "$repo/LICENSE" "$repo/NOTICE" | sed 's/$/\r/'; } >"$dist/save-relay-$v-x86_64-pc-windows-msvc.exe"

  mkdir -p "$stage/mac/save-relay-$v-aarch64-apple-darwin"
  cp "$work/arm64" "$stage/mac/save-relay-$v-aarch64-apple-darwin/save-relay"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/mac/save-relay-$v-aarch64-apple-darwin/"
  (cd "$stage/mac" && zip -q -r -X "$dist/save-relay-$v-aarch64-apple-darwin.zip" "save-relay-$v-aarch64-apple-darwin")

  mkdir -p "$stage/ios/lib" "$stage/ios/include"
  echo "!<arch>" >"$stage/ios/lib/libsave_relay.a"
  echo "/* header */" >"$stage/ios/include/save_relay.h"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/ios/"
  (cd "$stage/ios" && zip -q -r -X "$dist/save-relay-$v-aarch64-apple-ios.zip" lib include LICENSE NOTICE)

  mkdir -p "$stage/aar/jni/arm64-v8a"
  echo '<manifest/>' >"$stage/aar/AndroidManifest.xml"
  cp "$work/elf" "$stage/aar/jni/arm64-v8a/libsave_relay.so"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/aar/"
  (cd "$stage/aar" && zip -q -r -X "$dist/save-relay-$v-aarch64-linux-android.aar" AndroidManifest.xml jni LICENSE NOTICE)

  mkdir -p "$stage/java/jni/arm64-v8a" "$stage/java/sources/java/org/saverelay"
  echo '<manifest/>' >"$stage/java/AndroidManifest.xml"
  echo 'classes' >"$stage/java/classes.jar"
  cp "$work/elf" "$stage/java/jni/arm64-v8a/libsave_relay.so"
  echo 'package org.saverelay;' >"$stage/java/sources/java/org/saverelay/SaveRelay.java"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/java/"
  (cd "$stage/java" && zip -q -r -X "$dist/save-relay-$v-aarch64-linux-android-java.aar" .)

  mkdir -p "$stage/decky/save-relay/bin"
  cp "$work/elf" "$stage/decky/save-relay/bin/save-relay"
  chmod +x "$stage/decky/save-relay/bin/save-relay"
  echo '{}' >"$stage/decky/save-relay/plugin.json"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/decky/save-relay/"
  (cd "$stage/decky" && zip -q -r -X "$dist/save-relay-decky-$v.zip" save-relay)

  mkdir -p "$stage/panel"
  echo '<!doctype html>' >"$stage/panel/index.html"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/panel/"
  (cd "$stage/panel" && zip -q -X "$dist/save-relay-panel-$v.zip" index.html LICENSE NOTICE)

  mkdir -p "$stage/3ds/save-relay-3ds"
  printf '3DSX\000\000\000\000' >"$stage/3ds/save-relay-3ds/save-relay.3dsx"
  cp "$repo/LICENSE" "$repo/NOTICE" "$stage/3ds/save-relay-3ds/"
  (cd "$stage/3ds" && zip -q -r -X "$dist/save-relay-3ds-$v.zip" save-relay-3ds)
  echo "sums" >"$dist/SHA256SUMS"
}

assets() {
  bash "$here/release-assets-check.sh" "$1" "$v" "$repo"
}

# rezip <zip> <command...>: unpack, run the command inside, pack again (keeps modes).
rezip() {
  local zip="$1" dir
  shift
  dir="$(mktemp -d "$work/rezip.XXXXXX")"
  (cd "$dir" && unzip -q "$zip" && "$@" && rm "$zip" && zip -q -r -X "$zip" .)
}

dist="$work/dist-good"; make_dist "$dist"
expect 0 "every asset carries LICENSE and NOTICE" "assets: a good set passes" assets "$dist"

dist="$work/dist-missing"; make_dist "$dist"; rm "$dist/save-relay-panel-$v.zip"
expect 1 "missing asset save-relay-panel-$v.zip" "assets: a missing asset fails" assets "$dist"

dist="$work/dist-unknown"; make_dist "$dist"; echo x >"$dist/setup.msi"
expect 1 "setup.msi is not a known release asset" "assets: an unknown file (an installer) fails" assets "$dist"

dist="$work/dist-nolicence-bin"; make_dist "$dist"
printf '\177ELF\002\001\001\000' >"$dist/save-relay-$v-x86_64-unknown-linux-musl"
expect 1 "lacks the line: MIT License" "assets: a Linux binary without the licence fails" assets "$dist"

dist="$work/dist-notice-exe"; make_dist "$dist"
{ printf 'MZ'; cat "$repo/LICENSE"; } >"$dist/save-relay-$v-x86_64-pc-windows-msvc.exe"
expect 1 "save-relay-$v-x86_64-pc-windows-msvc.exe lacks" "assets: a Windows binary without the notice fails" assets "$dist"

dist="$work/dist-notice-zip"; make_dist "$dist"
rezip "$dist/save-relay-panel-$v.zip" rm NOTICE
expect 1 "has no NOTICE" "assets: a zip without NOTICE fails" assets "$dist"

dist="$work/dist-ios-licence"; make_dist "$dist"
rezip "$dist/save-relay-$v-aarch64-apple-ios.zip" rm LICENSE
expect 1 "save-relay-$v-aarch64-apple-ios.zip has no LICENSE" "assets: the iOS zip without LICENSE fails" assets "$dist"

dist="$work/dist-mac-mode"; make_dist "$dist"
rezip "$dist/save-relay-$v-aarch64-apple-darwin.zip" chmod -x "save-relay-$v-aarch64-apple-darwin/save-relay"
expect 1 "lost its executable bit" "assets: a Mac binary without the executable bit fails" assets "$dist"

dist="$work/dist-mac-universal"; make_dist "$dist"
rezip "$dist/save-relay-$v-aarch64-apple-darwin.zip" cp "$work/universal" "save-relay-$v-aarch64-apple-darwin/save-relay"
expect 1 "is universal" "assets: a universal Mac binary fails" assets "$dist"

dist="$work/dist-mac-library"; make_dist "$dist"
rezip "$dist/save-relay-$v-aarch64-apple-darwin.zip" cp "$work/arm64" "save-relay-$v-aarch64-apple-darwin/libsave_relay.dylib"
expect 1 "save-relay, LICENSE and NOTICE only" "assets: a Mac zip with a library fails" assets "$dist"

dist="$work/dist-mac-intel"; make_dist "$dist"; cp "$work/x86_64" "$dist/save-relay-$v-x86_64-apple-darwin"
expect 1 "the only Mac asset is" "assets: an Intel Mac asset fails" assets "$dist"

dist="$work/dist-mac-bare"; make_dist "$dist"
rm "$dist/save-relay-$v-aarch64-apple-darwin.zip"; cp "$work/arm64" "$dist/save-relay-$v-aarch64-apple-darwin"
expect 1 "missing asset save-relay-$v-aarch64-apple-darwin.zip" "assets: an unpacked Mac binary fails" assets "$dist"

dist="$work/dist-mac-large"; make_dist "$dist"
{ printf '\317\372\355\376\014\000\000\001'; dd if=/dev/zero bs=1024 count=512 2>/dev/null; } >"$work/arm64-large"
chmod +x "$work/arm64-large"
rezip "$dist/save-relay-$v-aarch64-apple-darwin.zip" cp "$work/arm64-large" "save-relay-$v-aarch64-apple-darwin/save-relay"
expect 0 "save-relay-$v-aarch64-apple-darwin.zip checked" "assets: a large Mac binary passes without SIGPIPE" assets "$dist"

dist="$work/dist-decky-mode"; make_dist "$dist"
rezip "$dist/save-relay-decky-$v.zip" chmod -x save-relay/bin/save-relay
expect 1 "save-relay/bin/save-relay lost its executable bit" "assets: a Decky binary without the executable bit fails" assets "$dist"

dist="$work/dist-android"; make_dist "$dist"
expect 0 "save-relay-$v-aarch64-linux-android.aar checked" "assets: the Android .aar with LICENSE and NOTICE passes (#375)" assets "$dist"
rezip "$dist/save-relay-$v-aarch64-linux-android.aar" rm LICENSE
expect 1 "save-relay-$v-aarch64-linux-android.aar has no LICENSE" "assets: an Android .aar without LICENSE fails" assets "$dist"

dist="$work/dist-android-notice"; make_dist "$dist"
rezip "$dist/save-relay-$v-aarch64-linux-android.aar" rm NOTICE
expect 1 "save-relay-$v-aarch64-linux-android.aar has no NOTICE" "assets: an Android .aar without NOTICE fails" assets "$dist"

dist="$work/dist-android-missing"; make_dist "$dist"; rm "$dist/save-relay-$v-aarch64-linux-android.aar"
expect 1 "missing asset save-relay-$v-aarch64-linux-android.aar" "assets: a release without the Android .aar fails" assets "$dist"

java_aar="save-relay-$v-aarch64-linux-android-java.aar"
dist="$work/dist-java"; make_dist "$dist"
expect 0 "$java_aar checked" "assets: the Java .aar passes (#507)" assets "$dist"
rezip "$dist/$java_aar" rm LICENSE
expect 1 "$java_aar has no LICENSE" "assets: a Java .aar without LICENSE fails" assets "$dist"

dist="$work/dist-java-notice"; make_dist "$dist"
rezip "$dist/$java_aar" rm NOTICE
expect 1 "$java_aar has no NOTICE" "assets: a Java .aar without NOTICE fails" assets "$dist"

dist="$work/dist-java-missing"; make_dist "$dist"; rm "$dist/$java_aar"
expect 1 "missing asset $java_aar" "assets: a release without the Java .aar fails" assets "$dist"

for part in classes.jar jni/arm64-v8a/libsave_relay.so sources/java/org/saverelay/SaveRelay.java; do
  dist="$work/dist-java-${part##*/}"; make_dist "$dist"
  rezip "$dist/$java_aar" rm "$part"
  expect 1 "$java_aar lacks $part" "assets: a Java .aar without $part fails" assets "$dist"
done

dist="$work/dist-java-kotlin"; make_dist "$dist"
rezip "$dist/$java_aar" sh -c "mkdir -p sources/kotlin && echo x > sources/kotlin/SaveRelay.kt"
expect 1 "it is the Java .aar" "assets: a Java .aar with Kotlin sources fails" assets "$dist"

dist="$work/dist-java-swapped"; make_dist "$dist"
cp "$dist/$java_aar" "$dist/save-relay-$v-aarch64-linux-android.aar"
expect 1 "it is the Kotlin .aar" "assets: the Java .aar uploaded as the Kotlin one fails" assets "$dist"

dist="$work/dist-3ds-missing"; make_dist "$dist"; rm "$dist/save-relay-3ds-$v.zip"
expect 1 "missing asset save-relay-3ds-$v.zip" "assets: a release without the 3DS zip fails" assets "$dist"

dist="$work/dist-3ds-licence"; make_dist "$dist"
rezip "$dist/save-relay-3ds-$v.zip" rm save-relay-3ds/LICENSE
expect 1 "save-relay-3ds-$v.zip has no LICENSE" "assets: a 3DS zip without LICENSE fails" assets "$dist"

dist="$work/dist-3ds-magic"; make_dist "$dist"
rezip "$dist/save-relay-3ds-$v.zip" sh -c "printf 'MZ\000\000' > save-relay-3ds/save-relay.3dsx"
expect 1 "is not a 3DSX file" "assets: a 3DS zip whose app is not a 3DSX fails" assets "$dist"

dist="$work/dist-3ds-extra"; make_dist "$dist"
rezip "$dist/save-relay-3ds-$v.zip" sh -c "echo x > save-relay-3ds/extra.txt"
expect 1 "the 3DS asset is save-relay.3dsx, LICENSE and NOTICE only" "assets: a 3DS zip with an extra file fails" assets "$dist"

dist="$work/dist-3ds-good"; make_dist "$dist"
expect 0 "save-relay-3ds-$v.zip checked" "assets: a good 3DS zip passes" assets "$dist"

# --- release-secret-guard.sh ----------------------------------------------------------------

guard() {
  env -u SECRET_ONE -u SECRET_TWO "$@" bash "$here/release-secret-guard.sh" SECRET_ONE SECRET_TWO
}
expect 0 "this pull_request run sees no secret: SECRET_ONE SECRET_TWO" "secrets: a pull request with none passes and says so" \
  guard GITHUB_EVENT_NAME=pull_request
expect 0 "this workflow_dispatch run sees no secret" "secrets: a manual run with none passes and says so" \
  guard GITHUB_EVENT_NAME=workflow_dispatch
expect 1 "can see secret(s) it must not: SECRET_TWO" "secrets: a pull request that sees one fails" \
  guard GITHUB_EVENT_NAME=pull_request SECRET_TWO=not-a-real-secret
if out="$(guard GITHUB_EVENT_NAME=pull_request SECRET_TWO=not-a-real-secret 2>&1)"; then :; fi
if grep -q 'not-a-real-secret' <<<"$out"; then
  failed=$((failed + 1)); echo "FAIL secrets: the guard printed a value"
else
  passed=$((passed + 1)); echo "ok   secrets: the guard never prints a value"
fi
expect 0 "1 of 2 secret(s) set" "secrets: a tag run counts them" \
  guard GITHUB_EVENT_NAME=push GITHUB_REF_NAME=v2.3.4 SECRET_ONE=x
expect 1 "can see secret(s) it must not: SECRET_TWO" "secrets: a push to main that sees one fails" \
  guard GITHUB_EVENT_NAME=push GITHUB_REF_NAME=main SECRET_TWO=not-a-real-secret
expect 0 "this push run sees no secret" "secrets: a push to main with none passes and says so" \
  guard GITHUB_EVENT_NAME=push GITHUB_REF_NAME=main
if out="$(guard GITHUB_EVENT_NAME=push GITHUB_REF_NAME=main 2>&1)"; then :; fi
if grep -q 'release-secret-guard: tag run' <<<"$out"; then
  failed=$((failed + 1)); echo "FAIL secrets: a push to main is not called a tag run"
else
  passed=$((passed + 1)); echo "ok   secrets: a push to main is not called a tag run"
fi
expect 0 "this pull_request run sees no secret" "secrets: a pull request is still a dry run" \
  guard GITHUB_EVENT_NAME=pull_request
expect 2 "is not a variable name" "secrets: a bad name is a usage error" \
  env GITHUB_EVENT_NAME=pull_request bash "$here/release-secret-guard.sh" 'bad-name'

# --- check-hub-tests.sh ---------------------------------------------------------------------

expect 0 "every hub test file is run" "hub tests: this repo's files are all listed" \
  bash "$here/check-hub-tests.sh"

hub_dir="$work/hub-tests"
mkdir -p "$hub_dir"
cp "$repo"/tests/hub_*.rs "$hub_dir/"
cp "$repo"/tests/cli_hub*.rs "$hub_dir/" 2>/dev/null || true
echo 'fn a_planted_test() {}' >"$hub_dir/hub_zz.rs"
expect 1 "hub_zz" "hub tests: an unlisted file fails" \
  env TESTS_DIR="$hub_dir" bash "$here/check-hub-tests.sh"

# --- release-notes.sh -----------------------------------------------------------------------

notes="$(bash "$here/release-notes.sh" v2.3.4)"
for needle in "pin **\`v2.3.4\`**" 'save-relay-2.3.4-x86_64-pc-windows-msvc.exe' 'save-relay-2.3.4-aarch64-apple-darwin.zip' \
  'save-relay-2.3.4-x86_64-unknown-linux-musl' 'save-relay-decky-2.3.4.zip' 'Install Plugin from ZIP File' \
  'save-relay.exe version' './save-relay version' 'chmod +x save-relay' 'save-relay-2.3.4-aarch64-linux-android.aar' \
  'save-relay-2.3.4-aarch64-linux-android-java.aar' \
  'save-relay-3ds-2.3.4.zip' 'Homebrew Launcher'; do
  expect 0 "$needle" "notes: hold $needle" printf '%s\n' "$notes"
done
expect 2 "not a release tag" "notes: a malformed tag is refused" bash "$here/release-notes.sh" 'main'

echo
echo "release gates: $passed passed, $failed failed"
[ "$failed" -eq 0 ]
