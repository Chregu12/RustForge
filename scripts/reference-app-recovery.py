#!/usr/bin/env python3
"""Check reference-app recovery and three concurrent users on private PostgreSQL."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
from runpy import run_path
import secrets
import shlex
import shutil
import socket
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryDirectory
from threading import Barrier
from time import monotonic, sleep


# The existing HTTP, multipart and process helpers are shared with native smoke.
e2e = run_path(str(Path(__file__).with_name("reference-app-e2e.py")))
check, request, upload = (e2e[name] for name in ("check", "request", "upload"))
running_app, test_environment = (e2e[name] for name in ("running_app", "test_environment"))

USERS = 3
AUTH_PASSWORD = "Reference recovery test password"
UPLOAD_FILENAME = "same name for all users.bin"


def postgres_bin(directory=None, tools=("initdb", "pg_ctl")):
    if directory is None:
        pg_ctl = shutil.which("pg_ctl")
        if pg_ctl:
            directory = Path(pg_ctl).parent
        else:
            raise ValueError("pass --postgres-bin or put pg_ctl on PATH")
    directory = directory.resolve(strict=True)
    for tool in tools:
        path = directory / (tool + (".exe" if os.name == "nt" else ""))
        if not path.is_file() or not os.access(path, os.X_OK):
            raise ValueError(f"Missing PostgreSQL executable {path}")
    return directory


class Postgres:
    def __init__(self, bin_dir, work, timeout):
        self.bin_dir = bin_dir
        self.data = (work / "pgdata").resolve()
        self.pid_file = self.data / "postmaster.pid"
        self.log = work / "postgres.log"
        self.timeout = timeout
        self.env = {name: value for name, value in os.environ.items() if not name.startswith("PG")}
        self.password = secrets.token_hex(32)
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            self.port = reservation.getsockname()[1]

    @property
    def url(self):
        return f"postgres://rf_recovery:{self.password}@127.0.0.1:{self.port}/postgres?sslmode=disable"

    def run(self, tool, *args, password=False):
        executable = tool + (".exe" if os.name == "nt" else "")
        env = dict(self.env, PGPASSWORD=self.password) if password else self.env
        subprocess.run(
            [str(self.bin_dir / executable), *args],
            env=env, stdin=subprocess.DEVNULL, check=True, timeout=self.timeout + 10,
        )

    def initialize(self):
        # The bootstrap account exists only inside this disposable cluster.
        # Windows must be able to reopen the password file in initdb.
        password_file = NamedTemporaryFile(mode="w", dir=self.data.parent, delete=False)
        try:
            with password_file:
                password_file.write(self.password + "\n")
            self.run(
                "initdb", "-D", str(self.data), "--no-locale", "--encoding=UTF8",
                "--username=rf_recovery", "--auth=scram-sha-256",
                "--pwfile", password_file.name,
            )
        finally:
            Path(password_file.name).unlink(missing_ok=True)

    def create_starter_database(self):
        self.verify_own_instance()
        name = "rf_forge_test_" + secrets.token_hex(8)
        self.run("createdb", "--host=127.0.0.1", "--port", str(self.port),
                 "--maintenance-db=postgres", "--username=rf_recovery", "--no-password",
                 name, password=True)
        return self.url.rsplit("/", 1)[0] + "/" + name + "?sslmode=disable"

    def verify_own_instance(self):
        lines = self.pid_file.read_text().splitlines()
        check(
            len(lines) > 4 and Path(lines[1]).resolve() == self.data
            and lines[3] == str(self.port) and lines[4] == "",
            "The private PostgreSQL PID file does not match the test cluster",
        )

    def start(self):
        check(not self.pid_file.exists(), "Private PostgreSQL is already running")
        options = ["-h", "127.0.0.1", "-p", str(self.port)]
        if os.name != "nt":
            options += ["-k", ""]
        self.run(
            "pg_ctl", "-D", str(self.data), "-l", str(self.log), "-o", shlex.join(options),
            "-w", "-t", str(self.timeout), "start",
        )
        self.verify_own_instance()

    def stop(self):
        self.verify_own_instance()
        self.run(
            "pg_ctl", "-D", str(self.data), "-w", "-t", str(self.timeout), "-m", "fast", "stop",
        )
        check(not self.pid_file.exists(), "Private PostgreSQL did not stop")


def json_request(*args, **kwargs):
    content, _ = request(*args, **kwargs)
    return json.loads(content)


def check_database(port, ready):
    status = "healthy" if ready else "unhealthy"
    report = json_request(port, "GET", "/health/ready", 200 if ready else 503)
    check(
        any(item["name"] == "database" and item["status"] == status for item in report["checks"]),
        f"Readiness did not report a {status} database",
    )


def wait_for_recovery(port, timeout):
    deadline = monotonic() + timeout
    while True:
        request(port, "GET", "/health/live", 200)
        try:
            check_database(port, ready=True)
            return
        except AssertionError:
            if monotonic() >= deadline:
                raise
        sleep(0.2)


@dataclass(frozen=True)
class User:
    id: int
    email: str
    token: str


@dataclass(frozen=True)
class Artifacts:
    post: dict
    upload_key: str
    upload_content: bytes


def credentials(email):
    return {"email": email, "password": AUTH_PASSWORD}


def assert_identity(port, user):
    identity = json_request(port, "GET", "/me", 200, token=user.token)
    check(identity["user_id"] == user.id and identity["email"] == user.email, "Wrong JWT identity")


def register(port, index):
    email = f"recovery-{index}@example.com"
    registered = json_request(port, "POST", "/auth/register", 201, payload=credentials(email))
    check(registered["email"] == email, "Registration returned a different email")
    login = json_request(port, "POST", "/auth/login", 200, payload=credentials(email))
    user = User(registered["id"], email, login["token"])
    assert_identity(port, user)
    return user


def parallel(items, action):
    # Align the start of each wave and cap concurrency below the app's four
    # authentication permits. Each worker uses its own HTTP connections.
    barrier = Barrier(USERS)

    def start(item):
        barrier.wait(timeout=15)
        return action(item)

    with ThreadPoolExecutor(max_workers=USERS) as pool:
        return list(pool.map(start, items))


def send_upload(port, expected, user, payload):
    return upload(port, expected, user.token, payload, f'name="file"; filename="{UPLOAD_FILENAME}"')


def publish(port, user, phase):
    payload = {"title": f"{phase} by {user.email}", "body": f"Post by account {user.id}"}
    post = json_request(port, "POST", "/posts", 201, token=user.token, payload=payload)
    check(
        all(post[name] == value for name, value in payload.items()) and post["user_id"] == user.id,
        "Post write returned data for the wrong user",
    )
    data = f"{phase}: user {user.id}".encode("utf-8") + b"\x00\xff"
    result = json.loads(send_upload(port, 201, user, data))
    check(result["filename"] == UPLOAD_FILENAME, "Upload changed the supplied filename")
    key = result["path"]
    check(
        re.fullmatch(rf"uploads/{user.id}/[a-f0-9-]+", key) is not None,
        "Upload key is outside the uploader's namespace",
    )
    check_database(port, ready=True)
    return Artifacts(post, key, data)


def reject_foreign_writes(port, users, artifacts):
    def attempt(index):
        visitor = users[index]
        original = artifacts[(index + 1) % USERS].post
        path = f"/posts/{original['id']}"
        request(
            port, "PUT", path, 404, token=visitor.token,
            payload={"title": "Unexpected edit", "body": "Forbidden"},
        )
        request(port, "DELETE", path, 404, token=visitor.token)

    parallel(range(USERS), attempt)


def assert_state(port, storage, artifacts):
    uploaded = {item.upload_key: item.upload_content for item in artifacts}
    check(len(uploaded) == len(artifacts), "Multiple uploads returned the same object key")
    disk = {path.relative_to(storage).as_posix(): path for path in storage.rglob("*") if path.is_file()}
    check(disk.keys() == uploaded.keys(), "Upload objects are missing or include an unexpected file")
    for key, content in uploaded.items():
        check(disk[key].read_bytes() == content, "Persisted upload bytes changed")
    listed = json_request(port, "GET", "/posts", 200)
    check(
        sorted(listed, key=lambda post: post["id"])
        == sorted((item.post for item in artifacts), key=lambda post: post["id"]),
        "Post list does not match the acknowledged writes",
    )
    for item in artifacts:
        post = json_request(port, "GET", f"/posts/{item.post['id']}", 200)
        check(post == item.post, "A persisted post was changed or deleted")


def exercise(binary, work, env, postgres, timeout):
    storage = Path(env["RF_STORAGE_ROOT"])
    with running_app(binary, work, env, timeout) as port:
        users = parallel(range(USERS), lambda index: register(port, index))
        check(len({user.id for user in users}) == USERS, "Registration reused a user ID")
        artifacts = parallel(users, lambda user: publish(port, user, "Before recovery"))
        reject_foreign_writes(port, users, artifacts)
        assert_state(port, storage, artifacts)
        print(f"{USERS} concurrent users created separate posts and uploads", flush=True)

        # A signed JWT alone cannot prove that its session is still active.
        # Keep a second, already revoked login for the outage and restart.
        account = credentials(users[0].email)
        revoked = json_request(port, "POST", "/auth/login", 200, payload=account)["token"]
        request(port, "POST", "/auth/logout", 204, token=revoked)
        request(port, "GET", "/me", 401, token=revoked)
        postgres.stop()
        request(port, "GET", "/health/live", 200)
        check_database(port, ready=False)
        request(port, "GET", "/me", 401)

        def unavailable(method, path, **kwargs):
            result = json_request(port, method, path, 503, **kwargs)
            check(result == {"error": "Service unavailable"}, f"Unexpected error body for {path}")

        for token in (revoked, users[0].token):
            unavailable("GET", "/me", token=token)
        unavailable("POST", "/auth/login", payload=account)
        pending = credentials("recovery-after-outage@example.com")
        unavailable("POST", "/auth/register", payload=pending)
        unavailable("GET", "/posts")
        unavailable("GET", f"/posts/{artifacts[0].post['id']}")
        unavailable("POST", "/posts", token=users[0].token,
                    payload={"title": "Rejected write", "body": "PostgreSQL is down"})
        send_upload(port, 503, users[0], b"must not persist")
        request(port, "GET", "/health/live", 200)
        print("PostgreSQL stopped: live 200, ready 503, database operations failed", flush=True)

        postgres.start()
        wait_for_recovery(port, timeout)
        request(port, "POST", "/auth/login", 401, payload=pending)
        request(port, "POST", "/auth/register", 201, payload=pending)
        request(port, "POST", "/auth/register", 409, payload=pending)
        print("Registration refused while offline and created exactly one account after recovery", flush=True)
        request(port, "GET", "/me", 401, token=revoked)
        assert_identity(port, users[0])
        assert_state(port, storage, artifacts)
        new_artifacts = parallel(users, lambda user: publish(port, user, "After recovery"))
        reject_foreign_writes(port, users, new_artifacts)
        artifacts.extend(new_artifacts)
        assert_state(port, storage, artifacts)
        check_database(port, ready=True)
        print("Same app process recovered and accepted new writes", flush=True)

    with running_app(binary, work, env, timeout) as port:
        request(port, "GET", "/me", 401, token=revoked)
        for user in users:
            assert_identity(port, user)
        assert_state(port, storage, artifacts)
        check_database(port, ready=True)
        print("Posts, original tokens and separate upload bytes survived app restart", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True, help="Compiled reference-app executable")
    parser.add_argument("--postgres-bin", type=Path, help="Directory containing initdb and pg_ctl")
    parser.add_argument("--timeout", type=int, default=60, help="Startup/recovery deadline in seconds")
    args = parser.parse_args()
    if os.name == "nt":
        e2e["ensure_windows_console"]()
    if not 1 <= args.timeout <= 300:
        parser.error("--timeout must be between 1 and 300")
    binary = args.binary.resolve(strict=True)
    try:
        bin_dir = postgres_bin(args.postgres_bin)
    except (OSError, ValueError) as error:
        parser.error(str(error))

    with TemporaryDirectory(prefix="rf-reference-recovery-") as directory:
        work = Path(directory).resolve()
        postgres = Postgres(bin_dir, work, args.timeout)
        try:
            postgres.initialize()
            postgres.start()
            env = test_environment(work)
            env.update(APP_ENV="production", DATABASE_URL=postgres.url, PORT="0")
            exercise(binary, work, env, postgres, args.timeout)
        except Exception:
            if postgres.log.is_file():
                print(postgres.log.read_text(errors="replace"), file=sys.stderr)
            raise
        finally:
            if postgres.pid_file.exists():
                postgres.stop()
    print("RustForge native PostgreSQL recovery and concurrent HTTP journey passed")


if __name__ == "__main__":
    main()
