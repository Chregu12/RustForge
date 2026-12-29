#!/usr/bin/env bash
# Verify SQLx and foundry database provisioning with real MySQL 26.7 TLS.
set -euo pipefail
cd "$(dirname "$0")/.."

image="${RF_MYSQL_PQ_IMAGE:-mysql:26.7@sha256:625f74ddf93652d9d0f8d4ea7d741b9189554a5e96d27bb770abd0902d89c6e3}"
openssl="${RF_OPENSSL_BIN:-openssl}"
docker image inspect "$image" >/dev/null || {
    echo "Make the MySQL 26.7 fixture image available locally: $image" >&2
    exit 1
}
cargo test --locked -p rf-orm --features mysql --test mysql_tls --no-run
cargo test --locked -p rf-application --lib --no-run

umask 077
fixture="$(mktemp -d)"
fixture="$(cd "$fixture" && pwd -P)"
container=""
cleanup() {
    if [[ -n "$container" ]]; then
        docker stop -t 5 "$container" >/dev/null 2>&1 || true
    fi
    rm -rf -- "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

python3 scripts/db_tls_fixture.py "$fixture" --openssl "$openssl"
mkdir "$fixture/server"
cp "$fixture/server.key" "$fixture/server.crt" "$fixture/fixture-ca.pem" "$fixture/server/"
password="$("$openssl" rand -hex 24)"
printf '%s\n' "$password" >"$fixture/server/root-password"
chmod 644 "$fixture/server/root-password"
printf '[client]\npassword="%s"\n' "$password" >"$fixture/server/client.cnf"

container="$(docker run --detach --rm --pull=never --cpus=1 --memory=768m \
    --publish 127.0.0.1::3306 \
    --mount "type=bind,source=$fixture/server,target=/fixture,readonly" \
    -e MYSQL_ROOT_PASSWORD_FILE=/fixture/root-password -e 'MYSQL_ROOT_HOST=%' \
    -e MYSQL_INITDB_SKIP_TZINFO=1 -e MYSQL_DATABASE=forge_fixture \
    --entrypoint sh "$image" -eu -c '
      install -d -o mysql -g mysql -m 700 /certs
      install -m 600 -o mysql -g mysql /fixture/server.key /certs/server.key
      install -m 600 -o mysql -g mysql /fixture/server.crt /certs/server.crt
      install -m 600 -o mysql -g mysql /fixture/fixture-ca.pem /certs/fixture-ca.pem
      exec docker-entrypoint.sh mysqld --ssl-ca=/certs/fixture-ca.pem \
          --ssl-cert=/certs/server.crt --ssl-key=/certs/server.key \
          --tls-version=TLSv1.3 --tls-kex=MLKEM768 --force-pqc=ON --use-pqc-sign=ON \
          --require-secure-transport=ON --innodb-buffer-pool-size=64M --max-connections=20'
)"
for attempt in {1..180}; do
    if docker logs "$container" 2>&1 | grep 'port: 3306 .*Server' >/dev/null; then
        break
    fi
    if [[ "$attempt" == 180 ]]; then
        echo 'The isolated MySQL TLS server did not become ready.' >&2
        exit 1
    fi
    sleep 1
done
address="$(docker port "$container" 3306/tcp)"
case "$address" in
    127.0.0.1:*) port="${address##*:}" ;;
    *) echo 'MySQL fixture was not published on loopback.' >&2; exit 1 ;;
esac

ca="$(python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""))' "$fixture/fixture-ca.pem")"
export RF_MYSQL_TLS_PURE="mysql://root:$password@localhost:$port/forge_fixture?ssl-mode=verify_identity&ssl-ca=$ca"
export RF_MYSQL_TLS_WRONG_CA="$fixture/wrong-ca.pem"
cargo test --locked -p rf-orm --features mysql --test mysql_tls -- --ignored --exact mysql_verified_pure_tls_round_trip

export RF_DATABASE_SETUP_MYSQL_PORT="$port"
export RF_DATABASE_SETUP_MYSQL_PASSWORD="$password"
export RF_DATABASE_SETUP_MYSQL_CA="$fixture/fixture-ca.pem"
bash scripts/run-required-test.sh -p rf-application --lib \
    commands::database_setup::tests::mysql_setup_provisions_and_verifies_a_disposable_database \
    -- --exact --ignored

status="$(docker exec "$container" mysql --defaults-file=/fixture/client.cnf \
    --ssl-mode=VERIFY_IDENTITY --ssl-ca=/certs/fixture-ca.pem --tls-kex=MLKEM768 --use-pqc-sign=ON \
    --protocol=tcp --host=localhost --user=root --batch --skip-column-names \
    --execute="SHOW SESSION STATUS LIKE 'Tls_key_exchange_algorithm'; SHOW SESSION STATUS LIKE 'Tls_sign_algorithm'")"
printf '%s\n' "$status"
grep -Eiq '^Tls_key_exchange_algorithm[[:space:]]+MLKEM768$' <<<"$status"
grep -Eiq '^Tls_sign_algorithm[[:space:]]+ml-?dsa-?65$' <<<"$status"
for group in X25519 X25519MLKEM768; do
    if "$openssl" s_client -connect "$address" -starttls mysql -groups "$group" \
        -servername localhost -verify_hostname localhost -verify_return_error \
        -CAfile "$fixture/fixture-ca.pem" -brief </dev/null >"$fixture/rejected.log" 2>&1
    then
        echo "MySQL accepted the prohibited group $group." >&2
        exit 1
    fi
    grep -Eiq 'handshake failure|no suitable key share' "$fixture/rejected.log"
done
