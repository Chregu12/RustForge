"""Exercise the release worker with an isolated, authenticated TLS SMTP fixture."""

import argparse
import secrets
import socket
import sqlite3
import ssl
import tempfile
import time
from contextlib import closing, ExitStack
from runpy import run_path
from pathlib import Path

from reference_app import running_app


fixture = run_path(str(Path(__file__).with_name("test-smtp-tls.py")))


def receive(stack, listener, context, config, *, acknowledge):
    """Optionally hold the DATA acknowledgement while the worker is killed."""
    client = stack.enter_context(listener.accept()[0])
    client.settimeout(10)
    tls = stack.enter_context(context.wrap_socket(client, server_side=True))
    credentials = f"\0{config['SMTP_USER']}\0{config['SMTP_PASS']}".encode()
    mail = fixture["receive_message"](tls, False, credentials, config["MAIL_FROM"],
                                      "user@example.org", acknowledge=acknowledge)
    assert mail["From"].addresses[0].addr_spec == config["MAIL_FROM"]
    assert mail["To"].addresses[0].addr_spec == "user@example.org"
    assert mail["Subject"] == "Welcome to RustForge"
    body = mail.get_body().get_content().strip()
    assert body == "Thanks for joining the RustForge reference app."
    return body


def wait_for(db, expected):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        rows = db.execute("SELECT attempts, reservation_token IS NOT NULL, reserved_at IS NOT NULL "
                          "FROM jobs").fetchall()
        if rows == expected:
            return
        time.sleep(0.05)
    raise AssertionError(f"expected queue {expected}, observed {rows}")


def verify(binary, work, listener):
    context, _ = fixture["certificates"](work)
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

        config["SMTP_CA_FILE"] = str(work / "ca.pem")
        assert db.execute("UPDATE jobs SET available_at = '2000-01-01T00:00:00+00:00' "
                          "WHERE attempts = 1 AND reservation_token IS NULL").rowcount == 1
        with ExitStack() as stack:
            with instance(crash=True):
                # Record DATA, then kill the worker with the connection still open.
                original = receive(stack, listener, context, config, acknowledge=False)
            wait_for(db, [(2, 1, 1)])
        print("Authenticated message received before worker termination", flush=True)

        # Advance only this disposable job's lease without waiting for the full timeout.
        assert db.execute("UPDATE jobs SET reservation_expires_at_ms = 1 "
                          "WHERE attempts = 2 AND reservation_token IS NOT NULL").rowcount == 1
        with instance(crash=False), ExitStack() as stack:
            redelivery = receive(stack, listener, context, config, acknowledge=True)
            assert redelivery == original
            wait_for(db, [])
            assert not db.execute("SELECT 1 FROM failed_jobs").fetchone()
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
