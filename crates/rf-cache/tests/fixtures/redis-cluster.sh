#!/usr/bin/env bash
# Start a disposable loopback cluster with three masters and three replicas.
set -eu -o pipefail
work="$(mktemp -d)"
children=()
cleanup() {
    for pid in "${children[@]}"; do kill "$pid" 2>/dev/null || :; done
    for pid in "${children[@]}"; do wait "$pid" 2>/dev/null || :; done
    rm -rf "$work"
}
trap cleanup EXIT
read -r -a ports <<<"$(python3 - <<'PY'
import random
import socket

for start in random.sample(range(18000, 27500), 256):
    sockets = []
    try:
        for offset in [*range(6), *range(10000, 10006)]:
            sock = socket.socket()
            sockets.append(sock)
            sock.bind(('127.0.0.1', start + offset))
    except OSError:
        continue
    finally:
        for sock in sockets:
            sock.close()
    print(*range(start, start + 6))
    break
else:
    raise SystemExit('Failed to find a free Redis Cluster port range')
PY
)"
nodes=()
for port in "${ports[@]}"; do
    mkdir "$work/$port"
    redis-server --port "$port" --bind 127.0.0.1 --protected-mode yes \
        --cluster-enabled yes --cluster-config-file nodes.conf --cluster-node-timeout 1000 \
        --cluster-announce-ip 127.0.0.1 --cluster-announce-port "$port" \
        --cluster-announce-bus-port "$((port + 10000))" --dir "$work/$port" \
        --save "" --appendonly no > "$work/$port/server.log" 2>&1 &
    children+=("$!")
    nodes+=("127.0.0.1:$port")
done
for port in "${ports[@]}"; do
    for attempt in {1..100}; do
        if test "$(redis-cli -p "$port" ping 2>/dev/null)" = PONG; then break; fi
        sleep .1
    done
    test "$(redis-cli -p "$port" ping)" = PONG
done
redis-cli --cluster create "${nodes[@]}" --cluster-replicas 1 --cluster-yes
for attempt in {1..100}; do
    ready=1
    for port in "${ports[@]}"; do
        if ! redis-cli -p "$port" cluster info | grep -q 'cluster_state:ok'; then ready=0; fi
    done
    if test "$ready" = 1; then break; fi
    sleep .1
done
test "$ready" = 1
RF_REDIS_CLUSTER_TEST_NODES="$(IFS=,; printf '%s' "${nodes[*]}")"
export RF_REDIS_CLUSTER_TEST_NODES
"$@"
