#!/usr/bin/env bash
# Start disposable Redis and Sentinel processes on loopback only.
set -euo pipefail
work="$(mktemp -d)"
children=()
cleanup() {
    for pid in "${children[@]}"; do kill "$pid" 2>/dev/null || :; done
    for pid in "${children[@]}"; do wait "$pid" 2>/dev/null || :; done
    rm -rf "$work"
}
trap cleanup EXIT
read -r primary replica sentinel_a sentinel_b sentinel_c <<<"$(python3 - <<'PY'
import socket
ports = [socket.socket() for i in range(5)]
for port in ports:
    port.bind(('127.0.0.1', 0))
print(*(port.getsockname()[1] for port in ports))
PY
)"
wait_ping() {
    for attempt in {1..80}; do
        if test "$(redis-cli -p "$1" ping 2>/dev/null)" = PONG; then return; fi
        sleep .1
    done
    echo "Redis port $1 did not start" >&2
    return 1
}
launch_redis() {
    local port=$1
    shift
    mkdir "$work/$port"
    redis-server --bind 127.0.0.1 --port "$port" --protected-mode yes --save "" \
        --appendonly no --dir "$work/$port" "$@" > "$work/$port/server.log" 2>&1 &
    children+=("$!")
    wait_ping "$port"
}
launch_redis "$primary"
export RF_REVERB_TEST_REDIS_ADDR="127.0.0.1:$primary"
cargo test --locked -p rf-broadcast --features pusher,redis-backend --test scaled_reverb \
    -- --ignored --exact independent_reverb_nodes_share_presence_and_expire_a_crashed_node

launch_redis "$replica" --replicaof 127.0.0.1 "$primary"
for port in "$sentinel_a" "$sentinel_b" "$sentinel_c"; do
    mkdir "$work/$port"
    cat > "$work/$port/sentinel.conf" <<CONF
bind 127.0.0.1
port $port
protected-mode yes
dir "$work/$port"
sentinel monitor reverb-fixture 127.0.0.1 $primary 2
sentinel down-after-milliseconds reverb-fixture 1000
sentinel failover-timeout reverb-fixture 10000
sentinel parallel-syncs reverb-fixture 1
CONF
    redis-sentinel "$work/$port/sentinel.conf" > "$work/$port/server.log" 2>&1 &
    children+=("$!")
    wait_ping "$port"
done
for attempt in {1..80}; do
    alive="$(redis-cli -p "$sentinel_a" sentinel ckquorum reverb-fixture)"
    replication="$(redis-cli -p "$replica" info replication)"
    if [[ "$alive" == OK* ]] && [[ "$replication" == *master_link_status:up* ]]; then break; fi
    sleep .25
done
[[ "$alive" == OK* ]]
[[ "$replication" == *master_link_status:up* ]]
export RF_REVERB_TEST_SENTINELS="127.0.0.1:$sentinel_a,127.0.0.1:$sentinel_b,127.0.0.1:$sentinel_c"
cargo test --locked -p rf-broadcast --features pusher,redis-sentinel --test scaled_reverb \
    -- --ignored --exact reverb_clients_rejoin_after_sentinel_promotes_a_primary
