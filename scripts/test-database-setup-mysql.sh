#!/usr/bin/env bash
# Exercise database:create and --validate-only against an isolated MySQL 8.4
# instance reached only through its published loopback port.
set -euo pipefail
cd "$(dirname "$0")/.."

image="${RF_MYSQL_TEST_IMAGE:-mysql:8.4.8}"
docker image inspect "$image" >/dev/null || {
    echo "Please make the $image Docker image available locally." >&2
    exit 1
}
cargo test --locked -p rf-application --lib --no-run
umask 077
scratch="$(mktemp -d)"
scratch="$(cd "$scratch" && pwd -P)"
container=""
cleanup() {
    if [[ -n "$container" ]]; then
        docker stop -t 5 "$container" >/dev/null 2>&1 || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

export RF_DATABASE_SETUP_MYSQL_PASSWORD
unset RF_DATABASE_SETUP_MYSQL_CA
RF_DATABASE_SETUP_MYSQL_PASSWORD="$(openssl rand -hex 24)"
printf '%s\n' "$RF_DATABASE_SETUP_MYSQL_PASSWORD" >"$scratch/password"
printf '[client]\npassword="%s"\n' "$RF_DATABASE_SETUP_MYSQL_PASSWORD" >"$scratch/ready.cnf"
# This disposable MySQL 8.4 fixture exercises the explicit plaintext path.
# Cold caching_sha2_password accounts require TLS or RSA, including rf_app
# immediately after CREATE USER. Keep the fixture's default authentication
# compatible with plaintext. test-db-tls-mysql.sh exercises the production
# TLS path with the server's default authentication policy.
chmod 644 "$scratch/password"
container="$(docker run --rm --pull=never --detach --cpus=1 --memory=768m \
    --tmpfs /var/lib/mysql:rw,nosuid,nodev,size=384m \
    --publish 127.0.0.1::3306 \
    --mount "type=bind,src=$scratch/password,dst=/run/secrets/mysql-root,readonly" \
    --mount "type=bind,src=$scratch/ready.cnf,dst=/run/secrets/ready.cnf,readonly" \
    -e MYSQL_ROOT_PASSWORD_FILE=/run/secrets/mysql-root -e 'MYSQL_ROOT_HOST=%' \
    -e MYSQL_INITDB_SKIP_TZINFO=1 \
    "$image" --innodb-buffer-pool-size=64M --max-connections=20 \
    --mysql-native-password=ON --authentication-policy=mysql_native_password,,)"
for attempt in {1..180}; do
    if docker exec "$container" mysql --defaults-file=/run/secrets/ready.cnf \
        --protocol=TCP --host=127.0.0.1 --user=root --ssl-mode=DISABLED \
        --batch --skip-column-names \
        --execute="SELECT plugin FROM mysql.user WHERE User='root' AND Host='%'" 2>/dev/null \
        | grep -qx mysql_native_password; then
        break
    fi
    if [[ "$attempt" == 180 ]]; then
        echo 'The isolated MySQL server did not become ready.' >&2
        exit 1
    fi
    sleep 1
done
address="$(docker port "$container" 3306/tcp)"
case "$address" in
    127.0.0.1:*) export RF_DATABASE_SETUP_MYSQL_PORT="${address##*:}" ;;
    *) echo 'MySQL fixture was not published on loopback.' >&2; exit 1 ;;
esac
bash scripts/run-required-test.sh -p rf-application --lib \
    commands::database_setup::tests::mysql_setup_provisions_and_verifies_a_disposable_database \
    -- --exact --ignored
