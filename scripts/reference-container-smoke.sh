#!/usr/bin/env bash
# Test the final runtime image with no host ports and a disposable volume.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
backend=default
if [[ "${1:-}" == "--postgres" ]]; then
    backend=postgres-local
    shift
fi
if (( $# > 1 )); then
    echo "Usage: $0 [--postgres] [local-image]" >&2
    exit 2
fi

work="$(mktemp -d)"
container=""
volume=""
postgres=""
network=""
cleanup() {
    if [[ -n "$container" ]]; then
        docker rm -f "$container" >/dev/null || true
    fi
    if [[ -n "$postgres" ]]; then
        docker rm -fv "$postgres" >/dev/null || true
    fi
    if [[ -n "$network" ]]; then
        docker network rm "$network" >/dev/null || true
    fi
    if [[ -n "$volume" ]]; then
        docker volume rm "$volume" >/dev/null
    fi
    rm -f "$work/image"
    rmdir "$work"
}
trap cleanup EXIT

docker compose -f examples/reference-app/docker-compose.yml config --quiet
if (( $# == 1 )); then
    docker image inspect --format '{{.Id}}' "$1" > "$work/image"
else
    docker build --build-arg "RF_BUILD=$backend" --iidfile "$work/image" -f examples/reference-app/Dockerfile .
fi
JWT_SECRET="$(openssl rand -hex 32)"
export JWT_SECRET
volume="$(docker volume create)"
DATABASE_URL=/app/data/blog.db
if [[ "$backend" == "postgres-local" ]]; then
    # Private bridge with no published ports or external routing.
    network="$(docker network create --internal "rf-check-$(openssl rand -hex 8)")"
    POSTGRES_PASSWORD="$(openssl rand -hex 24)"
    export POSTGRES_PASSWORD
    postgres="$(docker run --detach --network "$network" --network-alias db \
        --env POSTGRES_PASSWORD --env POSTGRES_USER=rf_check --env POSTGRES_DB=blog \
        postgres:16-bookworm)"
    for _ in {1..60}; do
        if docker exec "$postgres" pg_isready -h 127.0.0.1 -U rf_check -d blog >/dev/null; then break; fi
        sleep 1
    done
    docker exec "$postgres" pg_isready -h 127.0.0.1 -U rf_check -d blog >/dev/null
    DATABASE_URL="postgres://rf_check:$POSTGRES_PASSWORD@db:5432/blog"
    unset POSTGRES_PASSWORD
fi
export DATABASE_URL
start_instance() {
    container="$(docker run --detach --network "${network:-none}" --read-only \
        --tmpfs /tmp:rw,mode=1777 --volume "$volume:/app/data" \
        --env JWT_SECRET --env APP_ENV=production --env MAIL_MAILBOX=/app/data/mailbox \
        --env DATABASE_URL --env RF_STORAGE_ROOT=/app/data/storage \
        "$(cat "$work/image")")"

    for _ in {1..60}; do
        state="$(docker inspect --format '{{.State.Status}} {{.State.Health.Status}}' "$container")"
        case "$state" in
            "running healthy") break ;;
            "running starting") sleep 1 ;;
            *) echo "Unexpected reference container state $state" >&2; exit 1 ;;
        esac
    done
    [[ "$state" == "running healthy" ]]
    [[ "$(docker exec "$container" id -u)" != "0" ]]
}

stop_instance() {
    docker stop --time 20 "$container" >/dev/null
    [[ "$(docker inspect --format '{{.State.ExitCode}}' "$container")" == "0" ]]
    docker rm "$container" >/dev/null
    container=""
}

start_instance
docker exec "$container" curl --fail --silent http://127.0.0.1:3000/health/live
echo
# Use only the container's own network namespace and file mailbox.
url="$(docker exec "$container" sh -ec '
    registration() {
        curl --silent --show-error --max-time 15 --output /dev/null --write-out "%{http_code}" \
            --header "Content-Type: application/json" \
            --data "{\"email\":\"image-check@example.com\",\"password\":\"temporary-local-fixture\"}" \
            http://127.0.0.1:3000/auth/register
    }
    test "$(registration)" = 201
    test "$(registration)" = 409
    rejection=$(curl --silent --show-error --http1.1 --max-time 5 \
        --form "file=hello" --dump-header - --output /dev/null http://127.0.0.1:3000/upload)
    echo "$rejection" | grep -qi "^HTTP/1.1 401 "
    echo "$rejection" | grep -qi "^connection: close"
    token=$(curl --fail --silent --show-error --max-time 15 \
        --header "Content-Type: application/json" \
        --data "{\"email\":\"image-check@example.com\",\"password\":\"temporary-local-fixture\"}" \
        http://127.0.0.1:3000/auth/login | sed -n "s/.*\"token\":\"\([^\"]*\)\".*/\1/p")
    test -n "$token"
    printf "round-trip" >/tmp/test.txt
    url=$(curl --fail --silent --show-error --max-time 5 \
        --header "Authorization: Bearer $token" --form "file=@/tmp/test.txt" \
        http://127.0.0.1:3000/upload | sed -n "s|.*\"storage_url\":\"\(/storage/[0-9]*\)\".*|\1|p")
    test -n "$url"
    test "$(curl --fail --silent --show-error --max-time 5 \
        --header "Authorization: Bearer $token" "http://127.0.0.1:3000$url")" = "round-trip"
    for i in 1 2 3 4 5 6 7 8 9 10; do
        set -- /app/data/mailbox/*.eml
        if test -f "$1"; then break; fi
        sleep 1
    done
    test "$#" = 1
    grep -q "image-check@example.com" "$1"
    test "$(curl --fail --silent --max-time 5 http://127.0.0.1:3000/posts)" = "[]"
    curl --fail --silent --max-time 5 http://127.0.0.1:3000/metrics > /tmp/scrape
    grep -Fxq "http_requests_total{method=\"GET\",path=\"/storage/{id}\",status=\"200\"} 1" /tmp/scrape
    grep -Fxq "http_requests_total{method=\"POST\",path=\"/upload\",status=\"401\"} 1" /tmp/scrape
    if grep -Fq "$url" /tmp/scrape; then exit 1; fi
    printf "%s" "$url"
')"
stop_instance
if [[ "$backend" == "postgres-local" ]]; then
    test "$(docker exec "$postgres" psql -U rf_check -d blog -Atc 'SELECT count(*) FROM files')" = 1
fi

# The replacement has a new writable /tmp and the same application data.
start_instance
unset JWT_SECRET
docker exec --env CHECK_PATH="$url" "$container" sh -ec '
    token=$(curl --fail --silent --show-error --max-time 15 \
        --header "Content-Type: application/json" \
        --data "{\"email\":\"image-check@example.com\",\"password\":\"temporary-local-fixture\"}" \
        http://127.0.0.1:3000/auth/login | sed -n "s/.*\"token\":\"\([^\"]*\)\".*/\1/p")
    test -n "$token"
    test "$(curl --fail --silent --show-error --max-time 5 \
        --header "Authorization: Bearer $token" "http://127.0.0.1:3000$CHECK_PATH")" = "round-trip"
    set -- /app/data/mailbox/*.eml
    test "$#" = 1
    grep -q "image-check@example.com" "$1"
'
stop_instance
echo "Reference image ($backend) passed health, signup, upload rejection, file round trip, mail, posts, metrics, shutdown and container replacement checks"
