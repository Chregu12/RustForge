#!/usr/bin/env bash
# Fetch only the five pinned test schemas into a fresh temporary directory.
set -euo pipefail
schema="$(mktemp -d "${TMPDIR:-/tmp}/rf-k8s.XXXXXXXX")"
trap 'rm -rf -- "$schema"' EXIT
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$schema"
while read -r digest filename; do
    [[ "$digest" =~ ^[0-9a-f]{64}$ && "$filename" =~ ^[a-z0-9-]+\.json$ ]] || exit 1
    curl -q --fail --silent --show-error --retry 3 --connect-timeout 10 --max-time 60 \
        --proto '=https' --output "$filename" \
        "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/master/v1.35.0-standalone-strict/$filename"
done < "$root/scripts/kubernetes-1.35.0.sha256"
if command -v sha256sum >/dev/null; then
    sha256sum -c "$root/scripts/kubernetes-1.35.0.sha256"
else
    shasum -a 256 -c "$root/scripts/kubernetes-1.35.0.sha256"
fi
"${PYTHON:-python3}" -B "$root/scripts/check-reference-k8s.py" --schema-dir "$schema"
