#!/usr/bin/env bash
# Release gate (#374): say in the log which secrets a release job can see, without a value.
#
# Usage: scripts/release-secret-guard.sh <NAME>...
#
# Each <NAME> is an environment variable that release.yml fills from a secret only on a tag push
# (`startsWith(github.ref, 'refs/tags/') && secrets.X || ''`), in the protected `release`
# environment.
#   - A tag run (GITHUB_REF_TYPE=tag, or GITHUB_REF_NAME starting v<major> with no ref type)
#     prints how many are set and which are empty (names only), and exits 0: the steps that need
#     a secret refuse to go on without it themselves.
#   - Any other run (pull_request, workflow_dispatch, and now a push to `main`) must see every one
#     of them empty: the script prints "this <event> run sees no secret" and the names, or exits
#     1 naming the ones that are set.
# Reads GITHUB_EVENT_NAME, GITHUB_REF_TYPE and GITHUB_REF_NAME. Never prints a value. Exit 2 is a
# usage error.
# Tested by scripts/test-release-gates.sh.

set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: $0 <NAME>..." >&2
  exit 2
fi
event="${GITHUB_EVENT_NAME:-local}"
ref_type="${GITHUB_REF_TYPE:-}"
ref_name="${GITHUB_REF_NAME:-}"

# A tag run is the only run that may see a secret. GITHUB_REF_TYPE is set on GitHub; fall back to
# the ref name so a local run can still be tested as a tag.
is_tag_run=false
if [ "$ref_type" = "tag" ]; then
  is_tag_run=true
elif [ -z "$ref_type" ] && [[ "$ref_name" =~ ^v[0-9] ]]; then
  is_tag_run=true
fi

set_names=()
empty_names=()
for name in "$@"; do
  if ! [[ "$name" =~ ^[A-Z_][A-Z0-9_]*$ ]]; then
    echo "usage: $0 <NAME>... ('$name' is not a variable name)" >&2
    exit 2
  fi
  if [ -n "${!name:-}" ]; then
    set_names+=("$name")
  else
    empty_names+=("$name")
  fi
done

if [ "$is_tag_run" = "true" ]; then
  echo "release-secret-guard: tag run (${ref_name:-no ref}) in the protected release environment: ${#set_names[@]} of $# secret(s) set"
  if [ "${#empty_names[@]}" -gt 0 ]; then
    echo "release-secret-guard: not set: ${empty_names[*]}"
  fi
  exit 0
fi

if [ "${#set_names[@]}" -gt 0 ]; then
  echo "::error::this $event run can see secret(s) it must not: ${set_names[*]}"
  exit 1
fi
echo "release-secret-guard: this $event run sees no secret: $* are all empty (secrets reach only a v* tag run in the release environment)"
