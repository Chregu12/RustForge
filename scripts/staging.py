#!/usr/bin/env python3
"""Operate the private, persistent RustForge Linux rehearsal on a local Docker daemon."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import asdict, dataclass, replace
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import tarfile
import subprocess
import sys
from tempfile import NamedTemporaryFile, TemporaryDirectory

from staging_backup import backup, read_backup, regular, restore_payload, verify_backup
from staging_checks import (Probe, check, drill, exercise, load_test, preview_upgrade,
                            verify_handshakes, verify_transition)

ROOT = Path(__file__).resolve().parents[1]
COMPOSE = ROOT / "examples/reference-app/staging/compose.yml"
STATE = ROOT / ".rustforge/staging"
SETTINGS = STATE / "active.json"
CREDENTIALS = STATE / "secrets"


@contextmanager
def state_directory(path):
    """Temporarily select a separately managed deployment, including its own secrets."""
    global STATE, CREDENTIALS, SETTINGS
    original = STATE, CREDENTIALS, SETTINGS
    STATE, CREDENTIALS, SETTINGS = path, path / "secrets", path / "active.json"
    try:
        yield
    finally:
        STATE, CREDENTIALS, SETTINGS = original


def command(*args, **opts):
    return subprocess.run(list(args), check=True, timeout=opts.pop("timeout", 180),
                          stdout=opts.pop("stdout", subprocess.PIPE), **opts).stdout


def docker(*args, **opts):
    return command("docker", *args, **opts)


def require_local_linux():
    host = os.environ.get("DOCKER_HOST") if not os.environ.get("DOCKER_CONTEXT") else None
    if not host:
        host = docker("context", "inspect", "--format", "{{.Endpoints.docker.Host}}").decode().strip()
    check(host.startswith(("unix:///", "npipe:////./pipe/")), "Select a local Docker socket before staging")
    check(docker("info", "--format", "{{.OSType}}").strip() == b"linux", "Linux Docker required")


def ensure_private(path):
    check(not path.is_symlink(), f"Refusing symlink at {path}")
    path.mkdir(exist_ok=True, mode=0o700)
    if os.name == "posix":
        meta = path.stat()
        check(meta.st_uid == os.getuid() and not (meta.st_mode & 0o077),
              f"Use a private directory owned by the current account (mode 0700) at {path}")


@contextmanager
def operation_lock():
    """The OS releases this lock even if a command is interrupted."""
    path = STATE / "operation.lock"
    check(not path.is_symlink(), "Unexpected staging lock symlink")
    with path.open("a+b") as lock:
        if lock.tell() == 0:
            lock.write(b"\0")
            lock.flush()
        lock.seek(0)
        try:
            if os.name == "nt":
                import msvcrt
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            raise RuntimeError("Another staging operation is active or the lock failed") from error
        yield


def save_json(path, data):
    with NamedTemporaryFile(mode="w", dir=path.parent, encoding="utf-8", delete=False) as handle:
        draft = Path(handle.name)
        json.dump(data, handle, indent=2)
        handle.write("\n")
        handle.flush()
        os.fsync(handle.fileno())
    try:
        draft.replace(path)
    finally:
        draft.unlink(missing_ok=True)


SERVER_NAMES = {
    "edge": "DNS:localhost,IP:127.0.0.1",
    "app": "DNS:app,IP:127.0.0.1",
    "smtp": "DNS:mailpit,IP:127.0.0.1",
    "postgres": "DNS:postgres,IP:127.0.0.1",
}
CERT_FILES = ["ca.pem", *(f"{name}.{ext}" for name in SERVER_NAMES for ext in ("pem", "key"))]


def issue_certificates(directory):
    def openssl(*args):
        command("openssl", *args, cwd=directory, stderr=subprocess.PIPE, timeout=30)

    check(b"ML-DSA-65" in command("openssl", "list", "-signature-algorithms", timeout=10),
          "OpenSSL 3.5+ with ML-DSA-65 required for staging certificates")
    # The CA key never goes into a container or a system trust store.
    openssl("req", "-x509", "-newkey", "ML-DSA-65", "-nodes", "-days", "32", "-subj",
            "/CN=RustForge local rehearsal", "-keyout", "ca.key", "-out", "ca.pem",
            "-addext", "subjectKeyIdentifier=hash",
            "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    for name, san in SERVER_NAMES.items():
        openssl("req", "-new", "-newkey", "ML-DSA-65", "-nodes", "-subj",
                f"/CN={name}", "-keyout", f"{name}.key", "-out", f"{name}.csr")
        (directory / "leaf.cfg").write_text(
            f"subjectAltName={san}\nkeyUsage=critical,digitalSignature\n"
            "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n"
            "extendedKeyUsage=serverAuth\nbasicConstraints=critical,CA:FALSE\n", encoding="ascii")
        openssl("x509", "-req", "-in", f"{name}.csr", "-CA", "ca.pem", "-CAkey",
                "ca.key", "-CAcreateserial", "-days", "30", "-extfile", "leaf.cfg",
                "-out", f"{name}.pem")
        openssl("verify", "-x509_strict", "-purpose", "sslserver", "-CAfile", "ca.pem",
                f"{name}.pem")


def provision(renew=False):
    if CREDENTIALS.exists():
        ensure_private(CREDENTIALS)
        if not renew:
            return
    else:
        check(not SETTINGS.exists(), "Missing existing staging credentials. Restore them first.")
    with TemporaryDirectory(dir=STATE) as temp:
        temp = Path(temp)
        issue_certificates(temp)
        if not CREDENTIALS.exists():
            db_password = secrets.token_hex(32)
            smtp_password = secrets.token_hex(32)
            values = {
                "jwt": secrets.token_hex(32),
                "admin": secrets.token_hex(32),
                "db-user": db_password,
                "db-url": (f"postgres://rf_app:{db_password}@postgres:5432/rustforge"
                           "?sslmode=verify-full&sslrootcert=/run/secrets/ca"),
                "smtp": smtp_password,
                "smtp-auth": f"rustforge:{smtp_password}",
            }
            for filename, value in values.items():
                (temp / filename).write_text(value + "\n", encoding="ascii")
            ensure_private(CREDENTIALS)
        else:
            values = {}
        # File-backed Compose secrets preserve their host file modes. The enclosing
        # directories are owner-only, individual bind mounts must work for non-root UIDs.
        for name in (*CERT_FILES, *values):
            (temp / name).chmod(0o444 if os.name == "posix" else 0o600)
            (temp / name).replace(CREDENTIALS / name)


def check_credentials():
    # Never attach a legacy PostgreSQL volume to a different major version.
    ensure_private(CREDENTIALS)
    for name in [*CERT_FILES, "db-user", "db-url", "jwt", "admin", "smtp", "smtp-auth"]:
        entry = CREDENTIALS / name
        check(entry.is_file() and not entry.is_symlink(),
              "Incomplete or legacy credentials. Migrate into a fresh staging project first.")
    password = (CREDENTIALS / "db-user").read_text(encoding="ascii").strip()
    url = (CREDENTIALS / "db-url").read_text(encoding="ascii").strip()
    check(re.fullmatch(r"[a-f0-9]{64}", password)
          and url == f"postgres://rf_app:{password}@postgres:5432/rustforge"
                     "?sslmode=verify-full&sslrootcert=/run/secrets/ca",
          "Unexpected staging database transport. Restore the verified connection settings.")


def rotate_certificates(stage):
    """Retain the working pure ML-KEM configuration until every peer passes."""
    check_credentials()
    with TemporaryDirectory(dir=STATE) as path:
        previous = Path(path)
        for name in CERT_FILES:
            shutil.copy2(CREDENTIALS / name, previous / name)
        try:
            provision(renew=True)
            stage.up(recreate=True)
            report = verify_handshakes(stage)
            Probe(stage).database_transport()
            return report
        except (Exception, KeyboardInterrupt):
            for name in CERT_FILES:
                (previous / name).replace(CREDENTIALS / name)
            stage.up(recreate=True)
            raise


def local_image(image):
    if not image:
        docker("buildx", "build", "--load", "--resource", "memory=1536m",
               "--resource", "cpu-quota=100000", "--resource", "cpu-period=100000",
               "--build-arg", "CARGO_BUILD_JOBS=1", "--iidfile", str(STATE / "build-id"),
               str(ROOT), timeout=7200, stdout=None)
        image = (STATE / "build-id").read_text(encoding="ascii").strip()
    check(not image.startswith("-"), "Invalid image reference")
    identity = docker("image", "inspect", "--format", "{{.Id}}", image).decode().strip()
    check(re.fullmatch("sha256:[0-9a-f]{64}", identity), "Expected one complete local Docker image ID")
    return identity


@dataclass(frozen=True)
class Stage:
    project: str
    image: str
    port: int
    previous: str | None = None

    @property
    def secrets(self):
        return CREDENTIALS

    def compose(self, *args, **opts):
        check(re.fullmatch("rustforge-(stage|restore|drill)-[0-9a-f]{12}", self.project),
              "Invalid staging project")
        check(re.fullmatch("sha256:[0-9a-f]{64}", self.image), "Invalid image ID")
        check(1024 <= self.port <= 65535, "Invalid HTTPS port")
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith(("COMPOSE_", "RF_STAGE_"))}
        env.update(RF_STAGE_IMAGE=self.image, RF_STAGE_DIR=CREDENTIALS.as_posix(),
                   RF_STAGE_PORT=str(self.port), COMPOSE_DISABLE_ENV_FILE="1")
        return docker("compose", "-p", self.project, "-f", str(COMPOSE), *args, env=env, **opts)

    def execute(self, service, *args, **opts):
        return self.compose("exec", "-T", service, *args, **opts)

    def up(self, *, recreate=False):
        self.compose("up", "-d", "--no-build", "--wait", "--wait-timeout", "300",
                     *(["--force-recreate"] if recreate else []), timeout=360)
        container = self.compose("ps", "-q", "app").decode().strip()
        check(docker("inspect", "--format", "{{.Image}}", container).decode().strip() == self.image,
              "Running application differs from the selected image")
        Probe(self).ready()

    def save(self):
        check(re.fullmatch("rustforge-(stage|restore)-[0-9a-f]{12}", self.project),
              "Only a persistent stage can be saved")
        save_json(SETTINGS, asdict(self))

    def require_empty_recovery(self):
        check(re.fullmatch(r"rustforge-restore-[0-9a-f]{12}", self.project)
              and not SETTINGS.exists() and not SETTINGS.is_symlink(),
              "Restore requires an unused recovery slot")
        label = "label=com.docker.compose.project=" + self.project
        for resource in ("container", "network", "volume"):
            flags = ["-a"] if resource == "container" else []
            check(not docker(resource, "ls", *flags, "-q", "--filter", label).strip(),
                  "The recovery project is already in use")
        # Also exclude unlabelled Docker volumes using Compose's default names.
        volumes = docker("volume", "ls", "--format", "{{.Name}}").decode().splitlines()
        check(not any(name.startswith(self.project + "_") for name in volumes),
              "A recovery volume already exists")

    def claim_recovery(self):
        self.require_empty_recovery()
        # A cleanup after a failed import may only address a project for which
        # we established that no previous Docker resources existed.
        check(not (STATE / "restore-started.json").exists(), "Recovery already started")
        save_json(STATE / "restore-started.json", asdict(self))

    def isolated_copy(self):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        return replace(self, project="rustforge-drill-" + secrets.token_hex(6), port=port)

    def activate(self, candidate, invalidate_sessions=False):
        if self.image == candidate:
            check(not invalidate_sessions, "Session migration requires a different image")
            self.up()
            return self
        fixture = preview_upgrade(self, candidate, invalidate_sessions)
        # Do not offer a downgrade across an incompatible authentication boundary.
        updated = replace(self, image=candidate, previous=None if invalidate_sessions else self.image)
        try:
            updated.up()
            verify_transition(updated, fixture, invalidate_sessions)
            exercise(updated)
            updated.save()
        except (Exception, KeyboardInterrupt):
            print("New image failed validation. Reinstating the saved image.", file=sys.stderr)
            self.up()
            raise
        return updated


def recovery_slot(name):
    check(name and re.fullmatch(r"[a-z][a-z0-9-]{0,39}", name),
          "A recovery instance needs a short lowercase name")
    parent = STATE / "restored"
    ensure_private(parent)
    return parent / ("stage-" + name)


def recover(source, destination, name, port):
    """Recover into fresh volumes without activating or modifying the original project."""
    check(not destination.exists() and not destination.is_symlink(),
          "Choose an unused recovery instance")
    check(port is None or 1024 <= port <= 65535, "Invalid recovery port")
    check(source.is_dir(), "Missing backup source")
    ensure_private(source)
    pointer = regular(source / "active.json")
    check(pointer.stat().st_size <= 4096, "Invalid source selection")
    metadata = json.loads(pointer.read_text(encoding="utf-8"))
    check(isinstance(metadata, dict) and isinstance(metadata.get("project"), str),
          "Invalid source metadata")
    original = metadata["project"]
    check(re.fullmatch(r"rustforge-(stage|restore|drill)-[0-9a-f]{12}", original),
          "Invalid source project")
    folder, keys, details = read_backup(source, original, name, ensure_private)
    image = local_image(details["image"])
    check(image == details["image"], "Load the original application image first")
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", port or 0))
        port = probe.getsockname()[1]
    stage = Stage("rustforge-restore-" + secrets.token_hex(6), image, port)
    destination.mkdir(mode=0o700)
    with state_directory(destination), operation_lock():
        ensure_private(STATE)
        provision()
        check_credentials()
        # Record the identity before touching Docker. Do not present a failed
        # import as an active instance or reuse its data for a second restore.
        save_json(STATE / "restore-plan.json", asdict(stage))
        try:
            result = restore_payload(stage, folder, keys, details)
            result.update(verify_handshakes(stage))
            Probe(stage).database_transport()
            result.update(action="restore", at=datetime.now(timezone.utc).isoformat(),
                          endpoint=f"https://127.0.0.1:{stage.port}", image=image,
                          invalidated_sessions=True)
            save_json(STATE / "restore.json", result)
            stage.save()
        except (Exception, KeyboardInterrupt):
            if (STATE / "restore-started.json").is_file():
                try:
                    stage.compose("down")
                except (OSError, subprocess.SubprocessError):
                    print("Failed to stop recovery project. See restore-plan.json.", file=sys.stderr)
            print("Recovery failed. Its separate slot is reserved for inspection.", file=sys.stderr)
            raise
    return result


def operate(args):
    if not args.instance:
        check(args.action != "restore", "A restore requires a new --instance")
        with operation_lock():
            run(args)
        return
    destination = recovery_slot(args.instance)
    if args.action == "restore":
        print(json.dumps(recover(args.from_dir or STATE, destination, args.backup_id, args.port), indent=2))
    else:
        check(destination.is_dir() and not destination.is_symlink(),
              "Recovery instance does not exist")
        ensure_private(destination)
        with state_directory(destination), operation_lock():
            check(SETTINGS.is_file(), "Recovery is incomplete. Choose a new name for another restore.")
            run(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["up", "status", "test", "load", "drill", "down",
                                            "upgrade", "rollback", "renew-tls", "backup", "verify-backup", "restore", "posts"])
    parser.add_argument("--instance", help="Name of a separate recovery deployment")
    parser.add_argument("--from-dir", type=Path, help="Private source with active.json, backups-pq and recovery-pq")
    parser.add_argument("--image", help="Existing local application image, otherwise build from this checkout")
    parser.add_argument("--port", type=int, help="Loopback HTTPS port on first startup (default 18443)")
    parser.add_argument("--invalidate-sessions", action="store_true",
                        help="Expect old tokens to fail after upgrade and remove the automatic downgrade target")
    parser.add_argument("--backup-id", help="Identifier from a prior staging backup")
    parser.add_argument("--profile", choices=["public", "mixed"], default="public")
    parser.add_argument("--requests", type=int, default=300)
    parser.add_argument("--clients", type=int, default=8)
    parser.add_argument("--max-p95-ms", type=int, default=1000)
    args = parser.parse_args()
    if (args.backup_id is not None) != (args.action in ("verify-backup", "restore")):
        parser.error("--backup-id is required for verify-backup and restore only")
    if args.from_dir is not None and args.action != "restore":
        parser.error("--from-dir applies only to restore")
    if args.action == "restore" and not args.instance:
        parser.error("restore requires a new --instance")
    if args.invalidate_sessions and args.action != "upgrade":
        parser.error("--invalidate-sessions only applies to upgrade")
    if args.profile != "public" and args.action != "load":
        parser.error("--profile only applies to load")
    require_local_linux()
    ensure_private(STATE.parent)
    ensure_private(STATE)
    if args.image and args.action not in ("up", "upgrade"):
        parser.error("--image applies only to up or upgrade")
    operate(args)


def run(args):
    check(not SETTINGS.is_symlink(), "Unexpected staging settings symlink")
    if SETTINGS.exists():
        stage = Stage(**json.loads(SETTINGS.read_text(encoding="utf-8")))
        check(re.fullmatch("rustforge-(stage|restore)-[0-9a-f]{12}", stage.project), "Invalid saved project")
        check(args.port in (None, stage.port), "This deployment has a different port")
        if args.action == "up" and args.image:
            check(local_image(args.image) == stage.image, "Use upgrade to change an existing image")
        check(CREDENTIALS.is_dir(), "Restore the original credentials before managing this deployment")
        check_credentials()
    else:
        check(args.action == "up", "Run up to create the first staging deployment")
        check(args.port is None or 1024 <= args.port <= 65535, "Expected a port from 1024 to 65535")
        provision()
        check_credentials()
        stage = Stage("rustforge-stage-" + secrets.token_hex(6), local_image(args.image), args.port or 18443)
        stage.save()

    result = {}
    if args.action == "up":
        stage.up()
    elif args.action == "upgrade":
        image = local_image(args.image)
        changed = image != stage.image
        stage = stage.activate(image, args.invalidate_sessions)
        result = dict(preview=changed, invalidated_sessions=args.invalidate_sessions,
                      rollback_available=bool(stage.previous))
    elif args.action == "rollback":
        check(stage.previous, "No previous image has been deployed")
        stage = stage.activate(stage.previous)
    elif args.action == "renew-tls":
        result = rotate_certificates(stage)
    elif args.action == "down":
        stage.compose("down")
        print("Staging stopped. Data volumes, credentials and image selection were retained.")
        return
    elif args.action == "status":
        stage.compose("ps", stdout=None)
        Probe(stage).ready(timeout=8)
    elif args.action == "backup":
        result = backup(stage, ensure_private)
    elif args.action == "verify-backup":
        result = verify_backup(stage, args.backup_id, ensure_private)
    elif args.action == "posts":
        # Return only the public response through verified TLS. Avoid storing
        # arbitrary post data in the deployment reports.
        print(json.dumps(Probe(stage).send("GET", "/posts"), indent=2, ensure_ascii=False))
        return
    elif args.action == "test":
        result, _ = exercise(stage)
        result.update(verify_handshakes(stage))
    elif args.action == "drill":
        result = drill(stage)
    elif args.action == "load":
        result = load_test(stage, args.requests, args.clients, args.max_p95_ms, args.profile)

    report = dict(action=args.action, at=datetime.now(timezone.utc).isoformat(),
                  endpoint=f"https://127.0.0.1:{stage.port}", image=stage.image, **result)
    print(json.dumps(report, indent=2))
    save_json(STATE / f"{args.action}.json", report)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, subprocess.SubprocessError, OSError, ValueError, tarfile.TarError) as error:
        sys.exit(f"Staging failed: {error}")
