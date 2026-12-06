#!/usr/bin/env bash
# Release gate (#374): the Mac asset's binary is the arm64 CLI, and a final tag's is signed.
#
# Usage: scripts/release-mac-check.sh <binary> <version> [--codesign-output <file>]
#
# Always: <binary> is a thin arm64 Mach-O executable (no Intel slice, no universal binary: Q5).
# Then the signature, read from `codesign -dv --verbose=2 <binary>`:
#   developer-id  an `Authority=Developer ID Application: ...` line, the hardened runtime in the
#                 CodeDirectory flags (`flags=0x10000(runtime)`), and a secure `Timestamp=`
#   adhoc         `Signature=adhoc` (the linker's own signature on Apple silicon)
#   unsigned      `code object is not signed at all`
# A final version (no `-`, such as 1.0.0) must be developer-id, else the script exits 1. A
# pre-release (1.0.0-rc.3) or a dry run's version (1.0.0-rc.3-dev.abc1234) may be anything: the
# state is reported and the script exits 0. Windows is unsigned by decision (Q6): Mac only.
#
# With --codesign-output, the codesign text is read from <file> instead of running codesign, so
# the parsing is tested on Linux with recorded output (tests/fixtures/release/). Without it, on
# a Mac, `codesign --verify --strict` must pass too for a final version, and when
# MACOSX_DEPLOYMENT_TARGET is set the binary's minimum macOS (LC_BUILD_VERSION minos) must equal
# it. Exit 2 is a usage error. Tested by scripts/test-release-gates.sh.

set -euo pipefail

usage() {
  echo "usage: $0 <binary> <version> [--codesign-output <file>]" >&2
  exit 2
}
[ "$#" -eq 2 ] || [ "$#" -eq 4 ] || usage
binary="$1"
version="$2"
recorded=""
if [ "$#" -eq 4 ]; then
  [ "$3" = "--codesign-output" ] || usage
  recorded="$4"
  [ -f "$recorded" ] || usage
fi
[ -f "$binary" ] || usage

# The first eight bytes: the Mach-O 64 magic (cf fa ed fe) and CPU_TYPE_ARM64 (0x0100000c),
# both little-endian.
head8="$(od -An -tx1 -N8 "$binary" | tr -d ' \n')"
case "$head8" in
  cffaedfe0c000001) echo "release-mac-check: $binary is a thin arm64 Mach-O" ;;
  cafebabe* | bebafeca*)
    echo "::error::$binary is a universal binary: the Mac asset is arm64 only, no Intel build"
    exit 1
    ;;
  cffaedfe07000001)
    echo "::error::$binary is x86_64: the Mac asset is arm64 only, no Intel build"
    exit 1
    ;;
  *)
    echo "::error::$binary is not an arm64 Mach-O executable (starts $head8)"
    exit 1
    ;;
esac

if [ -n "$recorded" ]; then
  details="$(cat "$recorded")"
else
  # codesign -d writes to stderr, and exits non-zero on an unsigned file.
  details="$(codesign -dv --verbose=2 "$binary" 2>&1 || true)"
fi

state="unknown"
if grep -q '^Authority=Developer ID Application: ' <<<"$details"; then
  state="developer-id"
elif grep -q '^Signature=adhoc' <<<"$details"; then
  state="adhoc"
elif grep -q 'code object is not signed at all' <<<"$details"; then
  state="unsigned"
fi
runtime="no"
if grep -Eq '^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*runtime[^)]*\)' <<<"$details"; then
  runtime="yes"
fi
timestamp="no"
if grep -q '^Timestamp=' <<<"$details"; then
  timestamp="yes"
fi
echo "release-mac-check: signature $state, hardened runtime $runtime, secure timestamp $timestamp"

final="yes"
case "$version" in
  *-*) final="no" ;;
esac

if [ "$final" = "no" ]; then
  if [ "$state" != "developer-id" ]; then
    echo "release-mac-check: $version is a pre-release, so a binary that is not Developer ID signed is allowed"
  fi
  status=0
else
  status=0
  if [ "$state" != "developer-id" ]; then
    echo "::error::$version is a final version, but the Mac binary is $state: a final tag needs a Developer ID Application signature (#287)"
    status=1
  fi
  if [ "$runtime" != "yes" ]; then
    echo "::error::$version is a final version, but the Mac binary lacks the hardened runtime"
    status=1
  fi
  if [ "$timestamp" != "yes" ]; then
    echo "::error::$version is a final version, but the Mac binary's signature has no secure timestamp"
    status=1
  fi
  if [ -z "$recorded" ] && [ "$status" -eq 0 ]; then
    if ! codesign --verify --strict --verbose=2 "$binary"; then
      echo "::error::codesign --verify --strict fails on $binary"
      status=1
    fi
  fi
fi

if [ -z "$recorded" ] && [ -n "${MACOSX_DEPLOYMENT_TARGET:-}" ]; then
  minos="$(otool -l "$binary" | awk '/cmd LC_BUILD_VERSION/ { found = 1 } found && !printed && $1 == "minos" { print $2; printed = 1 }')"
  if [ "$minos" = "$MACOSX_DEPLOYMENT_TARGET" ]; then
    echo "release-mac-check: minimum macOS is $minos (MACOSX_DEPLOYMENT_TARGET)"
  else
    echo "::error::the binary's minimum macOS is '$minos', not MACOSX_DEPLOYMENT_TARGET $MACOSX_DEPLOYMENT_TARGET"
    status=1
  fi
fi

exit "$status"
