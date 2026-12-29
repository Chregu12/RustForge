"""Use RustForge's TLS stack for probes even when system Python has older OpenSSL."""
from contextlib import suppress
from functools import lru_cache
from http.client import HTTPConnection
import io
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import threading

ROOT = Path(__file__).resolve().parent.parent
ESTABLISHED = b"TLSv1.3 MLKEM768\n"


def connection_error(line, diagnostic):
    """Translate only fixed local reason codes. Never repeat peer diagnostics."""
    if line == b"ERROR TIMEOUT\n":
        return TimeoutError("Timed out connecting to the service or negotiating TLS")
    if line == b"ERROR REFUSED\n":
        return ConnectionRefusedError("The service is not listening")
    if line == b"ERROR INTERRUPTED\n":
        return ConnectionResetError("The peer closed the connection during the handshake")
    if line == b"ERROR NETWORK\n":
        return ConnectionError("Failed to establish the network connection")
    if line == b"ERROR TRUST\n":
        return ssl.SSLCertVerificationError("Failed to load the local TLS trust roots")
    if line == b"ERROR CERTIFICATE\n" or (not line and b"certificate" in diagnostic):
        return ssl.SSLCertVerificationError("TLS certificate validation failed")
    if line == b"ERROR TLS\n":
        return ssl.SSLError("TLS negotiation failed. TLS 1.3 with pure ML-KEM-768 is required")
    # Allow older probe binaries to fail safely without misdiagnosing an outage.
    return ConnectionError("No verified TLS 1.3 ML-KEM-768 session was established")


@lru_cache(maxsize=1)
def executable():
    selected = os.environ.get("RF_TRANSPORT_BIN")
    if selected:
        return str(Path(selected).resolve(strict=True))
    result = subprocess.run(
        ["cargo", "build", "--locked", "-p", "rf-transport",
         "--message-format=json-render-diagnostics"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8",
    )
    entries = (json.loads(line) for line in result.stdout.splitlines())
    return next(a["executable"] for a in entries if a["reason"] == "compiler-artifact"
                and a["target"]["name"] == "rf-transport" and a["executable"])


class _Reader(io.BufferedReader):
    def __init__(self, stream):
        super().__init__(io.FileIO(os.dup(stream.child.stdout.fileno()), "rb"))
        self.stream = stream
        stream.users += 1

    def close(self):
        if not self.closed:
            super().close()
            self.stream.release()


class Channel:
    """Carry only the application's cleartext over pipes owned by the parent."""
    def __init__(self, args, source=None):
        self.child = subprocess.Popen([executable(), *map(str, args)], stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        self.timer = threading.Timer(120, self.terminate)
        self.timer.daemon = True
        self.timer.start()
        self.link = None
        self.users = 1
        self.closed = False
        try:
            if source is not None:
                address = self.child.stdout.readline(96).decode("ascii").strip()
                if not address.startswith("LISTEN 127.0.0.1:"):
                    raise RuntimeError("TLS fixture failed to start")
                link = socket.create_connection(("127.0.0.1", int(address.rsplit(":", 1)[1])), 10)
                self.link = link
                # Forward only ciphertext. The TLS endpoint itself is the
                # Rust helper, including certificate and handshake rejection.
                for inbound, outbound in ((source, link), (link, source)):
                    thread = threading.Thread(target=self.copy, args=(inbound, outbound), daemon=True)
                    thread.start()
            line = self.child.stdout.readline(64)
            if line == b"REJECTED\n" and source is not None:
                raise ssl.SSLError("Peer rejected the test certificate")
            if line != ESTABLISHED:
                self.child.wait(timeout=12)
                diagnostic = self.child.stderr.read(2048)
                raise connection_error(line, diagnostic)
        except BaseException:
            self.close()
            raise

    @staticmethod
    def copy(source, destination):
        with suppress(OSError):
            while True:
                buf = source.recv(65536)
                if not buf:
                    break
                destination.sendall(buf)
        with suppress(OSError):
            destination.shutdown(socket.SHUT_WR)

    def sendall(self, data):
        remaining = memoryview(data)
        while remaining:
            sent = self.child.stdin.write(remaining)
            if not sent:
                raise ConnectionError("The encrypted stream closed early")
            remaining = remaining[sent:]

    def makefile(self, mode):
        if mode != "rb":
            raise ValueError("A binary reader is required")
        return _Reader(self)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def terminate(self):
        with suppress(OSError):
            if self.child.poll() is None:
                self.child.kill()

    def close(self):
        if not self.closed:
            self.closed = True
            self.release()

    def release(self):
        self.users -= 1
        if self.users:
            return
        self.timer.cancel()
        with suppress(OSError):
            self.child.stdin.close()
        try:
            self.child.wait(timeout=2)
        except subprocess.TimeoutExpired:
            self.terminate()
            self.child.wait(timeout=5)
        self.child.stdout.close()
        self.child.stderr.close()
        if self.link:
            self.link.close()


class Connection(HTTPConnection):
    default_port = 443

    def __init__(self, port, ca):
        super().__init__("127.0.0.1", port, timeout=12)
        self.ca = ca

    def connect(self):
        self.sock = Channel(["connect", "--peer", f"127.0.0.1:{self.port}", "--ca", self.ca])


class Certificate:
    def __init__(self, cert, key):
        self.cert = cert
        self.key = key

    def wrap_socket(self, connection, *, server_side):
        if not server_side:
            raise ValueError("Expected an inbound test connection")
        return Channel(["accept", "--cert", self.cert, "--key", self.key], source=connection)
