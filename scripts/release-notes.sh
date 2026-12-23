#!/usr/bin/env bash
# The release notes (#374, the "Plain downloads" ruling): the tag game ports pin, and a short
# "put it here, run this" block for each platform. Printed to standard output in Markdown;
# release.yml writes it to release-notes.md and attaches it as the release body.
#
# Usage: scripts/release-notes.sh <tag>
#
# Every desktop asset is a plain download that runs where it is put: no installer, no store.
# Tested by scripts/test-release-gates.sh.

set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <tag>" >&2
  exit 2
fi
tag="$1"
if ! [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "release-notes: '$tag' is not a release tag" >&2
  exit 2
fi
v="${tag#v}"

cat <<EOF
## Pin this tag

Games that bundle save-relay (the Mac, iOS and Android game ports) pin **\`$tag\`**: download the assets of this release, never a branch or a commit.

## Put it here, run this

Check each download against \`SHA256SUMS\` first. Nothing here installs: each file runs where you put it.

**Windows (x86_64):** download \`save-relay-$v-x86_64-pc-windows-msvc.exe\`, rename it \`save-relay.exe\` and put it in a folder you keep, such as \`%LOCALAPPDATA%\\save-relay\`. Then run \`save-relay.exe version\` there. Check: \`Get-FileHash save-relay-$v-x86_64-pc-windows-msvc.exe -Algorithm SHA256\`. The binary is unsigned by decision, so SmartScreen asks once.

**Mac (Apple silicon):** download \`save-relay-$v-aarch64-apple-darwin.zip\` and open it (or \`ditto -x -k save-relay-$v-aarch64-apple-darwin.zip .\`); it unpacks to a folder holding \`save-relay\`, \`LICENSE\` and \`NOTICE\`. Put \`save-relay\` in a folder you keep, such as \`~/.local/bin\`, and run \`./save-relay version\`. Check: \`shasum -a 256 -c --ignore-missing SHA256SUMS\`. There is no Intel build.

**Linux and SteamOS Desktop Mode (x86_64):** download \`save-relay-$v-x86_64-unknown-linux-musl\`, rename it \`save-relay\`, put it in a folder you keep, such as \`~/.local/bin\`, then \`chmod +x save-relay\` and \`./save-relay version\`. Check: \`sha256sum -c --ignore-missing SHA256SUMS\`. It is static, so it needs no system library.

**Steam Deck Game Mode (Decky):** download \`save-relay-decky-$v.zip\`. In Decky's settings turn on Developer mode, then Developer, Install Plugin from ZIP File, and pick the zip. The plugin carries its own Linux binary.

**Nintendo 3DS (New 3DS XL):** download \`save-relay-3ds-$v.zip\`, check it against \`SHA256SUMS\`, unpack it, and copy \`save-relay-3ds/save-relay.3dsx\` to \`3ds/save-relay/save-relay.3dsx\` on the SD card, then start it from the Homebrew Launcher (see \`3ds/README.md\`, "Install on the console").

**iOS game ports:** link \`lib/libsave_relay.a\` from \`save-relay-$v-aarch64-apple-ios.zip\` and add \`bindings/ios/SaveRelay.swift\` (see the README).

**Android game ports:** add \`save-relay-$v-aarch64-linux-android.aar\` to the app (arm64-v8a, API level 29 or later) with \`kotlin-stdlib\` (see \`docs/android.md\`). An app without Kotlin adds \`save-relay-$v-aarch64-linux-android-java.aar\` instead: the same library with the wrapper in Java. Use one of the two, never both.

Every asset carries \`LICENSE\` and \`NOTICE\`: inside each zip and .aar, and built into the two bare binaries.
EOF
