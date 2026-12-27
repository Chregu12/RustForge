#!/usr/bin/env bash
# Exercise the same facade and pool that applications use, including transactions.
set -euo pipefail
cd "$(dirname "$0")/.."

image="${RF_MYSQL_TEST_IMAGE:-mysql:8.4.8}"
docker image inspect "$image" >/dev/null || {
    echo "Please make the $image Docker image available locally." >&2
    exit 1
}
cargo test --locked -p rf-orm --features mysql --test facade_sql --test joined_delete --test migrations_mysql --no-run
cargo test --locked -p rf-eloquent --features mysql --test eager_pivot --no-run

cargo test --locked -p rf --no-default-features --features mysql,queue-database --test mysql_transactional_jobs --no-run

umask 077
scratch="$(mktemp -d)"
scratch="$(cd "$scratch" && pwd -P)"
container=""
cleanup() {
    if [[ -n "$container" ]]; then
        docker rm -fv "$container" >/dev/null || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Mount single-use passwords from a private directory. Never pass credentials
# on the command line or give the test runner the MySQL root account.
openssl rand -hex 32 >"$scratch/root"
password="$(openssl rand -hex 24)"
printf '%s\n' "$password" >"$scratch/password"
printf '[client]\npassword="%s"\n' "$password" >"$scratch/ready.cnf"
chmod 644 "$scratch/root" "$scratch/password"
container="$(docker run --rm --pull=never --detach --cpus=1 --memory=1200m \
    --tmpfs /var/lib/mysql:rw,nosuid,nodev,size=640m \
    --publish 127.0.0.1::3306 \
    --mount "type=bind,src=$scratch/root,dst=/run/secrets/mysql-root,readonly" \
    --mount "type=bind,src=$scratch/password,dst=/run/secrets/mysql-password,readonly" \
    --mount "type=bind,src=$scratch/ready.cnf,dst=/run/secrets/ready.cnf,readonly" \
    -e MYSQL_ROOT_PASSWORD_FILE=/run/secrets/mysql-root -e MYSQL_ROOT_HOST=localhost \
    -e MYSQL_USER=rf_test -e MYSQL_PASSWORD_FILE=/run/secrets/mysql-password \
    -e MYSQL_DATABASE=rustforge_test "$image")"
mapping="$(docker port "$container" 3306/tcp)"
if [[ ! "$mapping" =~ ^127\.0\.0\.1:[0-9]+$ ]]; then
    echo 'Expected a single MySQL port on loopback.' >&2
    exit 1
fi
for attempt in {1..180}; do
    if docker exec "$container" mysql --defaults-file=/run/secrets/ready.cnf \
        --protocol=TCP --host=127.0.0.1 --user=rf_test rustforge_test -e 'SELECT 1' >/dev/null 2>&1; then
        break
    fi
    if [[ "$attempt" == 180 ]]; then
        echo 'The isolated MySQL server did not become ready.' >&2
        exit 1
    fi
    sleep 1
done

export RF_ORM_TEST_MYSQL_URL="mysql://rf_test:${password}@${mapping}/rustforge_test?ssl-mode=disabled"
bash scripts/run-required-test.sh -p rf-orm --features mysql --test facade_sql -- --ignored --exact mysql_facade_roundtrip
bash scripts/run-required-test.sh -p rf-orm --features mysql --test joined_delete -- --ignored --exact mysql_scoped_joined_delete_required
bash scripts/run-required-test.sh -p rf-eloquent --features mysql --test eager_pivot -- --ignored --exact mysql_eager_pivot_required
bash scripts/run-required-test.sh -p rf-orm --features mysql --test migrations_mysql -- --ignored --exact mysql_migration_history_and_ddl_required
bash scripts/run-required-test.sh -p rf --no-default-features --features mysql,queue-database --test mysql_transactional_jobs -- --ignored --exact mysql_transactional_jobs_required
