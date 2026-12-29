#!/usr/bin/env python3
"""Build the locked release and run the reference API and a fresh Forge project."""

import argparse
import json
import os
from pathlib import Path
from runpy import run_path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
RECOVERY = run_path(str(SCRIPTS / "reference-app-recovery.py"))
STARTER = run_path(str(SCRIPTS / "forge-starter-e2e.py"))


def test_environment():
    # Every database, mail directory and key belongs to this run. In
    # particular do not forward a caller's smoke database or Compose override.
    blocked = {"DATABASE_URL", "JWT_SECRET", "MAIL_FROM", "MAIL_MAILBOX",
               "POSTGRES_PASSWORD", "APP_IMAGE", "RF_FORGE_TEST_POSTGRES_URL",
               "RF_STORAGE_ROOT", "HOST", "PORT", "APP_ENV", "COMPOSE_FILE",
               "COMPOSE_PROJECT_NAME", "RF_TLS_CERT_FILE", "RF_TLS_KEY_FILE", "RF_TRANSPORT_BIN",
               "JWT_SECRET_FILE", "DATABASE_URL_FILE"}
    return {name: value for name, value in os.environ.items()
            if name.upper() not in blocked and not name.upper().startswith(("SMTP_", "SMOKE_", "PG"))}


def executables(output):
    return STARTER["cargo_binaries"](output, ("forge", "reference-app", "rf-transport"))


def target_directory(env):
    # A binary can live one level deeper when a target triple is selected.
    # Cargo's metadata always gives us the actual root, including overrides.
    result = subprocess.run(
        [env.get("CARGO", "cargo"), "metadata", "--locked", "--no-deps", "--format-version=1"],
        cwd=ROOT, env=env, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8",
    )
    path = json.loads(result.stdout).get("target_directory")
    if not isinstance(path, str) or not Path(path).is_absolute():
        raise ValueError("Cargo did not report an absolute target directory")
    return Path(path)


def run(*command, env):
    subprocess.run(command, cwd=ROOT, env=env, check=True, stdin=subprocess.DEVNULL)


def step(description):
    print(f"> {description}", flush=True)


def verify(args):
    env = test_environment()
    postgres = args.postgres or args.postgres_bin is not None
    step("Build locked release binaries for Forge and the reference API")
    if not args.list:
        if postgres:
            bin_dir = RECOVERY["postgres_bin"](args.postgres_bin, ("initdb", "pg_ctl", "createdb"))
        output = subprocess.run(
            [env.get("CARGO", "cargo"), "build", "--locked", "--release",
             "--message-format=json-render-diagnostics", "-p", "forge-cli", "-p", "reference-app", "-p", "rf-transport"],
            cwd=ROOT, env=env, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8",
        )
        forge, reference, transport = executables(output.stdout)
        env["RF_TRANSPORT_BIN"] = str(transport)
        api = (sys.executable, SCRIPTS / "reference-app-e2e.py", "--binary", reference)
        starter = (sys.executable, SCRIPTS / "forge-starter-e2e.py", "--forge", forge,
                   "--target-dir", target_directory(env))

    step("SQLite reference API, rejected queue insert, mail recovery and restart")
    if not args.list:
        run(*api, env=env)
    step("Generated SQLite API, JWT, migrations, worker and graceful shutdown"
         + (" including ML-KEM HTTPS" if args.smtp else ""))
    if not args.list:
        run(*starter, *(["--https"] if args.smtp else []), env=env)

    if args.smtp:
        step("Signup with authenticated SMTP, TLS, STARTTLS and rejection of invalid certificates")
        if not args.list:
            run(*api, "--smtp", env=env)

    if postgres:
        step("Private PostgreSQL cluster, reference API and generated API on separate databases")
        if not args.list:
            with TemporaryDirectory(prefix="rf-release-pg-") as directory:
                server = RECOVERY["Postgres"](bin_dir, Path(directory).resolve(), 60)
                try:
                    server.initialize()
                    server.start()
                    starter_url = server.create_starter_database()
                    run(*api, env=dict(env, SMOKE_DATABASE_URL=server.url))
                    run(*starter, "--postgres", env=dict(env, RF_FORGE_TEST_POSTGRES_URL=starter_url))
                finally:
                    if server.pid_file.exists():
                        server.stop()
        step("PostgreSQL outage, recovery in the same process and concurrent users")
        if not args.list:
            run(sys.executable, SCRIPTS / "reference-app-recovery.py",
                "--binary", reference, "--postgres-bin", bin_dir, env=env)
    if args.compose:
        step("Docker Compose reference deployment, ML-KEM staging, database outage and backup restore")
        if not args.list:
            with socket.socket() as selection:
                selection.bind(("127.0.0.1", 0))
                port = selection.getsockname()[1]
            run("bash", "scripts/reference-app-smoke.sh",
                env=dict(env, SMOKE_CONTAINER="1", SMOKE_STAGING="1", SMOKE_PORT=str(port)))
        step("Generated Compose projects with SQLite and PostgreSQL")
        if not args.list:
            run(*starter, "--compose", env=env)
            run(*starter, "--compose", "--postgres", env=env)
    if not args.list:
        print("All selected release E2E checks passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--list", action="store_true", help="Show the plan without running it")
    parser.add_argument("--postgres", action="store_true", help="Start private PostgreSQL clusters")
    parser.add_argument("--postgres-bin", type=Path,
                        help="Directory with initdb, pg_ctl and createdb. Enables --postgres.")
    parser.add_argument("--smtp", action="store_true",
                        help="Run local signup and SMTP TLS checks with temporary OpenSSL certificates")
    parser.add_argument("--compose", action="store_true",
                        help="Also test Linux containers with Bash and Docker Compose")
    args = parser.parse_args()
    try:
        verify(args)
    except (OSError, ValueError, AssertionError, subprocess.SubprocessError) as error:
        print(f"Release E2E failed. {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
