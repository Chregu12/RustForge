#!/usr/bin/env bash
# Private, statically linked CLI for GitHub's Ubuntu runners. Leave system TLS untouched.
set -euo pipefail
: "${RUNNER_TEMP:?Expected a CI runner temporary directory}"
: "${GITHUB_PATH:?Expected a CI path file}"
version=4.0.4
sha256=88224ea8adb1e1802465e2c9095decc7ab8b44b55b9bcf734745bfc2acfa4cd2
work="$(mktemp -d "$RUNNER_TEMP/openssl-cli.XXXXXXXX")"
cd "$work"
curl --proto '=https' --proto-redir '=https' --fail --silent --show-error \
    --location --retry 3 --connect-timeout 12 --max-time 240 \
    "https://github.com/openssl/openssl/releases/download/openssl-$version/openssl-$version.tar.gz" \
    -o source.tgz
printf '%s  %s\n' "$sha256" source.tgz | sha256sum --check -
tar -xzf source.tgz
cd "openssl-$version"
./Configure --prefix="$work/private" --openssldir=/etc/ssl no-shared no-tests
make -j2 build_sw > "$work/build.log" || { tail -n 60 "$work/build.log"; exit 1; }
install -D -m 0755 apps/openssl "$work/bin/openssl"
"$work/bin/openssl" version
"$work/bin/openssl" list -tls-groups -tls1_3 | grep -w 'MLKEM768'
printf '%s\n' "$work/bin" >> "$GITHUB_PATH"
