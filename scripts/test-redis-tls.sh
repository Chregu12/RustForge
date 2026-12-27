#!/usr/bin/env bash
# Exercise cache, independent Pub/Sub connections and a dispatching worker.
# The certificate and ephemeral Redis are confined to this Linux test.
set -euo pipefail
cargo test --locked --lib -p rf-cache --features redis-tls --no-run
cargo test --locked -p rf-queue --features redis-tls --test redis_class_routing --no-run
fixture=$(mktemp -d)
fixture=$(cd "$fixture" && pwd -P)
container=""
cleanup() {
    if [[ -n "$container" ]]; then
        docker stop -t 2 "$container" >/dev/null || true
    fi
    rm -rf -- "$fixture"
}
trap cleanup EXIT
mkdir "$fixture/server" "$fixture/empty"
cat > "$fixture/server/openssl.cnf" <<'TLS'
openssl_conf = openssl_init
[openssl_init]
ssl_conf = ssl_configuration
[ssl_configuration]
system_default = strict
[strict]
Groups = MLKEM768
MinProtocol = TLSv1.3
TLS
python3 -B scripts/db_tls_fixture.py "$fixture" --loopback-ip
# Keep the signing keys and wrong trust anchor out of the Redis mount.
cp "$fixture/server.key" "$fixture/server/key.pem"
cp "$fixture/server.crt" "$fixture/server/cert.pem"
cp "$fixture/fixture-ca.pem" "$fixture/server/ca.pem"
# The parent directory is private. Redis runs as a non-root user in the container.
chmod 755 "$fixture/server"
chmod 644 "$fixture/server/ca.pem" "$fixture/server/key.pem" "$fixture/server/cert.pem" "$fixture/server/openssl.cnf"
container=$(docker run -d --rm --memory 128m --cpus 0.5 -p 127.0.0.1::6379 \
    --env OPENSSL_CONF=/certs/openssl.cnf \
    --mount "type=bind,source=$fixture/server,target=/certs,readonly" \
    redis:7-alpine@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe \
    redis-server --port 0 --tls-port 6379 --tls-protocols TLSv1.3 \
    --tls-cert-file /certs/cert.pem --tls-key-file /certs/key.pem \
    --tls-ca-cert-file /certs/ca.pem --tls-auth-clients no --save "" --appendonly no)
address=$(docker port "$container" 6379/tcp)
for attempt in {1..30}; do
    if docker exec "$container" redis-cli --tls --cacert /certs/ca.pem ping | grep -q PONG; then
        break
    fi
    if [[ $attempt == 30 ]]; then
        docker logs "$container" >&2
        exit 1
    fi
    sleep 1
done
# Prove that the server both accepts the required group and independently
# rejects clients limited to classical and hybrid key exchange.
for group in MLKEM768 X25519 X25519MLKEM768; do
    if openssl s_client -brief -tls1_3 -groups "$group" -connect "$address" \
        -verify_ip 127.0.0.1 -CAfile "$fixture/server/ca.pem" -verify_return_error \
        </dev/null >"$fixture/client.log" 2>&1; then
        [[ "$group" == MLKEM768 ]] || { echo "Redis accepted $group" >&2; exit 1; }
        grep -Fq 'Verification: OK' "$fixture/client.log"
    else
        if [[ "$group" == MLKEM768 ]] || ! grep -qi "handshake failure" "$fixture/client.log"; then
            cat "$fixture/client.log" >&2
            exit 1
        fi
    fi
done
export RF_CACHE_TEST_REDIS_URL="rediss://$address/4"
export RF_QUEUE_TEST_REDIS_URL="rediss://$address/5"
export SSL_CERT_DIR="$fixture/empty"
export SSL_CERT_FILE="$fixture/server/ca.pem"
for test_name in redis::tests::test_redis_basic_operations pubsub::tests::test_pubsub_publish_subscribe_roundtrip; do
    bash scripts/run-required-test.sh --lib -p rf-cache --features redis-tls \
        -- --ignored --exact "$test_name"
done
bash scripts/run-required-test.sh -p rf-queue --features redis-tls --test redis_class_routing \
    -- --ignored --exact named_route_pushes_to_a_redis_worker
# The same endpoint must no longer work when the private test CA is absent.
expect_certificate_rejection() {
    if SSL_CERT_FILE="$fixture/wrong-ca.pem" cargo test --locked "$@" >"$fixture/rejected.log" 2>&1; then
        echo "Redis accepted the untrusted certificate" >&2
        exit 1
    fi
    if ! grep -Eiq 'certificate verify failed|certificate validation failed|self.signed certificate|invalid peer certificate|unknownissuer|unknown issuer' "$fixture/rejected.log"; then
        cat "$fixture/rejected.log" >&2
        exit 1
    fi
}
expect_certificate_rejection --lib -p rf-cache --features redis-tls \
    -- --ignored --exact redis::tests::test_redis_basic_operations
expect_certificate_rejection -p rf-queue --features redis-tls --test redis_class_routing \
    -- --ignored --exact named_route_pushes_to_a_redis_worker
echo "Cache and queue clients rejected Redis after removal of its test CA"
