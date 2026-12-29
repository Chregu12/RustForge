#!/usr/bin/env python3
"""Exercise a native reference-app executable on loopback using a disposable database."""

import argparse
import base64
from collections import deque
from contextlib import closing, contextmanager
from email import policy
from email.parser import BytesParser
from http.client import HTTPConnection
import json
import os
from pathlib import Path
from queue import Empty, SimpleQueue
import re
from runpy import run_path
import secrets
import signal
import socket
import ssl
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic, sleep


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def test_environment(work):
    env = os.environ.copy()
    for name in ("SMTP_HOST", "SMTP_PORT", "SMTP_USER", "SMTP_PASS", "SMTP_ENCRYPTION",
                 "RF_TLS_CERT_FILE", "RF_TLS_KEY_FILE", "SMTP_CA_FILE", "MAIL_FROM", "JWT_SECRET_FILE", "DATABASE_URL_FILE", "SMTP_PASS_FILE"):
        env.pop(name, None)
    env.update(
        APP_ENV="development",
        HOST="127.0.0.1",
        PORT=os.environ.get("SMOKE_PORT", "0"),
        JWT_SECRET=secrets.token_hex(32),
        DATABASE_URL=str(work / "smoke.sqlite3"),
        RF_STORAGE_ROOT=str(work / "uploads"),
        MAIL_MAILBOX=str(work / "mailbox"),
        RUST_LOG="info",
    )
    return env


def expect_startup_error(binary, work, env, message, *, private_values=()):
    denied = subprocess.run(
        [str(binary)],
        cwd=work,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=20,
        check=False,
    )
    for value in private_values:
        check(value not in denied.stdout and value not in denied.stderr, "Startup diagnostics disclosed private settings")
    details = "" if private_values else f": {denied.stderr}"
    check(denied.returncode != 0 and message in denied.stderr,
          f"Expected startup failure {message!r}, got exit {denied.returncode}{details}")


def request(port, method, path, expected, *, body=None, payload=None, token=None, headers=None):
    headers = dict(headers or {})
    if payload is not None:
        body = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if token is not None:
        headers["Authorization"] = "Bearer " + token

    connection = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        connection.request(method, path, body=body, headers=headers)
        response = connection.getresponse()
        content = response.read()
        check(response.status == expected, f"{method} {path}: expected {expected}, got {response.status}")
        return content, response.headers
    finally:
        connection.close()


def ensure_windows_console():
    # Hosted runners can start Python without a console. The child must share
    # a console with the test process to receive a targeted CTRL_BREAK_EVENT.
    from ctypes import WinDLL, WinError, byref, get_last_error
    from ctypes.wintypes import DWORD

    kernel32 = WinDLL("kernel32", use_last_error=True)
    # Console membership is independent of whether a code page can be read.
    # A nonzero count also indicates an attached console when the buffer is too small.
    process_id = DWORD()
    if not kernel32.GetConsoleProcessList(byref(process_id), 1) and not kernel32.AllocConsole():
        raise WinError(get_last_error())


@contextmanager
def running_app(binary, work, env, startup_timeout, *, private_values=()):
    port_message = SimpleQueue()
    log = deque(maxlen=40)
    disclosed = False
    server = subprocess.Popen(
        [str(binary)],
        cwd=work,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if os.name == "nt" else 0,
    )

    def read_log():
        nonlocal disclosed
        with server.stdout as output:
            for line in output:
                for value in private_values:
                    if value in line:
                        disclosed = True
                        line = line.replace(value, "[redacted]")
                log.append(line)
                if "RustForge reference API listening" in line:
                    match = re.search(r"127\.0\.0\.1:(\d+)", line)
                    if match:
                        port_message.put(int(match[1]))
        port_message.put(None)

    reader = Thread(target=read_log, daemon=True)
    reader.start()
    clean_shutdown = False
    try:
        try:
            port = port_message.get(timeout=startup_timeout)
        except Empty as error:
            raise AssertionError("Reference app never announced its loopback port") from error
        check(port is not None, "Reference app stopped before listening")

        content, _ = request(port, "GET", "/health/ready", 200)
        checks = json.loads(content)["checks"]
        check(
            any(item["name"] == "database" and item["status"] == "healthy" for item in checks),
            "The readiness probe did not report a healthy database",
        )
        yield port
        check(server.poll() is None, "Reference app exited during the HTTP scenarios")
        server.send_signal(signal.CTRL_BREAK_EVENT if os.name == "nt" else signal.SIGTERM)
        check(server.wait(timeout=20) == 0, "Reference app did not shut down gracefully")
        clean_shutdown = True
    finally:
        if server.poll() is None:
            server.kill()
            server.wait(timeout=10)
        reader.join(timeout=5)
        if not clean_shutdown and not private_values:
            print("".join(log), file=sys.stderr, end="")
    check(not disclosed, "Reference app logs disclosed private settings")


def check_welcome_mail(mailbox, recipients):
    remaining = set(recipients)
    parser = BytesParser(policy=policy.default)
    deadline = monotonic() + 20
    while remaining and monotonic() < deadline:
        for path in mailbox.glob("*.eml"):
            with path.open("rb") as file:
                message = parser.parse(file)
            if message["Subject"] == "Welcome to RustForge" and message["To"]:
                remaining.difference_update(address.addr_spec for address in message["To"].addresses)
        if remaining:
            sleep(0.25)
    check(not remaining, "The queue worker did not write all welcome emails to the mailbox")


def hold_sqlite_delivery(port, database, account):
    """Reject a job, then hold a second attempt until the app has exited."""
    import sqlite3

    with closing(sqlite3.connect(database)) as connection:
        connection.executescript("""
            CREATE TRIGGER fail_welcome BEFORE INSERT ON jobs
            BEGIN SELECT RAISE(ABORT, 'test queue failure'); END;
        """)
        response, _ = request(port, "POST", "/auth/register", 500, payload=account)
        check(b"test queue failure" not in response, "A driver error escaped into the response")
        users = connection.execute("SELECT count(*) FROM users WHERE email=?", (account["email"],))
        check(users.fetchone() == (0,), "A failed queue insert left an account behind")
        connection.executescript("""
            DROP TRIGGER fail_welcome;
            CREATE TRIGGER delay_welcome AFTER INSERT ON jobs
            BEGIN
                UPDATE jobs SET available_at='2999-01-01T00:00:00+00:00' WHERE id = NEW.id;
            END;
        """)
        response, _ = request(port, "POST", "/auth/register", 201, payload=account)
        connection.execute("DROP TRIGGER delay_welcome")
        return json.loads(response)["id"]


def release_sqlite_delivery(database, user_id):
    import sqlite3

    with closing(sqlite3.connect(database)) as connection:
        rows = connection.execute("SELECT queue, attempts, payload FROM jobs").fetchall()
        check(len(rows) == 1, "Expected one persisted welcome job after shutdown")
        name, attempts, payload = rows[0]
        check(name == "reference-welcome" and attempts == 0, "Unexpected welcome reservation")
        job_data = json.loads(bytes(json.loads(payload)["data"]))
        from uuid import UUID
        check(set(job_data) == {"user_id", "delivery_key"} and job_data["user_id"] == user_id,
              "Welcome job must contain only an account ID and an opaque delivery key")
        key = UUID(job_data["delivery_key"])
        check(key.version == 4 and str(key) == job_data["delivery_key"], "Invalid delivery UUID")
        connection.execute("UPDATE jobs SET available_at='2000-01-01T00:00:00+00:00'")
        connection.commit()


def check_sqlite_acks(env):
    import sqlite3

    with closing(sqlite3.connect(env["DATABASE_URL"])) as connection:
        check(not connection.execute("SELECT 1 FROM jobs").fetchone(), "Welcome job left unacknowledged")
        check(not connection.execute("SELECT 1 FROM failed_jobs").fetchone(), "Welcome mail failed")
    files = list(Path(env["MAIL_MAILBOX"]).glob("*.eml"))
    check(len(files) == 3, "Expected one delivery per successful registration")


def upload(port, expected, token, content, disposition):
    boundary = secrets.token_hex(12)
    multipart = (
        f"--{boundary}\r\n"
        f"Content-Disposition: form-data; {disposition}\r\n"
        "Content-Type: application/octet-stream\r\n\r\n"
    ).encode("ascii") + content + f"\r\n--{boundary}--\r\n".encode("ascii")
    response, _ = request(
        port, "POST", "/upload", expected, body=multipart, token=token,
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    return response


def exercise_reference_app(binary, work, env, startup_timeout):
    unique = secrets.token_hex(5)
    owner = {"email": f"owner-{unique}@example.com", "password": "reference smoke password"}
    other = {"email": f"other-{unique}@example.com", "password": "reference smoke password"}
    delayed = {**other, "email": f"delayed-{unique}@example.com"}
    sqlite = env["DATABASE_URL"] == str(work / "smoke.sqlite3")

    with running_app(binary, work, env, startup_timeout) as port:
        request(port, "GET", "/health/live", 200)
        _, headers = request(port, "GET", "/posts", 200)
        check(bool(headers.get("X-Trace-Id")), "Response is missing a request ID")
        check(headers.get("X-Content-Type-Options") == "nosniff", "Response is missing nosniff")
        request(port, "GET", "/me", 401)
        request(port, "GET", "/me", 401, token="invalid-bearer-token")
        request(port, "POST", "/auth/logout", 401)
        request(port, "POST", "/posts", 401, body=b"{", headers={"Content-Type": "application/json"})
        request(port, "POST", "/upload", 401)
        request(port, "POST", "/auth/register", 422, payload={"email": "invalid", "password": "x"})

        content, _ = request(port, "POST", "/auth/register", 201, payload=owner)
        registered = json.loads(content)
        owner_id = registered["id"]
        check(registered["email"] == owner["email"], "Registration returned the wrong user")
        check("password_hash" not in registered, "Registration disclosed a password hash")
        request(port, "POST", "/auth/register", 409, payload=owner)
        request(port, "POST", "/auth/register", 201, payload=other)
        request(port, "POST", "/auth/login", 401, payload={**owner, "password": "invalid"})
        content, headers = request(port, "POST", "/auth/login", 200, payload=owner)
        owner_token = json.loads(content)["token"]
        check(headers.get("Cache-Control") == "no-store", "The token response allows caching")
        content, _ = request(port, "POST", "/auth/login", 200, payload=other)
        other_token = json.loads(content)["token"]
        content, _ = request(port, "GET", "/me", 200, token=owner_token)
        check(json.loads(content)["user_id"] == owner_id, "The JWT identified the wrong user")

        request(port, "POST", "/posts", 422, payload={"title": "", "body": "Draft"}, token=owner_token)
        draft = {"title": "Entrée", "body": "Reference API smoke"}
        content, _ = request(port, "POST", "/posts", 201, payload=draft, token=owner_token)
        post_id = json.loads(content)["id"]
        path = f"/posts/{post_id}"
        content, _ = request(port, "GET", path, 200)
        check(json.loads(content)["title"] == draft["title"], "The saved post differs from the draft")
        updated = {**draft, "title": "Published"}
        request(port, "PUT", path, 404, payload=updated, token=other_token)
        request(port, "DELETE", path, 404, token=other_token)
        request(port, "PUT", path, 200, payload=updated, token=owner_token)
        content, _ = request(port, "GET", f"/posts?after={int(post_id) - 1}", 200)
        check(
            any(post["id"] == post_id and post["title"] == updated["title"] for post in json.loads(content)),
            "The published post is missing from the paginated list",
        )

        file_content = b"Windows and Linux upload verification\x00\x01"
        disposition = 'name="file"; filename="release note.txt"'
        upload(port, 400, owner_token, b"No file", 'name="description"')
        limit = 2 * 1024 * 1024
        upload(port, 413, owner_token, bytes(limit + 1), disposition)
        maximum = json.loads(upload(port, 201, owner_token, bytes(limit), disposition))
        content, _ = request(port, "GET", maximum["storage_url"], 200, token=owner_token)
        check(content == bytes(limit), "A maximum-size upload was truncated or changed")
        uploaded = json.loads(upload(port, 201, owner_token, file_content, disposition))
        check(uploaded["filename"] == "release note.txt", "Upload lost the supplied filename")
        check(
            re.fullmatch(rf"uploads/{owner_id}/[a-f0-9-]+", uploaded["path"]) is not None,
            "Upload returned an unexpected storage key",
        )
        file_path = Path(env["RF_STORAGE_ROOT"]) / uploaded["path"]
        check(file_path.read_bytes() == file_content, "Storage changed the uploaded bytes")
        download = "/files/" + file_path.name
        request(port, "GET", download, 401)
        request(port, "GET", download, 404, token=other_token)
        request(port, "GET", "/files/invalid", 404, token=owner_token)
        content, headers = request(port, "GET", download, 200, token=owner_token)
        check(content == file_content and headers.get("Content-Disposition") == "attachment",
              "Incorrect private attachment")
        check("no-store" in headers.get("Cache-Control", ""), "Private download can be cached")
        content, _ = request(port, "POST", "/auth/login", 200, payload=owner)
        revoked = json.loads(content)["token"]
        request(port, "POST", "/auth/logout", 204, token=revoked)
        request(port, "GET", "/me", 401, token=revoked)
        request(port, "POST", "/posts", 401, token=revoked, payload=draft)
        request(port, "GET", download, 401, token=revoked)
        request(port, "GET", "/me", 200, token=owner_token)
        content, _ = request(port, "GET", "/metrics", 200)
        check(b"http_requests_total{" in content, "HTTP metrics were not exported")

        if env["APP_ENV"] == "development":
            check_welcome_mail(Path(env["MAIL_MAILBOX"]), [owner["email"], other["email"]])
        if sqlite:
            delayed_id = hold_sqlite_delivery(port, env["DATABASE_URL"], delayed)

    if sqlite:
        release_sqlite_delivery(env["DATABASE_URL"], delayed_id)

    with running_app(binary, work, env, startup_timeout) as port:
        content, _ = request(port, "GET", path, 200)
        check(json.loads(content)["title"] == updated["title"], "The published post did not survive restart")
        check(file_path.read_bytes() == file_content, "The upload did not survive restart")
        request(port, "GET", "/me", 200, token=owner_token)
        request(port, "GET", "/me", 401, token=revoked)
        check(request(port, "GET", download, 200, token=owner_token)[0] == file_content,
              "Private download failed after restart")
        request(port, "DELETE", path, 204, token=owner_token)
        request(port, "GET", path, 404)
        if sqlite:
            check_welcome_mail(Path(env["MAIL_MAILBOX"]), [delayed["email"]])

    if sqlite:
        check_sqlite_acks(env)
        print("SQLite registration rollback, private job payload, restart and delivery passed")


def exercise_smtp_signup(binary, work, startup_timeout):
    import sqlite3

    fixture = run_path(str(Path(__file__).with_name("test-smtp-tls.py")))
    valid, wrong_name = fixture["certificates"](work)
    ca_file = str(work / "ca.pem")
    username, password = "relay-" + secrets.token_hex(8), secrets.token_hex(24)
    identity = f"\0{username}\0{password}".encode("ascii")
    sender = "sender@example.test"
    settings = dict(SMTP_HOST="127.0.0.1", SMTP_USER=username, SMTP_PASS=password, MAIL_FROM=sender)
    invalid_pem = work / "invalid.pem"
    invalid_text = secrets.token_hex(24)
    invalid_pem.write_text(invalid_text, encoding="ascii")
    for changes, error in (
        ({"SMTP_ENCRYPTION": "none"}, "SMTP_ENCRYPTION must be tls or starttls"),
        ({"SMTP_ENCRYPTION": ""}, "SMTP_ENCRYPTION must not be empty"),
        ({"SMTP_PASS": ""}, "SMTP_PASS must not be empty"),
        ({"SMTP_CA_FILE": ""}, "SMTP_CA_FILE must not be empty"),
        ({"SMTP_CA_FILE": str(work / "missing.pem")}, "Could not read SMTP_CA_FILE"),
        ({"SMTP_CA_FILE": str(invalid_pem)}, "Could not configure SMTP with SMTP_CA_FILE"),
        ({"SMTP_CA_FILE": ca_file, "SMTP_HOST": None}, "SMTP_ENCRYPTION and SMTP_CA_FILE require SMTP_HOST"),
        ({"SMTP_USER": None}, "SMTP_HOST requires SMTP_USER"),
        ({"SMTP_PASS": None}, "SMTP_HOST requires SMTP_PASS"),
        ({"MAIL_FROM": None}, "SMTP_HOST requires MAIL_FROM"),
        ({"MAIL_FROM": invalid_text}, "Invalid MAIL_FROM mailbox"),
        ({"SMTP_PORT": "0"}, "SMTP_PORT must be nonzero"),
    ):
        env = {**test_environment(work), **settings, **changes, "PORT": "0"}
        private = (username, password, invalid_text, str(work), env["JWT_SECRET"])
        expect_startup_error(binary, work, {k: v for k, v in env.items() if v is not None}, error,
                             private_values=private)

    for name, starttls, trusted_ca, context, accepted in (
        ("implicit TLS", False, True, valid, True),
        ("required STARTTLS", True, True, valid, True),
        ("unknown private root", False, False, valid, False),
        ("wrong certificate identity", True, True, wrong_name, False),
        ("STARTTLS unavailable", True, True, None, False),
    ):
        with TemporaryDirectory(dir=work) as directory, socket.socket() as relay:
            # Independent database and ports. Neither SMOKE_DATABASE_URL nor
            # any ambient SMTP configuration can reach this process.
            case_work = Path(directory)
            relay.bind(("127.0.0.1", 0))
            relay.listen(1)
            relay.settimeout(20)
            env = {**test_environment(case_work), **settings, "PORT": "0",
                   "SMTP_PORT": str(relay.getsockname()[1]),
                   "SMTP_ENCRYPTION": "starttls" if starttls else "tls"}
            if trusted_ca:
                env["SMTP_CA_FILE"] = ca_file
            account = {"email": "inbox@example.test", "password": secrets.token_hex(24)}
            private = (username, password, base64.b64encode(identity).decode("ascii"),
                       account["password"], env["JWT_SECRET"], ca_file)
            with running_app(binary, case_work, env, startup_timeout, private_values=private) as port:
                body, _ = request(port, "POST", "/auth/register", 201, payload=account)
                registered = json.loads(body)
                check(registered["email"] == account["email"], "Wrong account registered")
                connection, _ = relay.accept()
                with connection:
                    connection.settimeout(10)
                    if starttls:
                        fixture["begin_starttls"](connection, offer=context is not None)
                    if context is not None:
                        try:
                            secured = context.wrap_socket(connection, server_side=True)
                        except ssl.SSLError:
                            check(not accepted, f"{name}: certificate was rejected")
                        else:
                            with secured:
                                check(accepted, f"{name}: client accepted an invalid certificate")
                                mail = fixture["receive_message"](secured, starttls, identity, sender, account["email"])
                                check(mail["Subject"] == "Welcome to RustForge", "Wrong welcome subject")
                                check(mail["To"].addresses[0].addr_spec == account["email"], "Wrong MIME recipient")
                                check(mail.get_body().get_content().strip() == "Thanks for joining the RustForge reference app.",
                                      "Wrong welcome message")

            with closing(sqlite3.connect(env["DATABASE_URL"])) as db:
                rows = db.execute("SELECT queue, attempts, reservation_token FROM jobs").fetchall()
                check(rows == ([] if accepted else [("reference-welcome", 1, None)]),
                      f"{name}: unexpected persisted delivery state")
                check(not db.execute("SELECT 1 FROM failed_jobs").fetchone(), f"{name}: unexpected dead letter")
            check(not list(Path(env["MAIL_MAILBOX"]).glob("*.eml")), "SMTP fell back to the local mailbox")
            print(f"Registration through {name}: {'delivered' if accepted else 'safely rejected'}")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="SMOKE_DATABASE_URL selects a disposable PostgreSQL database. "
        "SMOKE_PORT and SMOKE_WAIT override the loopback port and startup timeout.",
    )
    parser.add_argument("--binary", type=Path, required=True, help="Path to a compiled reference-app binary")
    parser.add_argument("--smtp", action="store_true", help="Run the isolated signup and SMTP TLS checks (requires openssl)")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    startup_timeout = int(os.environ.get("SMOKE_WAIT", "60"))
    check(startup_timeout > 0, "SMOKE_WAIT must be positive")
    if os.name == "nt":
        ensure_windows_console()

    database_url = os.environ.get("SMOKE_DATABASE_URL")
    with TemporaryDirectory(prefix="RustForge E2E ") as directory:
        work = Path(directory)
        if args.smtp:
            exercise_smtp_signup(binary, work, startup_timeout)
            return
        env = test_environment(work)
        secret_file = work / "jwt-secret"
        secret_file.write_bytes(env["JWT_SECRET"].encode("ascii") + b"\r\n")
        env["JWT_SECRET_FILE"] = str(secret_file)
        expect_startup_error(binary, work, env, "Set only one of JWT_SECRET and JWT_SECRET_FILE",
                             private_values=[env["JWT_SECRET"]])
        del env["JWT_SECRET_FILE"]
        production = {**env, "APP_ENV": "production"}
        expect_startup_error(binary, work, {**production, "DATABASE_URL": ":memory:"},
                             "requires a PostgreSQL DATABASE_URL")
        with socket.socket() as reserved:
            reserved.bind(("127.0.0.1", 0))
            closed_port = reserved.getsockname()[1]
            unavailable_database = f"postgres://rustforge@127.0.0.1:{closed_port}/rustforge"
            unavailable = {**production, "DATABASE_URL": unavailable_database}
            for host in ("0.0.0.0", "::"):
                expect_startup_error(
                    binary, work, {**unavailable, "HOST": host},
                    "Binding outside loopback requires RF_TLS_CERT_FILE and RF_TLS_KEY_FILE",
                    private_values=[env["JWT_SECRET"], unavailable_database],
                )
            expect_startup_error(
                binary, work, {**unavailable, "JWT_SECRET": "invalid"},
                "requires JWT_SECRET generated with openssl rand -hex 32",
            )
            expect_startup_error(
                binary, work, unavailable, "Could not connect to DATABASE_URL",
            )
        if database_url:
            env.update(APP_ENV="production", DATABASE_URL=database_url)
        del env["JWT_SECRET"]
        env["JWT_SECRET_FILE"] = str(secret_file)
        exercise_reference_app(binary, work, env, startup_timeout)
        if database_url:
            # The production profile correctly disables mail without SMTP.
            # Use the file transport in a separate process on the same test DB.
            account = {"email": f"mail-{secrets.token_hex(6)}@example.com", "password": "test delivery password"}
            with running_app(binary, work, {**env, "APP_ENV": "development"}, startup_timeout) as port:
                request(port, "POST", "/auth/register", 201, payload=account)
                check_welcome_mail(Path(env["MAIL_MAILBOX"]), [account["email"]])
            print("PostgreSQL registration and database-backed file delivery passed")

    backend = "PostgreSQL" if database_url else "SQLite + queue/mail"
    print(f"RustForge E2E passed on {sys.platform} ({backend}, HTTP, restart, graceful shutdown)")


if __name__ == "__main__":
    main()
