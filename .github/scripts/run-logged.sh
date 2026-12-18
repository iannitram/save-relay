#!/usr/bin/env bash
set -uo pipefail

label="$1"
shift

log_dir="${RUNNER_TEMP:-/tmp}"
printf '%s\n' "$label" > "$log_dir/ci-last-step.name"

"$@" 2>&1 | tee "$log_dir/ci-last-step.log"
exit "${PIPESTATUS[0]}"
