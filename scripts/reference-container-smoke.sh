#!/usr/bin/env bash
# Exercise the reference image over verified HTTPS and PostgreSQL.
set -euo pipefail

usage() {
    printf 'Usage: %s [--postgres] [local-image]\n' "$0"
}

# The current reference image runs in a single PostgreSQL-backed Compose profile.
if [[ "${1:-}" == --postgres ]]; then
    shift
fi
if [[ "${1:-}" == --help || "${1:-}" == -h ]]; then
    usage
    exit 0
fi
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if (( $# == 0 )); then
    APP_IMAGE= SMOKE_BUILD=1 SMOKE_CONTAINER=1 exec bash "$root/scripts/reference-app-smoke.sh"
fi
if (( $# != 1 )) || [[ -z "$1" || "$1" == -* ]]; then
    usage >&2
    exit 2
fi

# Resolve the local image once and pin Compose to that exact ID.
image_id="$(docker image inspect --format '{{.Id}}' -- "$1")"
if [[ ! "$image_id" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    printf 'Docker did not report a local SHA-256 image ID.\n' >&2
    exit 1
fi

override="$(mktemp "${TMPDIR:-/tmp}/rustforge-image.XXXXXX")"
trap 'rm -f -- "$override"' EXIT
printf 'services:\n  app:\n    image: "%s"\n    pull_policy: never\n' "$image_id" > "$override"
APP_IMAGE="$image_id" SMOKE_BUILD=0 SMOKE_CONTAINER=1 SMOKE_COMPOSE_OVERRIDE="$override" \
    bash "$root/scripts/reference-app-smoke.sh"
