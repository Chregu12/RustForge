"""Loopback-only test harness for the reference server. Requires Python 3.9+."""

import json
import os
import socket
import secrets
import signal
import sqlite3
import subprocess
import time
from contextlib import closing, contextmanager
from http.client import HTTPConnection


def wait_until(check, description):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.1)
    raise AssertionError(description)


@contextmanager
def private_redis(work):
    path = work / "redis.sock"

    def command(*args):
        return subprocess.check_output(["redis-cli", "-s", str(path), "--raw", *args],
                                       text=True, timeout=2).strip()

    with subprocess.Popen(["redis-server", "--port", "0", "--unixsocket", str(path),
                           "--unixsocketperm", "700", "--save", "", "--appendonly", "no",
                           "--logfile", "redis.log"], cwd=work) as server:
        try:
            wait_until(lambda: path.exists() and command("PING") == "PONG", "Redis failed to start")
            yield f"redis+unix://{path}", command, server
        finally:
            if server.poll() is None:
                server.terminate()
                server.wait(timeout=5)


def free_port(preferred=0):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", preferred))
        return sock.getsockname()[1]


def readiness_summary(data):
    """Identify failing probes without recording arbitrary metadata or error messages."""
    checks = {}
    for check in data.get("checks", []):
        name, status = check["name"], check["status"]
        if name == "memory" and status != "healthy":
            usage = check.get("metadata", {}).get("usage_percent")
            if isinstance(usage, (float, int)):
                status = f"{status} ({usage:.1f}% used)"
        checks[name] = status
    return checks


class Client:
    """One sequential HTTP connection per test worker."""

    def __init__(self, port, verbose=False):
        self.port = port
        self.verbose = verbose
        self.conn = HTTPConnection("127.0.0.1", port, timeout=30)

    def close(self):
        self.conn.close()

    def wait_ready(self, server=None):
        """Allow startup and database reconnection to complete within SMOKE_WAIT."""
        deadline = time.monotonic() + int(os.getenv("SMOKE_WAIT", "60"))
        pending = "connection refused"
        while time.monotonic() < deadline:
            if server is not None and server.poll() is not None:
                raise RuntimeError("reference-app exited before readiness")
            try:
                status, data = self.exchange("GET", "/health/ready")
            except ConnectionRefusedError:
                self.close()
            else:
                if status == 200:
                    return
                if status != 503 or not isinstance(data, dict):
                    raise AssertionError(f"Unexpected readiness response {status}")
                pending = readiness_summary(data)
            time.sleep(0.25)
        raise TimeoutError(f"reference-app readiness timed out ({pending})")

    def request(self, method, path, expected, data=None, token=None):
        status, body = self.exchange(method, path, data, token)
        if status != expected:
            details = ""
            if path == "/health/ready" and isinstance(body, dict):
                details = f" ({readiness_summary(body)})"
            raise AssertionError(f"{method} {path} expected {expected}, got {status}{details}")
        return body

    def exchange(self, method, path, data=None, token=None):
        headers = {}
        if isinstance(data, bytes):
            headers["Content-Type"] = "multipart/form-data; boundary=rf"
        elif data is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(data).encode()
        if token:
            headers["Authorization"] = f"Bearer {token}"
        self.conn.request(method, path, data, headers)
        with self.conn.getresponse() as response:
            body = response.read()
            if response.status == 401 and path == "/upload" and isinstance(data, bytes):
                assert response.will_close, "early upload rejection must announce HTTP/1 close"
            if response.status == 200 and path.startswith("/storage/"):
                assert response.headers.get_content_type() == "application/octet-stream"
                assert response.headers["Content-Disposition"] == "attachment"
                assert response.headers["X-Content-Type-Options"] == "nosniff"
                assert "no-store" in response.headers["Cache-Control"]
            if self.verbose:
                print(f"{method} {path} -> {response.status}", flush=True)
            if response.headers.get_content_type() == "application/json" and response.status != 204:
                body = json.loads(body)
            return response.status, body


@contextmanager
def running_app(binary, work, database, jwt_key, verbose=False, *,
                redis_url=None, worker=True, crash=False, smtp=None, storage=None):
    port = free_port(int(os.getenv("SMOKE_PORT", "0")))
    env = dict(os.environ, RF_STORAGE_ROOT=str(work / "storage"), MAIL_MAILBOX=str(work / "mailbox"),
               APP_ENV="development", HOST="127.0.0.1", PORT=str(port),
               DATABASE_URL=str(database), JWT_SECRET=jwt_key)
    for name in ("SMTP_HOST", "SMTP_PORT", "SMTP_USER", "SMTP_PASS", "SMTP_CA_DER", "SMTP_CA_FILE", "SMTP_ENCRYPTION", "MAIL_FROM",
                 "SMTP_PASS_FILE", "JWT_SECRET_FILE", "DATABASE_URL_FILE",
                 "RF_TLS_CERT_FILE", "RF_TLS_KEY_FILE",
                 "RF_STORAGE_DISK", "S3_BUCKET", "S3_REGION", "S3_ENDPOINT", "S3_PATH_STYLE",
                 "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"):
        env.pop(name, None)
    if storage:
        env.update(storage)
    if smtp:
        env.update(smtp)
    env["RF_QUEUE_WORKER"] = "true" if worker else "false"
    env["RF_POSTS_REDIS_URL"] = redis_url or ""
    env["RF_POSTS_REDIS_PREFIX"] = "rf-test"
    output = None if verbose else subprocess.DEVNULL
    with subprocess.Popen([binary.resolve()], cwd=work, env=env, stdout=output) as server:
        client = Client(port, verbose)
        try:
            client.wait_ready(server)
            yield client
            if server.poll() is not None:
                raise RuntimeError("reference-app stopped before SIGTERM")
        finally:
            client.close()
            if server.poll() is None:
                if crash:
                    server.kill()
                else:
                    server.terminate()
                try:
                    server.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    server.kill()
                    raise
        if server.returncode != (-signal.SIGKILL if crash else 0):
            raise RuntimeError(f"reference-app exited with {server.returncode}")


def wait_for_mail(work, count):
    """Keep the asynchronous worker alive until it publishes the expected mail."""
    wait_until(lambda: len(list((work / "mailbox").glob("*.eml"))) >= count,
               f"Timed out waiting for {count} welcome messages")


def check_mail(work, recipients):
    messages = [path.read_bytes() for path in (work / "mailbox").glob("*.eml")]
    assert len(messages) == len(recipients), (
        f"Expected {len(recipients)} welcome messages, found {len(messages)}")
    for address in recipients:
        assert sum(address.encode() in message for message in messages) == 1


def sqlite_backup(source, target):
    with closing(sqlite3.connect(source)) as db, closing(sqlite3.connect(target)) as copy:
        db.backup(copy)
        assert copy.execute("PRAGMA integrity_check").fetchall() == [("ok",)]


@contextmanager
def databases(work, pg_bin):
    if not pg_bin:
        source, target = work / "source.db", work / "restore.db"
        yield source, target, lambda _: sqlite_backup(source, target)
        return

    # Start and stop only this script's cluster. Never use a caller's service or credentials.
    pg_bin = pg_bin.resolve()
    data = work / "pgdata"
    port = free_port()
    password = secrets.token_hex(24)
    secret = work / "password"
    secret.write_text(password + "\n")
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    env.update(PGHOST="127.0.0.1", PGPORT=str(port), PGUSER="rf_test", PGPASSWORD=password)

    def run(tool, *args):
        subprocess.run([pg_bin / tool, *args], env=env, check=True, stdout=subprocess.DEVNULL)

    def start():
        run("pg_ctl", "-D", data, "-o", f"-p {port} -h 127.0.0.1 -k ''",
            "-l", work / "postgres.log", "-w", "start")

    def stop():
        if (data / "postmaster.pid").exists():
            run("pg_ctl", "-D", data, "-m", "fast", "-w", "stop")

    def recover(client):
        dump = work / "database.dump"
        run("pg_dump", "-Fc", "-f", dump, "postgres")
        stop()
        outage = client.request("GET", "/health/ready", 503)
        checks = {c["name"]: c["status"] for c in outage["checks"]}
        assert checks["database"] == "unhealthy", "readiness must report the database outage"
        client.request("GET", "/health/live", 200)
        start()
        client.wait_ready()
        run("createdb", "restored")
        run("pg_restore", "--exit-on-error", "-d", "restored", dump)
        print("PostgreSQL outage: readiness 200 -> 503 -> 200 and liveness 200")

    run("initdb", "-U", "rf_test", "-A", "scram-sha-256", "--pwfile", secret,
        "-D", data, "--no-locale", "-E", "UTF8")
    base = f"postgres://rf_test:{password}@127.0.0.1:{port}/"
    try:
        start()
        # This disposable cluster listens exclusively on IPv4 loopback without TLS.
        yield base + "postgres?sslmode=disable", base + "restored?sslmode=disable", recover
    finally:
        stop()
