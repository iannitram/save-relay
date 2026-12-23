#!/usr/bin/env bash
# Release gate (#374): every release asset carries the licence and the notice, and the Mac asset
# is the packed arm64 CLI only.
#
# Usage: scripts/release-assets-check.sh <dist-dir> <version> [repo-root]
#
# <dist-dir> holds the assets the release attaches (SHA256SUMS may be there too). Checks:
#   - the nine assets are all there: the Linux musl binary, the Windows .exe, the Mac zip, the
#     iOS library zip, the Android .aar (#375), the Android Java .aar (#507), the Decky plugin
#     zip, the panel zip and the 3DS console app zip (#667);
#   - the two bare binaries (Linux, Windows) hold every non-empty line of LICENSE and NOTICE
#     (src/main.rs embeds them) and start with the ELF or PE magic;
#   - every zip and both .aar files hold LICENSE and NOTICE at the root or in the one top folder;
#   - the Decky zip's save-relay/bin/save-relay keeps its executable bit;
#   - the Mac asset is save-relay-<version>-aarch64-apple-darwin.zip and nothing else for macOS
#     (no library, no Intel or universal build: Q5); it holds exactly save-relay, LICENSE and
#     NOTICE, and save-relay is a thin arm64 Mach-O that keeps its executable bit. The signature
#     is checked on a Mac by scripts/release-mac-check.sh; a zip keeps it byte for byte;
#   - the 3DS asset is save-relay-3ds-<version>.zip (#667); it holds save-relay-3ds/save-relay.3dsx,
#     save-relay-3ds/LICENSE and save-relay-3ds/NOTICE only, and save-relay.3dsx starts with 3DSX;
#   - the two Android assets are not swapped: the Java .aar holds classes.jar, the .so and
#     sources/java/org/saverelay/SaveRelay.java and no Kotlin sources; the Kotlin .aar holds no
#     Java sources.
# Exits 1 on any failure (all are printed), 2 on a usage error. Needs unzip and od.
# Tested by scripts/test-release-gates.sh.

set -euo pipefail

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
  echo "usage: $0 <dist-dir> <version> [repo-root]" >&2
  exit 2
fi
dist="$1"
version="$2"
root="${3:-.}"
[ -d "$dist" ] || { echo "usage: $0 <dist-dir> <version> [repo-root]" >&2; exit 2; }
for file in LICENSE NOTICE; do
  [ -f "$root/$file" ] || { echo "::error::$root/$file is missing"; exit 2; }
done

linux="save-relay-$version-x86_64-unknown-linux-musl"
windows="save-relay-$version-x86_64-pc-windows-msvc.exe"
mac="save-relay-$version-aarch64-apple-darwin.zip"
ios="save-relay-$version-aarch64-apple-ios.zip"
android="save-relay-$version-aarch64-linux-android.aar"
android_java="save-relay-$version-aarch64-linux-android-java.aar"
decky="save-relay-decky-$version.zip"
panel="save-relay-panel-$version.zip"
threeds="save-relay-3ds-$version.zip"

status=0
fail() {
  echo "::error::$*"
  status=1
}

magic() {
  od -An -tx1 -N"$2" "$1" | tr -d ' \n'
}

# Every non-empty line of LICENSE and NOTICE, without a trailing CR.
licence_lines="$(cat "$root/LICENSE" "$root/NOTICE" | tr -d '\r' | sed '/^[[:space:]]*$/d')"

check_embedded() {
  local file="$1" missing=0 line
  while IFS= read -r line; do
    if ! grep -F -a -q -- "$line" "$file"; then
      missing=$((missing + 1))
      if [ "$missing" -le 3 ]; then
        fail "$(basename "$file") lacks the line: $line"
      fi
    fi
  done <<<"$licence_lines"
  if [ "$missing" -eq 0 ]; then
    echo "release-assets-check: $(basename "$file") carries LICENSE and NOTICE"
  else
    fail "$(basename "$file") lacks $missing line(s) of LICENSE and NOTICE"
  fi
}

# `unzip -Z` (zipinfo) lines as "<mode> <path>"; file entries only, not folders.
zip_files() {
  unzip -Z "$1" | awk '/^-/ && NF >= 9 { print $1, $NF }'
}

check_licences_in_zip() {
  local zip="$1" listing="$2" name
  for name in LICENSE NOTICE; do
    if ! grep -Eq "^[^ ]+ ([^/]+/)?$name\$" <<<"$listing"; then
      fail "$(basename "$zip") has no $name at its root or in its top folder"
    fi
  done
}

executable() {
  # the owner's x bit of a zipinfo mode such as -rwxr-xr-x
  [ "${1:3:1}" = "x" ] || [ "${1:3:1}" = "s" ]
}

for required in "$linux" "$windows" "$mac" "$ios" "$android" "$android_java" "$decky" "$panel" "$threeds"; do
  [ -f "$dist/$required" ] || fail "missing asset $required"
done

shopt -s nullglob
for path in "$dist"/*; do
  name="$(basename "$path")"
  case "$name" in
    SHA256SUMS) continue ;;
    *apple-darwin*)
      if [ "$name" != "$mac" ]; then
        fail "$name: the only Mac asset is $mac (the arm64 CLI; no library, no Intel build)"
        continue
      fi
      ;;
    "$linux")
      if [ "$(magic "$path" 4)" = "7f454c46" ]; then
        check_embedded "$path"
      else
        fail "$name is not an ELF executable"
      fi
      continue
      ;;
    "$windows")
      if [ "$(magic "$path" 2)" = "4d5a" ]; then
        check_embedded "$path"
      else
        fail "$name is not a Windows executable"
      fi
      continue
      ;;
    save-relay-*.zip | save-relay-*.aar) ;;
    *)
      fail "$name is not a known release asset"
      continue
      ;;
  esac

  if ! listing="$(zip_files "$path")" || [ -z "$listing" ]; then
    fail "$name is not a readable zip"
    continue
  fi
  check_licences_in_zip "$path" "$listing"

  if [ "$name" = "$decky" ]; then
    mode="$(awk '$2 == "save-relay/bin/save-relay" { print $1 }' <<<"$listing")"
    if [ -z "$mode" ]; then
      fail "$name lacks save-relay/bin/save-relay"
    elif ! executable "$mode"; then
      fail "$name: save-relay/bin/save-relay lost its executable bit ($mode)"
    fi
    for file in LICENSE NOTICE; do
      grep -Eq "^[^ ]+ save-relay/$file\$" <<<"$listing" \
        || fail "$name lacks save-relay/$file (the plugin folder Decky installs)"
    done
  fi

  if [ "$name" = "$mac" ]; then
    count="$(wc -l <<<"$listing" | tr -d ' ')"
    bin_line="$(awk '$2 ~ /(^|\/)save-relay$/' <<<"$listing")"
    if [ "$count" -ne 3 ]; then
      fail "$name holds $count files; the Mac asset is save-relay, LICENSE and NOTICE only: $(awk '{ print $2 }' <<<"$listing" | tr '\n' ' ')"
    fi
    if [ -z "$bin_line" ]; then
      fail "$name has no save-relay binary"
    else
      mode="${bin_line%% *}"
      entry="${bin_line#* }"
      executable "$mode" || fail "$name: $entry lost its executable bit ($mode)"
      # od -N8 closes the pipe after 8 bytes, so unzip -p gets SIGPIPE on a real multi-MB binary.
      head8="$({ unzip -p "$path" "$entry" 2>/dev/null || true; } | od -An -tx1 -N8 | tr -d ' \n')"
      case "$head8" in
        cffaedfe0c000001) ;;
        cafebabe* | bebafeca*) fail "$name: $entry is universal; the Mac asset is arm64 only" ;;
        *) fail "$name: $entry is not a thin arm64 Mach-O (starts $head8)" ;;
      esac
    fi
  fi

  if [ "$name" = "$android" ] && grep -q ' sources/java/' <<<"$listing"; then
    fail "$name holds Java sources: it is the Kotlin .aar"
  fi

  if [ "$name" = "$android_java" ]; then
    for file in classes.jar jni/arm64-v8a/libsave_relay.so sources/java/org/saverelay/SaveRelay.java; do
      grep -Eq "^[^ ]+ $file\$" <<<"$listing" || fail "$name lacks $file"
    done
    if grep -q ' sources/kotlin/' <<<"$listing"; then
      fail "$name holds Kotlin sources: it is the Java .aar"
    fi
  fi

  if [ "$name" = "$threeds" ]; then
    count="$(wc -l <<<"$listing" | tr -d ' ')"
    app_line="$(awk '$2 == "save-relay-3ds/save-relay.3dsx"' <<<"$listing")"
    if [ "$count" -ne 3 ]; then
      fail "$name holds $count files; the 3DS asset is save-relay.3dsx, LICENSE and NOTICE only: $(awk '{ print $2 }' <<<"$listing" | tr '\n' ' ')"
    fi
    for file in LICENSE NOTICE; do
      grep -Eq "^[^ ]+ save-relay-3ds/$file\$" <<<"$listing" \
        || fail "$name lacks save-relay-3ds/$file"
    done
    if [ -z "$app_line" ]; then
      fail "$name has no save-relay.3dsx"
    else
      head4="$({ unzip -p "$path" "save-relay-3ds/save-relay.3dsx" 2>/dev/null || true; } | od -An -tx1 -N4 | tr -d ' \n')"
      if [ "$head4" != "33445358" ]; then
        fail "$name: save-relay.3dsx is not a 3DSX file (starts $head4)"
      fi
    fi
  fi
  echo "release-assets-check: $name checked"
done

if [ "$status" -eq 0 ]; then
  echo "release-assets-check: every asset carries LICENSE and NOTICE; the Mac asset is the packed arm64 CLI"
fi
exit "$status"
