#!/usr/bin/env bash
# A configured CI service must actually receive its request. Several unit
# tests intentionally return Ok when a developer has no services running.
set -euo pipefail
cd "$(dirname "$0")/.."
expected=1
case "${1:-}" in
    redis)
        args=(-p rf-cache --features redis-backend -- test_pubsub_publish_subscribe_roundtrip)
        ;;
    mailhog)
        args=(-p rf-mail -- test_smtp_send_via_mailhog)
        ;;
    s3-local)
        expected=2
        args=(-p rf-storage -- test_signed_url test_s3_operations)
        ;;
    s3-aws)
        if [[ -z "${AWS_ACCESS_KEY_ID:-}" || -z "${AWS_SECRET_ACCESS_KEY:-}" ||
              -z "${AWS_REGION:-}" || -z "${S3_TEST_BUCKET:-}" ]]; then
            echo "Incomplete S3 test configuration" >&2
            exit 2
        fi
        args=(-p rf-storage -- test_real_aws_s3_operations)
        ;;
    *)
        echo "Usage: $0 {redis|mailhog|s3-local|s3-aws}" >&2
        exit 2
        ;;
esac

log="$(mktemp)"
trap 'rm -f "$log"' EXIT
cargo test --locked --color never --lib "${args[@]}" --nocapture 2>&1 | tee "$log"
if grep -q 'Skipping test_' "$log" || ! grep -q "^test result: ok\. $expected passed; 0 failed; 0 ignored;" "$log"; then
    echo "Expected $expected live test(s) for $1. Check filters, credentials and connectivity." >&2
    exit 1
fi
