#!/usr/bin/env python3
"""Check actual relay shutdown with open streams and no external network."""
from contextlib import contextmanager, suppress
from pathlib import Path
import os
import select
import signal
import socket
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from staging import issue_certificates
from staging_checks import check
from staging_tls import Channel, executable


@contextmanager
def relay(cert, port, *args):
    child = subprocess.Popen([executable(), "relay", "--cert", cert / "app.pem",
                              "--key", cert / "app.key", "--target", f"127.0.0.1:{port}",
                              *args], stdout=subprocess.PIPE, stdin=subprocess.DEVNULL,
                             stderr=subprocess.PIPE)
    try:
        check(select.select([child.stdout], [], [], 15)[0], "Missing relay startup record")
        line = child.stdout.readline(96)
        check(line.startswith(b"LISTEN 127.0.0.1:"), "Relay did not bind to loopback")
        yield child, int(line.split(b":")[-1])
    finally:
        if child.poll() is None:
            with suppress(ProcessLookupError):
                child.terminate()
            try:
                child.wait(timeout=8)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)
        child.stdout.close()
        child.stderr.close()


def await_closed(port):
    deadline = monotonic() + 2
    while True:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=1):
                pass
        except ConnectionRefusedError:
            return
        check(monotonic() < deadline, "Relay still accepting connections after SIGTERM")
        sleep(.02)


def main():
    check(os.name == "posix", "This check needs POSIX process signals")
    with TemporaryDirectory() as tmp, socket.socket() as backend:
        cert = Path(tmp)
        issue_certificates(cert)
        backend.bind(("127.0.0.1", 0))
        backend.listen()
        backend.settimeout(5)
        local = backend.getsockname()[1]
        with relay(cert, local) as (server, port):
            with Channel(["connect", "--peer", f"127.0.0.1:{port}", "--ca", cert / "ca.pem"]) as client:
                stream, _ = backend.accept()
                with stream, client.makefile("rb") as reader:
                    stream.settimeout(5)
                    server.send_signal(signal.SIGTERM)
                    await_closed(port)
                    client.sendall(b"request\n")
                    with stream.makefile("rb") as requests:
                        check(requests.readline(32) == b"request\n", "Lost pending request")
                        stream.sendall(b"response\n")
                        check(select.select([reader], [], [], 5)[0], "Timed out reading TLS response")
                        check(reader.readline(32) == b"response\n", "Lost pending response")
            check(server.wait(timeout=7) == 0, "SIGTERM shutdown failed")
        print("Relay stopped accepting sockets and finished an active ML-KEM-768 stream.")

        with relay(cert, local, "--smtp-starttls") as (server, port):
            with socket.create_connection(("127.0.0.1", port), timeout=5) as idle:
                check(idle.recv(512).startswith(b"220 "), "Missing SMTP banner")
                server.send_signal(signal.SIGINT)
                check(server.wait(timeout=7) == 0, "Idle SMTP peer delayed shutdown")
                check(idle.recv(1) == b"", "Idle SMTP connection survived service shutdown")
        print("Idle STARTTLS client disconnected within the shutdown deadline.")


if __name__ == "__main__":
    main()
