#!/usr/bin/env bash
# Run exactly one named Cargo test that must exercise its backend.
set -euo pipefail

output="$(mktemp)"
trap 'rm -f "$output"' EXIT

# A backend test that exits early can look successful unless its diagnostic
# reaches the log. Keep it visible even when the caller omits --nocapture.
RUST_TEST_NOCAPTURE=1 CARGO_TERM_COLOR=never cargo test --locked "$@" 2>&1 | tee "$output"

if ! awk '
    /^test result: ok\. [0-9]+ passed; [0-9]+ failed; [0-9]+ ignored;/ {
        passed += $4
        failed += $6
        ignored += $8
    }
    END { exit !(passed == 1 && failed == 0 && ignored == 0) }
' "$output"; then
    echo "Expected exactly one successful backend test" >&2
    exit 1
fi
if grep -Eiq '(^|[[:space:]])skip(ping|ped)?[[:space:]:]+test_' "$output"; then
    echo "The required backend test skipped its round trip" >&2
    exit 1
fi
