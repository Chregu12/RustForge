#!/usr/bin/env bash
# Run from any directory. Default to a release binary and disposable SQLite.
# Pass --postgres only with RF_PG_TEST_URL pointing to a fresh test database.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
case "${SMOKE_PROFILE:-release}" in
    release) profile=release; flags=(--release) ;;
    dev) profile=debug; flags=(--profile dev) ;;
    *) echo 'SMOKE_PROFILE must be release or dev' >&2; exit 2 ;;
esac
cargo build --locked -p reference-app "${flags[@]}"
exec python3 scripts/reference-app-smoke.py "${CARGO_TARGET_DIR:-target}/$profile/reference-app" "$@"
