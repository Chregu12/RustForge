#!/usr/bin/env bash
set -euo pipefail

RF_HTTP_MTLS_FIXTURE_GROUP=${RF_HTTP_MTLS_FIXTURE_GROUP:-MLKEM768}
case "$RF_HTTP_MTLS_FIXTURE_GROUP" in
    MLKEM768|MLKEM1024) ;;
    *) echo "Expected MLKEM768 or MLKEM1024" >&2; exit 1 ;;
esac
export RF_HTTP_MTLS_FIXTURE_GROUP

work=$(mktemp -d)
pid=
cleanup() {
    if test -n "$pid"; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
    rm -r "$work"
}
trap cleanup EXIT

port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
export RF_HTTP_MTLS_FIXTURE_DIR="$work"
export RF_HTTP_MTLS_FIXTURE_ORIGIN="https://127.0.0.1:$port"

# RSA fixtures are generated for this invocation and remain in the private
# test directory. No certificates are installed in the host trust store.
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -sha256 -subj /CN=RustForgeFixtureCA \
    -keyout "$work/ca.key" -out "$work/ca.pem" > "$work/ca.log" 2>&1
for role in server client; do
    openssl req -newkey rsa:2048 -nodes -subj "/CN=RustForgeFixture-$role" \
        -keyout "$work/$role.key" -out "$work/$role.csr" > "$work/$role.log" 2>&1
done
cat > "$work/server.ext" <<'EXT'
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1
EXT
cat > "$work/client.ext" <<'EXT'
basicConstraints=CA:FALSE
keyUsage=digitalSignature
extendedKeyUsage=clientAuth
EXT
for role in server client; do
    openssl x509 -req -in "$work/$role.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" \
        -CAcreateserial -days 1 -sha256 -extfile "$work/$role.ext" -out "$work/$role.pem" >> "$work/$role.log" 2>&1
done
openssl pkcs12 -export -in "$work/client.pem" -inkey "$work/client.key" \
    -certfile "$work/ca.pem" -passout pass:fixture-only -out "$work/client.p12"

printf 'HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 12\r\n\r\nmtls fixture' > "$work/ok"
printf 'HTTP/1.0 302 Found\r\nLocation: https://localhost:%s/ok\r\nContent-Length: 0\r\n\r\n' "$port" > "$work/redirect"
printf 'HTTP/1.0 302 Found\r\nLocation: /ok\r\nContent-Length: 0\r\n\r\n' > "$work/local"

openssl_bin=$(command -v openssl)
(
    cd "$work"
    exec "$openssl_bin" s_server -accept "127.0.0.1:$port" -cert server.pem -key server.key \
        -tls1_3 -groups "$RF_HTTP_MTLS_FIXTURE_GROUP" -alpn http/1.1 -CAfile ca.pem -Verify 1 -verify_return_error -HTTP -quiet </dev/null
) > "$work/server-output.log" 2>&1 &
pid=$!
python3 - "$port" <<'PY'
import socket
import sys
import time
for _ in range(100):
    try:
        with socket.create_connection(("127.0.0.1", int(sys.argv[1])), timeout=0.01):
            break
    except OSError:
        time.sleep(0.02)
else:
    raise SystemExit("local TLS fixture failed to start")
PY
cargo test --locked -p rf-http-client --test transport_options -- --ignored --exact \
    mutual_tls_uses_private_trust_and_keeps_client_credentials_in_their_origin
