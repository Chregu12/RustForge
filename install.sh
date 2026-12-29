#!/usr/bin/env bash
# Run from the parent directory of the desired RustForge application.
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
    printf 'Usage: bash /path/to/RustForge/install.sh my-project [api|web]\n' >&2
    exit 2
fi
checkout=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
[[ -f "$checkout/crates/rf-tls/Cargo.toml" && -d "$checkout/vendor" ]] || {
    printf 'Run install.sh from a complete RustForge checkout.\n' >&2
    exit 1
}
case "$1" in
    [a-z]*) ;;
    *) printf 'Use a project name starting with a lowercase letter.\n' >&2; exit 2 ;;
esac
template=${2-api}
case "$template" in
    api|web) ;;
    *) printf 'Choose api or web.\n' >&2; exit 2 ;;
esac
exec cargo run --locked --manifest-path "$checkout/Cargo.toml" -p forge-cli --bin forge -- \
    new "$1" --template "$template" --framework-path "$checkout"
