#!/usr/bin/env bash
# Exercise the reference HTTP API against a disposable database.
# Native mode runs the shared Python suite against SQLite or a disposable
# PostgreSQL database selected with SMOKE_DATABASE_URL.
# SMOKE_CONTAINER=1 builds and tests the Compose deployment in an isolated project.
# APP_IMAGE selects the image tag. Builds default to a temporary tag.
# SMOKE_BUILD=0 reuses the configured deployment image. SMOKE_COMPOSE_OVERRIDE
# overrides the test project's Compose settings, for example to use disposable bind mounts.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ "${SMOKE_CONTAINER:-0}" != 1 ]]; then
    if [[ -z "${SMOKE_BINARY:-}" ]]; then
        cargo build --locked --release -p reference-app --manifest-path "$root/Cargo.toml"
    fi
    binary="${SMOKE_BINARY:-${CARGO_TARGET_DIR:-$root/target}/release/reference-app}"
    exec python3 "$root/scripts/reference-app-e2e.py" --binary "$binary"
fi

port="${SMOKE_PORT:-3838}"
startup_timeout="${SMOKE_WAIT:-60}"
if ! [[ "$port" =~ ^[1-9][0-9]{0,4}$ ]] || ((port > 65535)); then
    echo "SMOKE_PORT must be between 1 and 65535" >&2
    exit 1
fi
if ! [[ "$startup_timeout" =~ ^[1-9][0-9]{0,2}$ ]]; then
    echo "SMOKE_WAIT must be between 1 and 999 seconds" >&2
    exit 1
fi
work="$(mktemp -d "${TMPDIR:-/tmp}/rustforge-smoke.XXXXXX")"
work="$(cd "$work" && pwd -P)"
probe=(python3 -B "$root/scripts/reference-compose.py")
project="rustforge-smoke-$(openssl rand -hex 5)"
build_image="${SMOKE_BUILD:-1}"
test_image=""
if [[ "$build_image" == 1 && -z "${APP_IMAGE:-}" ]]; then
    test_image="rustforge/reference-app:$project"
    export APP_IMAGE="$test_image"
fi
compose=(docker compose --project-name "$project" --file "$root/examples/reference-app/docker-compose.yml")
if [[ -n "${SMOKE_COMPOSE_OVERRIDE:-}" ]]; then
    compose+=(--file "$SMOKE_COMPOSE_OVERRIDE")
fi
response="$work/response.json"
headers="$work/headers"

cleanup() {
    local status=$?
    trap - EXIT
    if [[ "$status" != 0 ]]; then
        "${compose[@]}" logs --tail=50 app postgres >&2 || true
    fi
    "${compose[@]}" down --volumes >&2 || true
    if [[ -n "$test_image" ]]; then
        docker image rm "$test_image" >/dev/null 2>&1 || true
    fi
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT

export APP_PORT="$port" RF_REFERENCE_DIR="$work/private"
"${probe[@]}" init --restore-test
RF_TRANSPORT_BIN="$("${probe[@]}" client)"
export RF_TRANSPORT_BIN
cert="$RF_REFERENCE_DIR/ca.pem"
if [[ "$build_image" == 1 ]]; then
    "${compose[@]}" build --build-arg "CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}" app
fi

wait_for_readiness() {
    local deadline=$((SECONDS + startup_timeout))
    while ((SECONDS < deadline)); do
        if "$RF_TRANSPORT_BIN" get --ca "$cert" --peer "127.0.0.1:$port" >/dev/null 2>&1; then
            return
        fi
        sleep 0.2
    done
    echo "Reference API failed to become ready" >&2
    return 1
}

start() {
    "${compose[@]}" up -d --no-build
    wait_for_readiness
}

container_id() {
    "${compose[@]}" ps --all --quiet "$1"
}

stop() {
    local app_id exit_code
    app_id="$(container_id app)"
    "${compose[@]}" stop app
    exit_code="$(docker inspect --format '{{.State.ExitCode}}' "$app_id")"
    if [[ "$exit_code" != 0 ]]; then
        echo "Reference container exited with status $exit_code after SIGTERM" >&2
        return 1
    fi
}

expect() {
    local expected="$1" method="$2" path="$3" actual
    shift 3
    actual="$("${probe[@]}" request --port "$port" --output "$response" --headers "$headers" \
        "$method" "$path" "$@")"
    if [[ "$actual" != "$expected" ]]; then
        echo "$method ${path%%\?*} returned $actual, expected $expected" >&2
        return 1
    fi
}

send_json() {
    local expected="$1" method="$2" path="$3" body="$4"
    shift 4
    expect "$expected" "$method" "$path" --header 'Content-Type: application/json' --data "$body" "$@"
}

start
original_app_id="$(container_id app)"
image="$(docker inspect --format '{{.Image}}' "$original_app_id")"
if [[ "${APP_IMAGE:-}" == sha256:* && "$image" != "$APP_IMAGE" ]]; then
    echo "Reference container does not use the selected image" >&2
    exit 1
fi
if [[ -n "${SMOKE_IMAGE_PLATFORM:-}" ]]; then
    platform="$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$image")"
    if [[ "$platform" != "$SMOKE_IMAGE_PLATFORM" ]]; then
        echo "Reference image platform is $platform, expected $SMOKE_IMAGE_PLATFORM" >&2
        exit 1
    fi
fi
expect 200 GET /health/live
expect 200 GET /health/ready
jq -e '.checks[] | select(.name == "database" and .status == "healthy")' "$response" >/dev/null
expect 200 GET /metrics
expect 200 GET /posts
grep -qi '^x-trace-id:' "$headers"
grep -qi '^x-content-type-options: nosniff' "$headers"
expect 401 GET /me
expect 401 GET /me --header 'Authorization: Bearer invalid-token'
send_json 401 POST /posts '{'
send_json 422 POST /auth/register '{"email":"not-an-email","password":"short"}'

password='smoke-test-long-password'
owner="owner-$project@example.com"
visitor="visitor-$project@example.com"
owner_credentials="$(jq -nc --arg email "$owner" --arg password "$password" '{email:$email,password:$password}')"
visitor_credentials="$(jq -nc --arg email "$visitor" --arg password "$password" '{email:$email,password:$password}')"
send_json 201 POST /auth/register "$owner_credentials"
owner_id="$(jq -er '.id | select(type == "number" and . > 0)' "$response")"
jq -e 'has("password_hash") | not' "$response" >/dev/null
send_json 409 POST /auth/register "$owner_credentials"
send_json 201 POST /auth/register "$visitor_credentials"
send_json 401 POST /auth/login "{\"email\":\"$owner\",\"password\":\"invalid\"}"
send_json 200 POST /auth/login "$owner_credentials"
owner_auth="Authorization: Bearer $(jq -er '.token' "$response")"
grep -qi '^cache-control: no-store' "$headers"
send_json 200 POST /auth/login "$visitor_credentials"
visitor_auth="Authorization: Bearer $(jq -er '.token' "$response")"
expect 200 GET /me --header "$owner_auth"
jq -e --argjson id "$owner_id" '.user_id == $id' "$response" >/dev/null
expect 200 GET /metrics
grep -q '^http_requests_total{' "$response"

send_json 422 POST /posts '{"title":"","body":"invalid"}' --header "$owner_auth"
send_json 201 POST /posts '{"title":"First draft","body":"Release verification"}' --header "$owner_auth"
post_id="$(jq -er '.id | select(type == "number" and . > 0)' "$response")"
expect 200 GET "/posts/$post_id"
jq -e '.title == "First draft"' "$response" >/dev/null
send_json 404 PUT "/posts/$post_id" '{"title":"Other author","body":"Forbidden"}' --header "$visitor_auth"
expect 404 DELETE "/posts/$post_id" --header "$visitor_auth"
send_json 200 PUT "/posts/$post_id" '{"title":"Published","body":"Release verification"}' --header "$owner_auth"
jq -e '.title == "Published"' "$response" >/dev/null
expect 200 GET "/posts?after=$((post_id - 1))"
jq -e --argjson id "$post_id" 'any(.[]; .id == $id and .title == "Published")' "$response" >/dev/null

printf '%s' 'rustforge upload verification' > "$work/upload.txt"
expect 401 POST /upload --upload "$work/upload.txt"
expect 400 POST /upload --header "$owner_auth" --other
# The limit applies to file bytes, excluding the multipart envelope.
dd if=/dev/zero of="$work/limit.bin" bs=1048576 count=2 2>/dev/null
expect 201 POST /upload --header "$owner_auth" --upload "$work/limit.bin"
printf x >> "$work/limit.bin"
expect 413 POST /upload --header "$owner_auth" --upload "$work/limit.bin"
expect 201 POST /upload --header "$owner_auth" --upload "$work/upload.txt"
upload_path="$(jq -er --arg id "$owner_id" '.path | select(test("^uploads/" + $id + "/[a-f0-9-]+$"))' "$response")"

stop
# A new container must read the same data from the configured storage.
"${compose[@]}" rm --force app
start
expect 200 GET "/posts/$post_id"
jq -e '.title == "Published"' "$response" >/dev/null
expect 200 GET /me --header "$owner_auth"
new_app_id="$(container_id app)"
[[ "$new_app_id" != "$original_app_id" ]]
"${compose[@]}" exec -T app cat "/var/lib/rustforge/$upload_path" > "$work/persisted-upload.txt"
cmp "$work/upload.txt" "$work/persisted-upload.txt"
original_db_id="$(container_id postgres)"
"${compose[@]}" stop postgres
expect 200 GET /health/live
expect 503 GET /health/ready
jq -e '.checks[] | select(.name == "database" and .status == "unhealthy")' "$response" >/dev/null
"${compose[@]}" rm --force postgres
"${compose[@]}" up -d --wait --wait-timeout "$startup_timeout" postgres
[[ "$(container_id postgres)" != "$original_db_id" ]]
wait_for_readiness
[[ "$(container_id app)" == "$new_app_id" ]]
expect 200 GET "/posts/$post_id"
jq -e '.title == "Published"' "$response" >/dev/null

postgres_command() {
    "${compose[@]}" exec -T postgres sh -eu -c '
        export PGUSER=postgres
        # Administrative commands may need longer than the application query limit.
        export PGOPTIONS="-c statement_timeout=120s"
        tool="$1"
        shift
        exec "$tool" --host=/var/run/postgresql --no-password "$@"
    ' sh "$@"
}

# Restore the quiescent test data into a new database and a separate storage root.
postgres_command pg_dump --format=custom --dbname=rustforge > "$work/database.dump"
"${compose[@]}" exec -T app tar -C /var/lib/rustforge -cf - uploads > "$work/uploads.tar"
postgres_command createdb --owner=rf_app rustforge_restore
postgres_command pg_restore --exit-on-error --single-transaction --role=rf_app --no-owner --no-acl --dbname=rustforge_restore \
    < "$work/database.dump"
"${compose[@]}" exec -T app sh -eu -c '
    mkdir -m 700 /var/lib/rustforge/restore
    tar -C /var/lib/rustforge/restore -xf -
' < "$work/uploads.tar"

stop
cat > "$work/restore.yml" <<'YAML'
services:
  app:
    environment:
      RF_STORAGE_ROOT: /var/lib/rustforge/restore
secrets:
  db_url:
    file: "${RF_REFERENCE_DIR:?}/db-url-restore"
YAML
compose+=(--file "$work/restore.yml")
"${compose[@]}" up -d --no-deps --no-build --force-recreate app
wait_for_readiness
expect 200 GET "/posts/$post_id"
jq -e '.title == "Published"' "$response" >/dev/null
send_json 200 POST /auth/login "$owner_credentials"
restored_owner_auth="Authorization: Bearer $(jq -er '.token' "$response")"
expect 200 GET /me --header "$restored_owner_auth"
"${compose[@]}" exec -T app cat "/var/lib/rustforge/restore/$upload_path" > "$work/restored-upload.txt"
cmp "$work/upload.txt" "$work/restored-upload.txt"
expect 204 DELETE "/posts/$post_id" --header "$restored_owner_auth"
expect 404 GET "/posts/$post_id"
stop
echo "RustForge Compose E2E passed (verified ML-KEM HTTPS and PostgreSQL, auth, validation, CRUD, uploads, persistence, replacement, recovery, backup and restore, SIGTERM)"

if [[ "${SMOKE_STAGING:-0}" == 1 ]]; then
    python3 -B "$root/scripts/staging-e2e.py" --image "${APP_IMAGE:?Select the test image}"
fi
