#!/usr/bin/env bash
# Run inside the disposable Debian VM. Pass the guest-native rf-sail binary.
set -euo pipefail

if [[ $# -ne 1 ]]; then
    printf 'Usage: %s /path/to/rf-sail\n' "$0" >&2
    exit 2
fi
sail=$(realpath -e -- "$1")
[[ -x "$sail" ]]

workspace=$(mktemp -d)
upstream=
cleanup() {
    "$sail" route --file "$workspace/Sail.routes.toml" stop >/dev/null 2>&1 || true
    touch "$workspace/stop-upstream"
    if [[ -n "$upstream" ]]; then
        wait "$upstream" || true
    fi
    rm -rf -- "$workspace"
}
trap cleanup EXIT
cat > "$workspace/Sail.vm.toml" <<'TOML'
box_name = "debian/bookworm64"
memory = 512
cpus = 1
provision = "provision.sh"
[[forwards]]
host = 8787
guest = 8080
TOML
cat > "$workspace/provision.sh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
test "$PWD" = "$RF_SAIL_WORKSPACE"
mkdir -p runtime
printf 'provisioned on %s\n' "$(uname -m)" > runtime/guest-proof
SH

"$sail" vm --file "$workspace/Sail.vm.toml" generate
grep -F 'host_ip: "127.0.0.1"' "$workspace/Vagrantfile"
"$sail" vm --file "$workspace/Sail.vm.toml" guest-provision --allow-guest-provision
grep -Fx "provisioned on $(uname -m)" "$workspace/runtime/guest-proof"

if ! command -v python3 >/dev/null; then
    printf 'Debian VM provisioning passed. Python 3 is required for the optional proxy smoke test.\n'
    exit 0
fi

python3 - "$workspace" <<'PY' &
import base64
import hashlib
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

directory = Path(sys.argv[1])

class Upstream(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        if self.headers.get("Host") != "guest.test":
            self.send_error(400)
            return
        if self.path == "/events":
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.chunk(b"data: first\n")
            deadline = time.monotonic() + 6
            while not (directory / "release-events").exists() and time.monotonic() < deadline:
                time.sleep(0.02)
            if (directory / "release-events").exists():
                self.chunk(b"data: last\n")
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        elif self.path == "/echo":
            key = self.headers["Sec-WebSocket-Key"]
            challenge = (key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")
            self.send_response(101)
            self.send_header("Connection", "Upgrade")
            self.send_header("Upgrade", "websocket")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(challenge).digest()).decode("ascii"))
            self.end_headers()
            self.connection.settimeout(5)
            assert self.rfile.read(2) == b"\x81\x85"
            mask = self.rfile.read(4)
            frame = bytes(byte ^ mask[index % 4] for index, byte in enumerate(self.rfile.read(5)))
            self.wfile.write(b"\x81\x05" + frame)
            self.wfile.flush()
            self.close_connection = True
        else:
            self.send_error(404)

    def chunk(self, body):
        self.wfile.write(f"{len(body):x}\r\n".encode("ascii") + body + b"\r\n")
        self.wfile.flush()

    def log_message(self, *_):
        pass

with ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as server:
    server.timeout = 0.1
    (directory / "upstream-port.new").write_text(str(server.server_port), encoding="ascii")
    (directory / "upstream-port.new").replace(directory / "upstream-port")
    while not (directory / "stop-upstream").exists():
        server.handle_request()
PY
upstream=$!
for _ in {1..50}; do
    [[ ! -f "$workspace/upstream-port" ]] || break
    sleep 0.1
done
port=$(<"$workspace/upstream-port")
printf 'port = 0\n' > "$workspace/Sail.routes.toml"
"$sail" route --file "$workspace/Sail.routes.toml" proxy guest.test "http://127.0.0.1:$port"
started=$("$sail" route --file "$workspace/Sail.routes.toml" start)
proxy_port=${started##*:}
"$sail" route --file "$workspace/Sail.routes.toml" status | grep -Fx "Proxy is running at http://localhost:$proxy_port"

python3 - "$workspace" "$proxy_port" <<'PY'
import base64
import http.client
import secrets
import socket
import sys
from pathlib import Path

directory = Path(sys.argv[1])
port = int(sys.argv[2])
conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
conn.request("GET", "/events", headers={"Host": "guest.test"})
response = conn.getresponse()
assert response.status == 200, response.status
assert response.readline() == b"data: first\n"
(directory / "release-events").touch()
assert response.readline() == b"data: last\n"
assert response.read() == b""
conn.close()

with socket.create_connection(("127.0.0.1", port), timeout=5) as stream:
    nonce = base64.b64encode(secrets.token_bytes(16))
    stream.sendall(
        b"GET /echo HTTP/1.1\r\nHost: guest.test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
        b"Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: " + nonce + b"\r\n\r\n"
    )
    with stream.makefile("rb") as body:
        assert body.readline().startswith(b"HTTP/1.1 101")
        for line in body:
            if line == b"\r\n":
                break
        mask = b"abcd"
        frame = bytes(byte ^ mask[index % 4] for index, byte in enumerate(b"guest"))
        stream.sendall(b"\x81\x85" + mask + frame)
        assert body.read(7) == b"\x81\x05guest"
PY

"$sail" route --file "$workspace/Sail.routes.toml" stop
"$sail" route --file "$workspace/Sail.routes.toml" status | grep -Fx "Proxy is stopped"
printf 'Debian VM provisioning and local streaming proxy passed\n'
