#!/usr/bin/env bash
# Run the native adapter and migration tests using an isolated UNIX socket.
set -euo pipefail

if [[ $# -ne 2 || ( "$1" != mysql && "$1" != mariadb ) ]]; then
    echo "Usage: bash scripts/test-mysql-engines.sh {mysql|mariadb} /path/to/engine" >&2
    exit 2
fi

engine=$1
basedir=$(cd "$2" && pwd -P)
cd "$(dirname "$0")/.."
umask 077
scratch=$(mktemp -d /tmp/rf-mysql.XXXXXX)
socket="$scratch/mysql.sock"
mkdir "$scratch/data"
cleanup() {
    if [[ -n "${server_pid:-}" ]]; then
        kill "$server_pid" 2>/dev/null || true
        for ((attempt=0; attempt<40; attempt++)); do
            if ! kill -0 "$server_pid" 2>/dev/null; then break; fi
            sleep .25
        done
        if kill -0 "$server_pid" 2>/dev/null; then
            kill -KILL "$server_pid" 2>/dev/null || true
        fi
        wait "$server_pid" || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

config=(--no-defaults "--basedir=$basedir" "--datadir=$scratch/data" "--tmpdir=$scratch")
if [[ "$engine" == mysql ]]; then
    name=mysqld
    client=mysql
    "$basedir/bin/$name" "${config[@]}" --initialize-insecure >"$scratch/init.log" 2>&1 || {
        cat "$scratch/init.log" >&2
        exit 1
    }
    config+=(--mysqlx=OFF)
else
    name=mariadbd
    client=mariadb
    "$basedir/bin/mariadb-install-db" "${config[@]}" --auth-root-authentication-method=normal \
        --skip-test-db >"$scratch/init.log" 2>&1 || {
        cat "$scratch/init.log" >&2
        exit 1
    }
fi
"$basedir/bin/$name" "${config[@]}" --skip-networking \
    "--socket=$socket" "--pid-file=$scratch/server.pid" \
    --innodb-buffer-pool-size=64M >"$scratch/server.log" 2>&1 &
server_pid=$!
query=("$basedir/bin/$client" --no-defaults --protocol=SOCKET "--socket=$socket" -u root)
for ((attempt=0; attempt<120; attempt++)); do
    if "${query[@]}" -N -e 'SELECT VERSION()' 2>/dev/null; then break; fi
    if ! kill -0 "$server_pid" 2>/dev/null || ((attempt == 119)); then
        cat "$scratch/server.log" >&2
        exit 1
    fi
    sleep .25
done
"${query[@]}" -e 'CREATE DATABASE rustforge_test CHARACTER SET utf8mb4'
export RF_ORM_TEST_MYSQL_URL="mysql://root@localhost/rustforge_test?socket=$socket&ssl-mode=DISABLED"
export RF_ORM_TEST_MARIADB_URL="$RF_ORM_TEST_MYSQL_URL"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}"

run_test() {
    cargo test --locked --offline -p rf-orm --features mysql --test "$1" "$2" -- --ignored --exact
}

run_test facade_sql mysql_facade_roundtrip
run_test joined_delete mysql_scoped_joined_delete_required
run_test keyset_pagination mysql_keyset_pages_preserve_scope_and_composite_boundaries
run_test migrations_mysql mysql_migration_history_and_ddl_required
run_test database_wipe mysql_wipe_confirms_database_and_removes_foreign_key_tables
run_test database_wipe mysql_wipe_views_rejects_external_views_before_any_ddl
if [[ "$engine" == mariadb ]]; then
    run_test mariadb_facade mariadb_query_builder_transactions_and_upsert_on_live_database
fi
