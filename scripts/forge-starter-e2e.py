"""Build a fresh API project, then test its release binary without Cargo."""

import argparse
import base64
import hmac
import http.client
import json
import os
from pathlib import Path
import queue
import re
import secrets
import shutil
import signal
import socket
import ssl
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent.parent


def check(ok, reason):
    if not ok:
        raise AssertionError(reason)


def command(cwd, env, *args, timeout=30):
    return subprocess.run(
        args, cwd=cwd, env=env, check=True, timeout=timeout,
        stdout=subprocess.PIPE, text=True, encoding="utf-8",
    ).stdout


def cargo_binaries(output, names):
    """Resolve exact Cargo artifacts, including explicit target triples and .exe."""
    binaries = {}
    for line in output.splitlines():
        message = json.loads(line)
        if message.get("reason") != "compiler-artifact" or not message.get("executable"):
            continue
        name = message["target"]["name"]
        if name in names and "bin" in message["target"]["kind"]:
            path = Path(message["executable"]).resolve(strict=True)
            if not path.is_file():
                raise ValueError(f"Missing Cargo binary for {name}")
            if name in binaries and binaries[name] != path:
                raise ValueError(f"Ambiguous build output for {name}")
            binaries[name] = path
    if set(binaries) != set(names):
        raise ValueError("Cargo did not build all requested binaries")
    return tuple(binaries[name] for name in names)


def starter_executable(project, env):
    # Forge has already run the optimized application. Ask Cargo for the
    # current artifact, avoiding stale output from another target or profile.
    output = command(project, env, env.get("CARGO", "cargo"), "build", "--locked", "--offline",
                     "--release", "--bin", "release-demo", "--message-format=json-render-diagnostics",
                     timeout=5400)
    return cargo_binaries(output, ("release-demo",))[0]


def ensure_windows_console():
    # CTRL_BREAK_EVENT must be sent to one process group on our console.
    from ctypes import WinDLL, WinError, byref, get_last_error
    from ctypes.wintypes import DWORD

    kernel32 = WinDLL("kernel32", use_last_error=True)
    if not kernel32.GetConsoleProcessList(byref(DWORD()), 1) and not kernel32.AllocConsole():
        raise WinError(get_last_error())


@contextmanager
def running(work, env, exe, *args):
    parent_pipe = env.get("RF_SHUTDOWN_MODE") == "stdin"
    process = subprocess.Popen(
        [exe, *args], cwd=work, env=env,
        stdin=subprocess.PIPE if parent_pipe else subprocess.DEVNULL,
        stdout=subprocess.PIPE, text=True, encoding="utf-8", errors="replace",
        creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if os.name == "nt" and not parent_pipe else 0,
    )
    ports = queue.SimpleQueue()

    scheme = "https" if env.get("RF_TLS_CERT_FILE") else "http"

    def log():
        with process.stdout as lines:
            for line in lines:
                address = re.fullmatch(rf"Listening on {scheme}://127\.0\.0\.1:(\d+)", line.strip())
                if address:
                    ports.put(int(address[1]))
        ports.put(None)

    reader = threading.Thread(target=log, daemon=True)
    reader.start()
    try:
        if args:
            yield process
        else:
            try:
                port = ports.get(timeout=30)
            except queue.Empty as error:
                raise AssertionError("Server did not announce its port") from error
            check(port is not None, "Server exited before listening")
            yield port
        check(process.poll() is None, "Child exited prematurely")
        if parent_pipe:
            process.stdin.close()
        else:
            process.send_signal(signal.CTRL_BREAK_EVENT if os.name == "nt" else signal.SIGTERM)
        check(process.wait(timeout=25) == 0, f"Unclean stop for {args or 'HTTP'}")
    finally:
        if process.stdin is not None:
            process.stdin.close()
        if process.poll() is None:
            process.kill()
            process.wait(timeout=10)
        reader.join(timeout=5)


def request(port, method, path, expected, payload=None, token=None, *, ca=None):
    if ca is None:
        client = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    else:
        from staging_tls import Connection
        client = Connection(port, ca)
    try:
        body = json.dumps(payload, ensure_ascii=False).encode() if payload is not None else None
        headers = {"Content-Type": "application/json"}
        if token is not None:
            headers["Authorization"] = f"Bearer {token}"
        client.request(method, path, body, headers)
        response = client.getresponse()
        data = response.read()
        check(response.status == expected, f"{method} {path} returned {response.status}")
        check(response.getheader("X-Content-Type-Options") == "nosniff", "Missing security header")
        if expected == 401:
            check(response.getheader("WWW-Authenticate") == "Bearer", "Missing challenge")
        return json.loads(data) if data else None
    finally:
        client.close()


def access_token(secret, roles, lifetime=600, *, kind="rf-access+jwt"):
    """Issue an ephemeral fixture for the generated application's JwtManager."""
    def encode(data):
        return base64.urlsafe_b64encode(data).rstrip(b"=")

    now = int(time.time())
    claims = {"sub": "starter@example.test", "user_id": 7, "roles": roles,
              "exp": now + lifetime, "iat": now - 120}
    header = {"alg": "HS256", "typ": kind}
    message = encode(json.dumps(header).encode()) + b"." + encode(json.dumps(claims).encode())
    return (message + b"." + encode(hmac.digest(secret.encode(), message, "sha256"))).decode()


def refused(work, env, exe, reason, *args):
    result = subprocess.run([exe, *args], cwd=work, env=env, timeout=15, capture_output=True)
    check(result.returncode and reason.encode() in result.stderr, f"Expected refusal for {reason}")
    check(b"Listening on " not in result.stdout, "Failed startup advertised a ready listener")


def protected_api(work, env, exe):
    production = dict(env, APP_ENV="production")
    refused(work, production, exe, "JWT_SECRET")
    refused(work, dict(production, JWT_SECRET="a" * 64), exe, "JWT_SECRET")
    refused(work, dict(production, JWT_SECRET="short"), exe, "JWT_SECRET")
    refused(work, production, exe, "--force", "--forge-migrate", "run")
    refused(work, production, exe, "--force", "--forge-console", "queue", "flush")
    command(work, production, exe, "--forge-console", "queue", "flush", "--hours", "168", "--force")
    key = secrets.token_hex(32)
    production["JWT_SECRET"] = key
    no_db = production.copy()
    del no_db["DATABASE_URL"]
    refused(work, no_db, exe, "DATABASE_URL")
    viewer = access_token(key, ["viewer"])
    editor = access_token(key, ["editor"])
    collection = "/api/posts"
    with running(work, production, exe) as port:
        request(port, "GET", "/health/live", 200)
        request(port, "GET", "/health/ready", 200)
        request(port, "GET", collection, 401)
        request(port, "GET", collection, 401, token=access_token(key, ["editor"], -90))
        for kind in ("JWT", "rf-refresh+jwt"):
            request(port, "GET", collection, 401, token=access_token(key, ["editor"], kind=kind))
        request(port, "POST", collection, 401, {"title": "Unauthenticated"})
        request(port, "POST", collection, 403, {"title": "Forbidden"}, viewer)
        before = request(port, "GET", collection, 200, token=viewer)["data"]
        check(len(before) == 1, "An unauthorized write persisted")
        created = request(port, "POST", collection, 201, {"title": "Editor"}, editor)["data"]
        path = f"{collection}/{created['id']}"
        for method in ("PUT", "PATCH", "DELETE"):
            request(port, method, path, 403, {"title": "Forbidden"}, viewer)
        check(request(port, "GET", path, 200, token=viewer)["data"] == created,
              "A viewer changed a record")
        request(port, "DELETE", path, 204, token=editor)
        check(request(port, "GET", collection, 200, token=viewer)["data"] == before,
              "Editor deletion affected another record")


def protected_https(work, env, exe):
    """Require the same authenticated API on a fresh ML-KEM-only TLS listener."""
    from db_tls_fixture import make_certs
    from staging_tls import executable
    executable()
    with tempfile.TemporaryDirectory(prefix="rf-starter-tls-") as directory:
        path = Path(directory).resolve()
        make_certs("openssl", path, "ML-DSA-65", loopback_ip=True)
        secret = secrets.token_hex(32)
        secured = dict(env, APP_ENV="production", JWT_SECRET=secret,
                       RF_TLS_CERT_FILE=str(path / "server.crt"))
        refused(work, secured, exe, "both RF_TLS_CERT_FILE and RF_TLS_KEY_FILE")
        secured["RF_TLS_KEY_FILE"] = str(path / "server.key")
        with running(work, secured, exe) as port:
            ca = path / "fixture-ca.pem"
            request(port, "GET", "/health/ready", 200, ca=ca)
            request(port, "GET", "/api/posts", 401, ca=ca)
            response = request(port, "GET", "/api/posts", 200,
                               token=access_token(secret, ["viewer"]), ca=ca)
            check(isinstance(response["data"], list), "Unexpected TLS collection")
            try:
                request(port, "GET", "/health/ready", 200, ca=path / "wrong-ca.pem")
            except ssl.SSLCertVerificationError:
                pass
            else:
                raise AssertionError("Starter accepted the wrong certificate authority")
            request(port, "GET", "/health/live", 200, ca=ca)
    print("Generated HTTPS API verified over TLS 1.3 MLKEM768 with JWT and ML-DSA-65")


def partition_guard(work, env, exe, migrate):
    """An attached partition in a second schema must survive a refused fresh."""
    folder = work / "src/migrations/99999999999999_partition_probe"
    folder.mkdir()
    (folder / "up.sql").write_text("""
        CREATE SCHEMA forge_partition_test;
        CREATE TABLE forge_parent (id int) PARTITION BY LIST (id);
        CREATE TABLE forge_partition_test.child PARTITION OF forge_parent FOR VALUES IN (1);
        INSERT INTO forge_parent VALUES (1);
    """, encoding="utf-8")
    (folder / "down.sql").write_text("""
        DO $$ BEGIN
            IF (SELECT count(*) FROM forge_partition_test.child WHERE id = 1) <> 1 THEN
                RAISE EXCEPTION 'lost partition data';
            END IF;
        END $$;
        DROP TABLE forge_partition_test.child;
        DROP TABLE forge_parent;
        DROP SCHEMA forge_partition_test;
    """, encoding="utf-8")
    migrate("run")
    refused(work, env, exe, "partitioned tables", "--forge-migrate", "fresh")
    check("Rolled back" in migrate("rollback", "1"), "Could not restore the partition fixture")


def exercise(work, env, exe, postgres, https=False):
    def console(*args):
        # Only the long-lived children in running() receive a supervisor pipe.
        # A one-shot worker runs to completion with its normal signal handler.
        return command(work, dict(env, RF_SHUTDOWN_MODE="signal"), exe, "--forge-console", *args)

    def migrate(*args):
        return command(work, env, exe, "--forge-migrate", *args)

    with running(work, env, exe) as port:
        request(port, "GET", "/health/live", 200)
        request(port, "GET", "/health/ready", 503)
    check("Pending" in migrate("status"), "Expected a fresh database")
    if postgres:
        with ThreadPoolExecutor(max_workers=2) as pool:
            outcomes = list(pool.map(migrate, ["run", "run"]))
        check(sum("Migrated " in line for line in outcomes) == 1, "Concurrent migration conflict")
    else:
        migrate("run")
    check("No migrations" in migrate("run"), "Migrations were applied twice")
    check("Applied (batch 1)" in migrate("status"), "Missing migration ledger")
    check("Rolled back" in migrate("rollback", "1"), "Rollback did not run")
    command(work, dict(env, APP_ENV="production"), exe, "--forge-migrate", "run", "--force")
    inventory = json.loads(console("route", "list", "--json"))
    check({"method": "POST", "path": "/api/posts"} in inventory, "Post route missing")
    # Invalid source proves that the optimized server actually uses the cache.
    (work / "config/app.json").write_text("{", encoding="utf-8")
    title = "Zürich's live report"
    with running(work, env, exe) as port:
        check(request(port, "GET", "/health", 200) == "ok", "Unexpected health response")
        request(port, "GET", "/health/ready", 200)
        request(port, "POST", "/api/posts", 422, {"title": "   "})
        new = request(port, "POST", "/api/posts", 201, {"title": title})["data"]
        check(new["title"] == title, "UTF-8 content changed")
    if postgres:
        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(lambda _: console("queue", "install"), range(2)))
    else:
        for _ in range(2):
            console("queue", "install")
    console("queue", "dispatch", "731", "--queue", "exports")
    with running(work, env, exe, "--forge-console", "queue", "listen", "--queue", "exports") as worker:
        report = work / "storage/reports/731.txt"
        deadline = time.monotonic() + 30
        while not report.exists():
            check(worker.poll() is None, "Worker exited without processing the report")
            check(time.monotonic() < deadline, "Timed out waiting for worker output")
            time.sleep(0.05)
        check(report.read_text(encoding="utf-8").strip() == "Report 731", "Wrong report")
    check("Processed 0" in console("queue", "work", "--once", "--queue", "exports"),
          "Acknowledged job appeared again")
    check("0 failed jobs" in console("queue", "failed"), "Worker recorded failures")
    with running(work, env, exe) as port:
        data = request(port, "GET", "/api/posts", 200)["data"]
        check(data == [new], "Durable HTTP state changed after restart")
        path = f"/api/posts/{new['id']}"
        check(request(port, "GET", path, 200)["data"] == new, "Lookup changed the saved record")
        request(port, "PATCH", path, 422, {"title": " "})
        check(request(port, "GET", path, 200)["data"] == new, "Invalid edit changed the record")
        for method, value in (("PUT", "Updated title"), ("PATCH", "  Zürich 🦀  ")):
            updated = request(port, method, path, 200, {"title": value})["data"]
            check(updated["id"] == new["id"] and updated["title"] == value.strip(),
                  f"{method} changed the wrong record")
        second = request(port, "POST", "/api/posts", 201, {"title": "Second"})["data"]
        request(port, "GET", "/api/posts?limit=101", 422)
        request(port, "GET", "/api/posts?after=-1", 422)
        first_page = request(port, "GET", "/api/posts?limit=1", 200)
        cursor = first_page["meta"]["next_after"]
        check(first_page["data"] == [updated] and cursor == new["id"], "Invalid first page")
        last_page = request(port, "GET", f"/api/posts?limit=1&after={cursor}", 200)
        check(last_page["data"] == [second] and last_page["meta"]["next_after"] is None,
              "Invalid last page")
        check(request(port, "DELETE", path, 204) is None, "Unexpected body for deletion")
        request(port, "GET", path, 404)
        request(port, "DELETE", path, 404)
        request(port, "PUT", path, 404, {"title": "No upsert"})
        check(request(port, "GET", "/api/posts", 200)["data"] == [second],
              "Deleting one record affected another")
    protected_api(work, env, exe)
    migrate("refresh", "DatabaseSeeder")
    migrate("seed", "DatabaseSeeder")
    refused(work, env, exe, "Unknown database seeder", "--forge-migrate", "refresh", "MissingSeeder")
    if postgres:
        partition_guard(work, env, exe, migrate)
    with running(work, env, exe) as port:
        seeded = request(port, "GET", "/api/posts", 200)["data"]
        check([row["title"] for row in seeded] == ["Welcome to RustForge"], "Incorrect seed")
    if https:
        protected_https(work, env, exe)
    console("optimize", "--clear")
    check(not (work / "bootstrap/cache/config.json").exists(), "Settings cache still present")
    check(not (work / "bootstrap/cache/routes.json").exists(), "Route index still present")
    refused(work, env, exe, "Invalid config/app.json")


def compose_smoke(project, env, forge, postgres, app_image=None):
    """Test both generated services, optionally with a prebuilt local image ID."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    project_id = "rf_starter_" + secrets.token_hex(8)
    key = secrets.token_hex(32)
    env = dict(env, RUSTFORGE_PATH=str(ROOT), JWT_SECRET=key)
    for name in ("DATABASE_URL", "POSTGRES_PASSWORD", "COMPOSE_FILE", "COMPOSE_PROFILES"):
        env.pop(name, None)
    extra = []
    postgres_tag = env.get("RF_FORGE_TEST_COMPOSE_POSTGRES_TAG", "18-trixie")
    if postgres:
        password = secrets.token_hex(24)
        env.update(POSTGRES_PASSWORD=password)
        extra = ["--postgres", postgres_tag, "--redis"]
    command(project, env, "cargo", "tree", "--offline", "--depth", "0", timeout=180)
    command(project, env, forge, "deploy", "generate", "--port", str(port), "--kubernetes",
            "--image", "example.test/forge-test:local", *extra)
    docker = ["docker", "compose", "--project-name", project_id, "-f", "docker-compose.yml"]
    service = "release-demo"
    app_image = app_image or env.get("RF_FORGE_TEST_COMPOSE_IMAGE")
    if app_image:
        check(app_image.startswith("sha256:") and len(app_image) == 71
              and all(c in "0123456789abcdef" for c in app_image[7:]),
              "RF_FORGE_TEST_COMPOSE_IMAGE must be a local SHA-256 image ID")
        inspected = command(project, env, "docker", "image", "inspect", "--format", "{{.Id}}", app_image)
        check(inspected.strip() == app_image, "The requested Compose image ID is unavailable locally")
        override = project / f"compose-image-{project_id}.json"
        override.write_text(json.dumps({"services": {
            name: {"image": app_image, "pull_policy": "never"}
            for name in (service, f"{service}-migrate")
        }}), encoding="utf-8")
        docker.extend(["-f", str(override)])

    def compose(*args, timeout=180):
        return command(project, env, *docker, *args, timeout=timeout)

    def wait_ready():
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            try:
                request(port, "GET", "/health/ready", 200)
                return
            except (OSError, http.client.HTTPException, AssertionError):
                time.sleep(0.5)
        raise AssertionError("Compose starter did not become ready")

    compose("config", "--quiet")
    try:
        # Build output must stay visible on CI even during a cold Rust build.
        if not app_image:
            jobs = env.get("CARGO_BUILD_JOBS") or "2"
            subprocess.run([*docker, "build", "--build-arg", f"CARGO_BUILD_JOBS={jobs}"],
                           cwd=project, env=env, check=True, timeout=5400)
        compose("up", "-d", "--no-build", timeout=600)
        wait_ready()
        check(compose("exec", "-T", service, "id", "-u").strip() == "10001",
              "The HTTP service is not running under the expected UID")
        request(port, "GET", "/api/posts", 401)
        editor = access_token(key, ["editor"])
        item = request(port, "POST", "/api/posts", 201, {"title": "Zürich"}, editor)["data"]
        if postgres:
            def pg_query(sql):
                return compose("exec", "-T", "postgres", "sh", "-ec",
                               'PGPASSWORD="$POSTGRES_PASSWORD" exec psql -h /var/run/postgresql '
                               '-U forge -d app -v ON_ERROR_STOP=1 -Atqc "$1"', "query", sql).strip()
            if postgres_tag == "18-trixie":
                check(pg_query("SHOW ssl_groups") == "MLKEM768",
                      "Bundled PostgreSQL did not restrict the TLS group")
                check(pg_query("SELECT EXISTS (SELECT 1 FROM pg_stat_ssl WHERE ssl AND version = 'TLSv1.3')") == "t",
                      "Bundled PostgreSQL has no active TLS 1.3 application connection")
            else:
                compose("exec", "-T", service, "test", "-S",
                        "/run/forge-postgres/.s.PGSQL.5432")
                check(pg_query("SHOW listen_addresses") == "",
                      "Socket-only PostgreSQL configured a TCP listener")
                check(pg_query("SELECT EXISTS (SELECT 1 FROM pg_hba_file_rules "
                               "WHERE type = 'local' AND auth_method = 'scram-sha-256')") == "t",
                      "Bundled PostgreSQL did not configure SCRAM for the Unix socket")
                check(pg_query("SELECT EXISTS (SELECT 1 FROM pg_stat_activity "
                               "WHERE pid <> pg_backend_pid() AND usename = 'forge' "
                               "AND client_addr IS NULL AND backend_type = 'client backend')") == "t",
                      "Bundled PostgreSQL has no active application Unix socket connection")
            redis_port = compose("exec", "-T", "redis", "redis-cli", "-s",
                                 "/run/forge-redis/redis.sock", "--raw", "CONFIG", "GET", "port")
            check(redis_port.strip().splitlines() == ["port", "0"],
                  "Bundled Redis enabled its TCP listener")
            compose("exec", "-T", service, "test", "-S", "/run/forge-redis/redis.sock")
        prefix = ("exec", "-T", service, "/usr/local/bin/forge-app", "--forge-console", "queue")
        compose(*prefix, "install")
        compose(*prefix, "dispatch", "731", "--queue", "exports")
        compose(*prefix, "work", "--queue", "exports", "--once")
        compose("stop", "--timeout", "25", service)
        container = compose("ps", "-a", "-q", service).strip()
        exit_code = command(project, env, "docker", "inspect", "--format",
                            "{{.State.ExitCode}}", container)
        check(exit_code.strip() == "0", "HTTP container did not exit cleanly")
        compose("up", "-d", "--no-deps", "--no-build", "--force-recreate", service)
        wait_ready()
        check(request(port, "GET", "/api/posts", 200, token=editor)["data"] == [item],
              "Database did not survive container replacement")
        check(compose("exec", "-T", service, "cat", "/app/storage/reports/731.txt").strip()
              == "Report 731", "Report did not survive container replacement")
        check("Processed 0" in compose(*prefix, "work", "--queue", "exports", "--once"),
              "Job was replayed after container replacement")
    finally:
        # Unique project name. Never remove shared database or base images.
        cleanup = [] if app_image else ["--rmi", "local"]
        compose("down", "--volumes", *cleanup, timeout=300)
    print("Generated Compose services passed on " + ("PostgreSQL" if postgres else "SQLite"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--forge", type=Path)
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target")
    parser.add_argument("--binary", type=Path, help="Test an already built API starter")
    parser.add_argument("--project", type=Path, help="Matching source project for --binary")
    parser.add_argument("--postgres", action="store_true",
                        help="Use a fresh RF_FORGE_TEST_POSTGRES_URL, or Compose's private PostgreSQL")
    parser.add_argument("--https", action="store_true",
                        help="Also exercise the pure ML-KEM listener with a short-lived ML-DSA chain")
    parser.add_argument("--parent-pipe", action="store_true",
                        help="Request a graceful drain by closing the parent pipe instead of OS signals")
    parser.add_argument("--compose", action="store_true",
                        help="Use an isolated local Docker Compose project, including container replacement")
    args = parser.parse_args()
    if bool(args.project) != bool(args.binary) or bool(args.binary) == bool(args.forge):
        parser.error("supply --forge or both --binary and --project")
    if args.compose and args.https:
        parser.error("--https needs a direct binary or generated application")
    if args.compose and not args.forge:
        parser.error("--compose requires --forge")
    if args.compose and args.parent_pipe:
        parser.error("--parent-pipe needs direct control of the application process")
    if os.name == "nt" and not args.parent_pipe:
        ensure_windows_console()
    env = dict(os.environ, HOST="127.0.0.1", PORT="0", APP_ENV="testing",
               CARGO_NET_OFFLINE="true", CARGO_TARGET_DIR=str(args.target_dir.resolve()),
               DATABASE_URL="sqlite://database/release-test.sqlite?mode=rwc")
    env["RF_SHUTDOWN_MODE"] = "stdin" if args.parent_pipe else "signal"
    for name in ("JWT_SECRET", "RF_TLS_CERT_FILE", "RF_TLS_KEY_FILE"):
        env.pop(name, None)
    pg = env.pop("RF_FORGE_TEST_POSTGRES_URL", "")
    if args.postgres and not args.compose:
        url = urlsplit(pg)
        check(url.scheme in ("postgres", "postgresql") and url.hostname == "127.0.0.1"
              and re.fullmatch(r"/rf_forge_test_[a-z0-9]+", url.path)
              and url.query in ("", "sslmode=disable") and not url.fragment,
              "Use a dedicated empty 127.0.0.1 PostgreSQL database named rf_forge_test_<id>")
        env["DATABASE_URL"] = pg
    with tempfile.TemporaryDirectory(prefix="Forge release Zürich ") as base:
        project = Path(base) / "release-demo"
        if args.forge:
            forge = args.forge.resolve(strict=True)
            command(base, env, forge, "new", "release-demo", "--template", "api",
                    "--framework-path", ROOT)
            shutil.copyfile(ROOT / "Cargo.lock", project / "Cargo.lock")
            if args.compose:
                return compose_smoke(project, env, forge, args.postgres)
            command(project, env, forge, "optimize", timeout=5400)
            verified = command(project, env, forge, "tls:install", "--check", "--framework-path", ROOT,
                               timeout=180)
            check("sqlx-core" in verified, "Generated project does not use the verified SQLx transport")
            exe = starter_executable(project, env)
        else:
            exe = args.binary.resolve(strict=True)
            for path in ("config", "src/migrations"):
                shutil.copytree(args.project / path, project / path)
            command(project, env, exe, "--forge-console", "optimize")
        for name in ("routes.json", "config.json"):
            check((project / "bootstrap/cache" / name).is_file(), f"Missing {name}")
        exercise(project, env, exe, args.postgres, args.https)
    backend = "PostgreSQL" if args.postgres else "SQLite"
    print(f"Forge starter release E2E passed on {backend} with JWT, five HTTP starts and worker shutdown")


if __name__ == "__main__":
    main()
