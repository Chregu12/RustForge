#!/usr/bin/env python3
"""Run SQLx, SeaORM and rf-orm against ephemeral PostgreSQL TLS peers on loopback."""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlencode

from db_tls_fixture import make_certs


ROOT = Path(__file__).resolve().parents[1]


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def stop(server):
    if server.poll() is None:
        server.terminate()
        try:
            server.wait(timeout=10)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()


def start(stack, pg_bin, path, name, group):
    port = free_port()
    data = path / name
    run(pg_bin / "initdb", "-D", data, "--no-locale", "--encoding=UTF8",
        "--username=forge_fixture", "--auth=trust", capture_output=True)
    log = path / f"{name}.log"
    args = [pg_bin / "postgres", "-D", data, "-h", "127.0.0.1", "-p", port]
    if os.name != "nt":
        args += ["-k", str(path)]
    if group:
        args += [
            "-c", "ssl=on", "-c", f"ssl_cert_file={path / 'server.crt'}",
            "-c", f"ssl_key_file={path / 'server.key'}",
            "-c", "ssl_min_protocol_version=TLSv1.3", "-c", f"ssl_groups={group}",
        ]
    with log.open("wb") as output:
        server = subprocess.Popen([str(arg) for arg in args], stdout=output, stderr=output)
    stack.callback(stop, server)
    deadline = time.monotonic() + 15
    while server.poll() is None and time.monotonic() < deadline:
        probe = subprocess.run([str(pg_bin / "pg_isready"), "-h", "127.0.0.1", "-p", str(port),
                                "-U", "forge_fixture", "-q", "-t", "1"], check=False)
        if probe.returncode == 0:
            return port
        time.sleep(0.1)
    raise RuntimeError(f"{name} PostgreSQL did not start:\n{log.read_text(errors='replace')}")


def stop_container(name):
    subprocess.run(["docker", "stop", "-t", "5", name], check=False, capture_output=True)


def start_container(stack, image, path, name, group):
    fixture = path.parent.name.removeprefix("rf-pg-tls-").lower()
    container = f"rf-db-tls-pg-{fixture}-{name}"
    args = ["-c", "shared_buffers=16MB", "-c", "max_connections=20"]
    if group:
        args += ["-c", "ssl=on", "-c", "ssl_cert_file=/certs/server.crt",
                 "-c", "ssl_key_file=/certs/server.key",
                 "-c", "ssl_min_protocol_version=TLSv1.3", "-c", f"ssl_groups={group}"]
    entrypoint = (
        "if [ -f /fixture/server.key ]; then "
        "install -d -m 700 -o postgres -g postgres /certs; "
        "install -m 600 -o postgres -g postgres /fixture/server.key /certs/server.key; "
        "install -m 600 -o postgres -g postgres /fixture/server.crt /certs/server.crt; fi; "
        "exec docker-entrypoint.sh postgres \"$@\""
    )
    run("docker", "run", "--detach", "--rm", "--name", container,
        "--cpus", "0.25", "--memory", "192m", "-p", "127.0.0.1::5432",
        "-e", "POSTGRES_USER=forge_fixture", "-e", "POSTGRES_DB=postgres",
        "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "--entrypoint", "sh",
        "--mount", f"type=bind,source={path},target=/fixture,readonly",
        image, "-eu", "-c", entrypoint, "--", *args, capture_output=True)
    stack.callback(stop_container, container)
    binding = run("docker", "port", container, "5432/tcp", capture_output=True, text=True)
    port = int(binding.stdout.strip().rsplit(":", 1)[1])
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        probe = subprocess.run(["docker", "exec", container, "pg_isready", "-h", "127.0.0.1",
                                "-U", "forge_fixture", "-q", "-t", "1"],
                               check=False, capture_output=True)
        if probe.returncode == 0:
            return port
        time.sleep(1)
    log = subprocess.run(["docker", "logs", container], capture_output=True, check=False, text=True)
    raise RuntimeError(f"{name} PostgreSQL did not start:\n{log.stdout}{log.stderr}")


def url(port, query, name="localhost"):
    return f"postgres://forge_fixture@{name}:{port}/postgres?{urlencode(query)}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    backend = parser.add_mutually_exclusive_group()
    backend.add_argument("--pg-bin", type=Path,
                         default=os.environ.get("PG_BIN"), help="directory with PostgreSQL 18+ binaries")
    backend.add_argument("--docker-image", help="PostgreSQL 18+ image linked with OpenSSL 3.5+")
    parser.add_argument("--openssl", default="openssl", help="OpenSSL executable for fixture certificates")
    parser.add_argument("--certificate-algorithm", default="ML-DSA-65", choices=["ML-DSA-65", "rsa:2048"],
                        help="single algorithm used to generate the test CA and server certificate")
    args = parser.parse_args()
    if args.docker_image:
        provision = start_container
        backend_location = args.docker_image
    else:
        provision = start
        backend_location = args.pg_bin or Path(run("pg_config", "--bindir", capture_output=True, text=True).stdout.strip())
    test = ["cargo", "test", "--locked", "-p", "rf-orm", "--test", "postgres_tls"]
    run(*test, "--no-run", cwd=ROOT)

    with tempfile.TemporaryDirectory(prefix="rf-pg-tls-") as scratch, ExitStack() as stack:
        path = Path(scratch).resolve()
        make_certs(args.openssl, path, args.certificate_algorithm)
        server_files = path
        if args.docker_image:
            server_files = path / "server-files"
            server_files.mkdir(mode=0o700)
            for filename in ("server.crt", "server.key"):
                shutil.copy2(path / filename, server_files / filename)
        pure = provision(stack, backend_location, server_files, "pure", "MLKEM768")
        classical = provision(stack, backend_location, server_files, "classical", "X25519")
        hybrid = provision(stack, backend_location, server_files, "hybrid", "X25519MLKEM768")
        clear = provision(stack, backend_location, server_files, "clear", None)
        tls = {"sslmode": "verify-full", "sslrootcert": path / "fixture-ca.pem", "hostaddr": "127.0.0.1"}
        env = {
            **os.environ,
            "RF_PG_TLS_PURE": url(pure, tls),
            "RF_PG_TLS_WRONG_NAME": url(pure, tls, name="mismatch.invalid"),
            "RF_PG_TLS_UNTRUSTED": url(pure, {**tls, "sslrootcert": path / "wrong-ca.pem"}),
            "RF_PG_TLS_CLASSICAL": url(classical, tls),
            "RF_PG_TLS_HYBRID": url(hybrid, tls),
            "RF_PG_TLS_UNAVAILABLE": url(clear, {"hostaddr": "127.0.0.1"}),
            "RF_PG_TLS_LOCAL_PLAINTEXT": url(clear, {"sslmode": "disable", "hostaddr": "127.0.0.1"}),
        }
        env.pop("PGSSLMODE", None)
        run(*test, "--", "--include-ignored", cwd=ROOT, env=env)


if __name__ == "__main__":
    main()
