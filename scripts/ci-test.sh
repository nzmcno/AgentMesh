#!/usr/bin/env bash
# Run all tests as CI does, also those after a failure.
#
#   scripts/ci-test.sh [more arguments for cargo test]
#
# In GitHub Actions the tests that failed and what they said also become notes
# of the run, which anybody can read; its log needs a sign-in.
set -uo pipefail
cd "$(dirname "$0")/.."

log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --locked --no-fail-fast "$@" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}

if [ "$status" -ne 0 ] && [ -n "${GITHUB_ACTIONS:-}" ]; then
  # A panic is followed by its message. `%` would start an escape in a note.
  awk '/^thread .* panicked at / { where = $0; getline; print where " " $0; next }
       / \.\.\. FAILED$/ || /^error: / { print }' "$log" |
    cut -c1-400 | sed 's/%/%25/g; s/^/::error::/' | head -n 30
fi
exit "$status"
