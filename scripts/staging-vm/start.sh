#!/bin/bash
# Sourced on the read-only guest payload. No external ports other than HTTPS.
set -euo pipefail
[[ $$ == 1 && $EUID == 0 && $0 == /usr/local/bin/rf-guest-init ]]
[[ -e /rustforge-staging-image && $PWD == /stage ]]
grep -qw 'rustforge.private_vm=1' /proc/cmdline
umask 022
pg_live=0
pg_bin=/opt/pg/usr/lib/postgresql/15/bin
pg_lib=/opt/pg/usr/lib/aarch64-linux-gnu
pg_share=/opt/pg/usr/share/postgresql/15
run_as() {
    local role=$1
    shift
    exec setpriv --reuid="$role" --regid="$(id -g "$role")" --clear-groups --no-new-privs \
        env -i PATH=/usr/bin:/bin HOME=/tmp LANG=C.UTF-8 "$@"
}
database() {
    (run_as daemon LD_LIBRARY_PATH="$pg_lib" "$@")
}
start_db() {
    if [[ $pg_live == 0 ]]; then
        database "$pg_bin/pg_ctl" -w -D /scratch/db -l /run/pg/server.log \
            -o "-h '' -k /run/pg -c shared_buffers=32MB -c max_connections=32 -c jit=off" start
        pg_live=1
        echo GUEST_PG_UP
    fi
}
stop_db() {
    if [[ $pg_live == 1 ]]; then
        database "$pg_bin/pg_ctl" -D /scratch/db -w -m fast stop || return 1
        pg_live=0
        echo GUEST_PG_DOWN
    fi
}
# Bash waits on child PIDs. Only the known guest processes can be signalled.
stop_service() {
    local pid=$1
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        for _ in {1..100}; do
            kill -0 "$pid" 2>/dev/null || break
            sleep .1
        done
        kill -KILL "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
}
finish() {
    local rc=$?
    trap - EXIT
    set +e
    stop_service "$app"
    stop_service "$smtp"
    stop_service "$sink"
    stop_db || rc=1
    sync
    mount -o remount,ro / || rc=1
    echo "GUEST_STAGE_EXIT=$rc"
    python3 -B /stage/guest.py stop
    exit "$rc"
}
app=''
smtp=''
sink=''
trap finish EXIT
uname -sm
python3 -B guest.py network
sha256sum -c SHA256SUMS
(
    cd postgres-packages
    sha256sum -c SHA256SUMS
)
if [[ ! -f /opt/pg/.packages ]] || ! cmp -s postgres-packages/SHA256SUMS /opt/pg/.packages; then
    mkdir -p /opt/pg
    for package in postgres-packages/*.deb; do dpkg-deb -x "$package" /opt/pg; done
    cp postgres-packages/SHA256SUMS /opt/pg/.packages
fi

install -d -m 755 -o root /scratch
install -d -m 755 -o daemon -g daemon /run/pg
install -d -m 700 -o daemon -g daemon /scratch/db
install -d -m 700 -o www-data -g www-data /run/api /scratch/files
install -d -m 700 -o nobody -g nogroup /run/mail
install -d -m 700 -o root /scratch/identity
database "$pg_bin/postgres" --version
if [[ ! -s /scratch/db/PG_VERSION ]]; then
    (umask 077; openssl rand -hex 32 > /run/pg/bootstrap)
    chown daemon:daemon /run/pg/bootstrap
    database "$pg_bin/initdb" -D /scratch/db -L "$pg_share" --username=daemon \
        -E UTF8 --locale=C --auth-local=peer --auth-host=scram-sha-256 \
        --pwfile=/run/pg/bootstrap --no-instructions
fi
start_db
sql() {
    database "$pg_bin/psql" -X -v ON_ERROR_STOP=1 -qAt -h /run/pg -d postgres "$@"
}
[[ -z "$(sql -c 'SHOW listen_addresses')" ]]
if [[ $(sql -c "SELECT count(*) FROM pg_roles WHERE rolname='www-data'") != 1 ]]; then
    sql -c 'CREATE ROLE "www-data" LOGIN'
fi
if [[ $(sql -c "SELECT count(*) FROM pg_database WHERE datname='rustforge'") != 1 ]]; then
    sql -c 'CREATE DATABASE rustforge OWNER "www-data"'
fi
echo "GUEST_PEER_ONLY"
if [[ ! -s /scratch/identity/jwt ]]; then
    (umask 077; openssl rand -hex 32 > /scratch/identity/jwt)
fi
(umask 077; openssl rand -hex 32 > /run/mail/password)
install -m 400 -o www-data /scratch/identity/jwt /run/api/jwt
install -m 400 -o www-data /run/mail/password /run/api/smtp
chown nobody:nogroup /run/mail/password
for ext in pem key; do
    install -m 400 -o nobody "smtp.$ext" "/run/mail/smtp.$ext"
    install -m 400 -o www-data "app.$ext" "/run/api/app.$ext"
done

run_as nobody python3 -B -u /stage/guest.py mailbox &
sink=$!
run_as nobody /stage/rf-transport relay --smtp-starttls --listen 127.0.0.1:2525 \
    --target 127.0.0.1:3025 --cert /run/mail/smtp.pem --key /run/mail/smtp.key &
smtp=$!
start_api() {
    run_as www-data APP_ENV=production HOST=0.0.0.0 PORT=8443 RUST_LOG=warn,reference_app=info \
        RF_TLS_CERT_FILE=/run/api/app.pem RF_TLS_KEY_FILE=/run/api/app.key \
        RF_STORAGE_ROOT=/scratch/files JWT_SECRET_FILE=/run/api/jwt \
        DATABASE_URL='postgresql://www-data@localhost/rustforge?host=%2Frun%2Fpg&sslmode=disable' \
        PGOPTIONS='-c statement_timeout=15s -c lock_timeout=5s' \
        SMTP_HOST=127.0.0.1 SMTP_PORT=2525 SMTP_ENCRYPTION=starttls SMTP_USER=stage \
        SMTP_PASS_FILE=/run/api/smtp SMTP_CA_FILE=/stage/ca.pem MAIL_FROM=staging@rustforge.test \
        /stage/reference-app &
    app=$!
    for _ in {1..120}; do
        for pid in "$app" "$smtp" "$sink"; do kill -0 "$pid"; done
        if [[ $(/stage/rf-transport get --peer 127.0.0.1:8443 --ca /stage/ca.pem \
            --path /health/ready --status 2>/dev/null) == 200 ]]; then
            echo GUEST_HTTPS_READY
            return
        fi
        sleep .25
    done
    echo GUEST_READY_TIMEOUT >&2
    exit 1
}
start_api
while true; do
    if IFS= read -r -t 3 command < /dev/ttyAMA0; then
        case "$command" in
            status) echo "GUEST_STATUS pg=$pg_live" ;;
            pause-db) stop_db ;;
            resume-db) start_db ;;
            restart-app) stop_service "$app"; app=''; start_api ;;
            stop) exit 0 ;;
        esac
    fi
    for pid in "$app" "$smtp" "$sink"; do kill -0 "$pid"; done
done
