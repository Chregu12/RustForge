"""Exercise the release worker with an isolated, authenticated TLS SMTP fixture."""

import argparse
import base64
import secrets
import socket
import sqlite3
import ssl
import subprocess
import tempfile
import time
from contextlib import closing, ExitStack
from email import message_from_bytes, policy
from pathlib import Path

from reference_app import running_app


def certificates(work):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=work, check=True, capture_output=True, timeout=30)

    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=RF Test Root",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    openssl("x509", "-in", "ca.pem", "-outform", "DER", "-out", "ca.der")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key",
            "-out", "server.csr", "-subj", "/CN=localhost")
    (work / "extensions").write_text("subjectAltName=IP:127.0.0.1\n"
                                     "basicConstraints=critical,CA:FALSE\n"
                                     "extendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "server.csr", "-out", "server.pem", "-days", "1",
            "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-extfile", "extensions")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(work / "server.pem", work / "server.key")
    return context


def receive(stack, listener, context, config):
    """Return the open conversation before the final DATA acknowledgement."""
    client = stack.enter_context(listener.accept()[0])
    client.settimeout(10)
    tls = stack.enter_context(context.wrap_socket(client, server_side=True))
    stream = stack.enter_context(tls.makefile("rwb", buffering=0))

    def line():
        data = stream.readline(8192)
        assert data.endswith(b"\r\n"), "truncated SMTP command"
        return data[:-2]

    stream.write(b"220 localhost RF test relay\r\n")
    assert line().startswith(b"EHLO ")
    stream.write(b"250-localhost\r\n250 AUTH PLAIN\r\n")
    credentials = f"\0{config['SMTP_USER']}\0{config['SMTP_PASS']}".encode()
    if line() != b"AUTH PLAIN " + base64.b64encode(credentials):
        raise AssertionError("expected authentication using the test credentials")
    stream.write(b"235 authenticated\r\n")
    assert line() == f"MAIL FROM:<{config['MAIL_FROM']}>".encode()
    stream.write(b"250 ok\r\n")
    assert line() == b"RCPT TO:<user@example.org>"
    stream.write(b"250 ok\r\n")
    assert line() == b"DATA"
    stream.write(b"354 send message\r\n")
    body = b"\r\n".join(iter(line, b"."))
    mail = message_from_bytes(body, policy=policy.default)
    assert mail["From"] == config["MAIL_FROM"] and mail["To"] == "user@example.org"
    assert mail["Subject"] == "Welcome to RustForge Reference App!"
    assert "Hi user@example.org!" in mail.get_body().get_content()
    return stream, mail.get_body().get_content()


def wait_for(db, expected):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        rows = db.execute("SELECT attempts, receipt IS NOT NULL, failed_at IS NOT NULL "
                          "FROM rf_queue_jobs").fetchall()
        if rows == expected:
            return
        time.sleep(0.05)
    raise AssertionError(f"expected queue {expected}, observed {rows}")


def verify(binary, work, listener):
    context = certificates(work)
    listener.bind(("127.0.0.1", 0))
    listener.listen()
    listener.settimeout(15)
    config = dict(SMTP_HOST="127.0.0.1", SMTP_PORT=str(listener.getsockname()[1]),
                  SMTP_USER="rf-test", SMTP_PASS=secrets.token_hex(24),
                  MAIL_FROM="welcome@example.org")
    database = work / "test.db"
    key = secrets.token_hex(32)

    def instance(crash):
        return running_app(binary, work, database, key, smtp=config, crash=crash)

    with closing(sqlite3.connect(database, isolation_level=None)) as db:
        # This root is deliberately absent from the client's default trust store.
        with instance(crash=True) as app:
            app.request("POST", "/auth/register", 201,
                        {"email": "user@example.org", "password": secrets.token_hex(24)})
            with listener.accept()[0] as client:
                client.settimeout(10)
                try:
                    with context.wrap_socket(client, server_side=True):
                        raise AssertionError("the client trusted an unknown root")
                except ssl.SSLError:
                    pass
            wait_for(db, [(1, 0, 0)])
        print("Untrusted relay rejected and job released", flush=True)

        config["SMTP_CA_DER"] = str(work / "ca.der")
        with ExitStack() as stack:
            with instance(crash=True):
                # Record DATA, then kill the worker with the connection still open.
                _, original = receive(stack, listener, context, config)
            wait_for(db, [(2, 1, 0)])
        print("Authenticated message received before worker termination", flush=True)

        # Advance only this disposable job's lease without waiting for the full timeout.
        assert db.execute("UPDATE rf_queue_jobs SET available_at = 0 "
                          "WHERE attempts = 2 AND receipt IS NOT NULL").rowcount == 1
        with instance(crash=False), ExitStack() as stack:
            stream, redelivery = receive(stack, listener, context, config)
            assert redelivery == original
            stream.write(b"250 accepted\r\n")
            if stream.readline(1024) == b"QUIT\r\n":
                stream.write(b"221 bye\r\n")
            wait_for(db, [])
        assert not list((work / "mailbox").glob("*.eml"))
        print("Same message redelivered, acknowledged and removed from the queue")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("Python assertions must be enabled")
    with tempfile.TemporaryDirectory(prefix="rf-smtp-") as tmp, socket.socket() as sock:
        verify(args.binary, Path(tmp), sock)
