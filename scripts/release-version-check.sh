#!/usr/bin/env bash
# Release gate (#374): the tag names the version in all three version files.
#
# Usage: scripts/release-version-check.sh <tag> [repo-root]
#
# <tag> is `v` and a semantic version (`v1.0.0`, `v1.0.0-rc.3`). The version in `Cargo.toml`
# ([package]), `panel/package.json` and `decky/package.json` must each equal the tag without its
# `v`, so the binary's `save-relay version`, the panel and the Decky plugin all report the tag.
# Exits 0 when they match, 1 on a mismatch or a malformed tag, 2 on a usage error.
# Runs anywhere bash and sed do; tested by scripts/test-release-gates.sh.

set -euo pipefail

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
  echo "usage: $0 <tag> [repo-root]" >&2
  exit 2
fi
tag="$1"
root="${2:-.}"

semver='^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'
if ! [[ "$tag" =~ $semver ]]; then
  echo "::error::tag '$tag' is not v<major>.<minor>.<patch>[-<pre>]"
  exit 1
fi
want="${tag#v}"

# The first `version = "..."` line is [package]'s: Cargo.toml opens with [package].
cargo_version() {
  sed -n 's/^version = "\(.*\)"$/\1/p' "$1" | head -n 1
}
# The first top-level "version" key: both package.json files are flat, two-space indented.
package_version() {
  sed -n 's/^  "version": *"\([^"]*\)".*/\1/p' "$1" | head -n 1
}

status=0
check() {
  local file="$1" found="$2"
  if [ -z "$found" ]; then
    echo "::error::no version found in $file"
    status=1
  elif [ "$found" != "$want" ]; then
    echo "::error::$file is version $found, but the tag $tag needs $want"
    status=1
  else
    echo "release-version-check: $file is $found"
  fi
}

for file in Cargo.toml panel/package.json decky/package.json; do
  if [ ! -f "$root/$file" ]; then
    echo "::error::$file is missing"
    status=1
    continue
  fi
  case "$file" in
    Cargo.toml) check "$file" "$(cargo_version "$root/$file")" ;;
    *) check "$file" "$(package_version "$root/$file")" ;;
  esac
done

if [ "$status" -eq 0 ]; then
  echo "release-version-check: the tag $tag matches all three version files"
fi
exit "$status"
