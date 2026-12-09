#!/usr/bin/env bash
# Fail when a hub test file is not run by CI (#613).
#
# Lists tests/hub_*.rs and tests/cli_hub*.rs and checks that each file's name (without .rs)
# appears as `--test <name>` in the workflow, so a new file added by a later PR cannot go unrun.
# The check is driven by globs, not a fixed list: the files that exist today are the six
# tests/hub_*.rs, and tests/cli_hub*.rs arrives with a later PR.
#
# Usage: scripts/check-hub-tests.sh   (from the repo root, or anywhere: it finds its own root)
#   CHECK_YML   the workflow to read   (default: <root>/.github/workflows/check.yml)
#   TESTS_DIR   the folder to list     (default: <root>/tests)
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
check_yml="${CHECK_YML:-$repo/.github/workflows/check.yml}"
tests_dir="${TESTS_DIR:-$repo/tests}"

[ -f "$check_yml" ] || { echo "error: no workflow at $check_yml" >&2; exit 2; }
[ -d "$tests_dir" ] || { echo "error: no tests folder at $tests_dir" >&2; exit 2; }

missing=0
shopt -s nullglob
for file in "$tests_dir"/hub_*.rs "$tests_dir"/cli_hub*.rs; do
  name="$(basename "$file" .rs)"
  # The trailing space-or-end keeps `hub_pair` from matching `hub_pair_followups`.
  if ! grep -qE -- "--test[[:space:]]+$name([[:space:]]|$)" "$check_yml"; then
    echo "error: $file is not run: add --test $name to $check_yml" >&2
    missing=1
  fi
done

[ "$missing" -eq 0 ] || exit 1
echo "every hub test file is run"
