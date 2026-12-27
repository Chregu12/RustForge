"""Authenticated, encrypted cold backups of the private Debian staging guest."""
from __future__ import annotations

from datetime import datetime, timezone
import gzip
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

from image import digest, payload, tool
from staging import ensure_private, save_json
from staging_backup import (BACKUP_ID, BACKUPS, RECOVERY, SCHEME, create_keys, decrypt,
                            encrypt, regular, signature, validate_keys)
from staging_checks import check

CHUNK = 1024 * 1024
VOLUMES = {"os": 16 * 1024 * CHUNK, "inputs": 2 * 1024 * CHUNK}
FORMAT = "rustforge-debian-arm64-v1"


def check_disk(path):
    """A cold recovery image should have no pending journal replay or repairs."""
    subprocess.run([tool("e2fsck"), "-fn", path], check=True, timeout=600,
                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def prepare(state):
    ensure_private(state / BACKUPS)
    return create_keys(state)


def copy_stopped(state, target):
    source = regular(state / "os.ext4")
    check(not (state / "vm.pid").exists() and not target.exists(), "Expected a stopped VM")
    if sys.platform == "darwin":
        try:
            subprocess.run(["cp", "-c", source, target], check=True, timeout=180)
        except subprocess.CalledProcessError:
            # A clone is optional on non-APFS volumes.
            shutil.copyfile(source, target)
    else:
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", source, target],
                       check=True, timeout=600)
    target.chmod(0o600)


def seal(state, keys, disk, release):
    """Publish only after both CMS objects and authenticated metadata are ready."""
    check_disk(disk)
    name = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ-") + secrets.token_hex(8)
    destination = state / BACKUPS / name
    check(not destination.exists() and not destination.is_symlink(), "Backup already exists")
    with TemporaryDirectory(dir=state) as scratch:
        out = Path(scratch) / "sealed"
        out.mkdir(mode=0o700)
        items = {}
        for key, path in (("os", disk), ("inputs", regular(release / "payload.ext4"))):
            size = path.stat().st_size
            check(0 < size <= VOLUMES[key], "Unsupported volume size")
            cipher = out / (key + ".cms")
            with TemporaryDirectory(dir=scratch) as work:
                compressed = Path(work) / "disk.gz"
                with path.open("rb") as source, gzip.open(compressed, "wb", compresslevel=1) as writer:
                    shutil.copyfileobj(source, writer, CHUNK)
                encrypt(compressed, cipher, keys)
            cipher.chmod(0o600)
            items[key] = {"size": size, "sha256": digest(cipher)}
        metadata = {"format": FORMAT, "id": name, "release": release.name,
                    "scheme": SCHEME, "volumes": items}
        save_json(out / "manifest.json", metadata)
        raw = (out / "manifest.json").read_bytes()
        (out / "manifest.mac").write_bytes(signature(keys, raw))
        out.rename(destination)
    return name


def authenticate(state, name):
    check(isinstance(name, str) and BACKUP_ID.fullmatch(name), "Invalid VM backup identifier")
    keys = validate_keys(state / RECOVERY)
    folder = state / BACKUPS / name
    for directory in (folder.parent, folder):
        check(directory.is_dir() and not directory.is_symlink(), "Missing VM backup directory")
        ensure_private(directory)
    manifest = regular(folder / "manifest.json")
    mac = regular(folder / "manifest.mac")
    check(manifest.stat().st_size <= 4096 and mac.stat().st_size == 32,
          "Invalid backup metadata")
    raw = manifest.read_bytes()
    check(hmac.compare_digest(signature(keys, raw), mac.read_bytes()),
          "Backup authentication failed")
    details = json.loads(raw)
    check(details["id"] == name and details["format"] == FORMAT and details["scheme"] == SCHEME
          and re.fullmatch(r"release-[0-9a-f]{16}", details["release"])
          and set(details["volumes"]) == set(VOLUMES), "Unexpected backup identity")
    for volume, limit in VOLUMES.items():
        data = details["volumes"][volume]
        cipher = regular(folder / (volume + ".cms"))
        check(type(data["size"]) is int and 0 < data["size"] <= limit
              and cipher.stat().st_size <= limit * 2 and digest(cipher) == data["sha256"],
              "Backup volume failed verification")
    return folder, keys, details


def inflate(source, dest, size):
    """Bound expansion by the authenticated size and keep empty ext4 blocks sparse."""
    with gzip.open(source, "rb") as reader, dest.open("xb") as writer:
        remaining = size
        while remaining:
            data = reader.read(min(remaining, CHUNK))
            check(data, "Truncated recovery image")
            if data.count(0) == len(data):
                writer.seek(len(data), 1)
            else:
                writer.write(data)
            remaining -= len(data)
        check(not reader.read(1), "Oversized recovery image")
        writer.truncate(size)
    dest.chmod(0o600)


def unpack(folder, keys, details, key, dest):
    with TemporaryDirectory(dir=dest.parent) as private:
        compressed = Path(private) / "disk.gz"
        decrypt(folder / (key + ".cms"), compressed, keys)
        inflate(compressed, dest, details["volumes"][key]["size"])
    check_disk(dest)


def verify_disks(state, name):
    """Read back both authenticated objects. Do not register or boot a guest."""
    folder, keys, details = authenticate(state, name)
    for key in VOLUMES:
        with TemporaryDirectory(dir=state) as tmp:
            unpack(folder, keys, details, key, Path(tmp) / (key + ".ext4"))
    return {"backup": name, "release": details["release"], "scheme": details["scheme"],
            "readback": True, "volumes": sorted(details["volumes"])}


def fresh_release(state, inputs, *, preserve_helpers=False):
    """Copy verified manifests, binaries and packages. Generate fresh leaf keys and CA."""
    with TemporaryDirectory(dir=state) as tmp:
        source = Path(tmp)
        packages = source / "postgres-packages"
        packages.mkdir()
        def fetch(name, directory):
            path = directory / name
            virtual = "/" + path.relative_to(source).as_posix()
            subprocess.run([tool("debugfs"), "-R", f"dump {virtual} {name}", inputs],
                           cwd=directory, check=True, timeout=120, capture_output=True)
            regular(path)

        for directory in (source, packages):
            fetch("SHA256SUMS", directory)
            rows = (directory / "SHA256SUMS").read_text(encoding="ascii").splitlines()
            check(1 <= len(rows) <= 256, "Invalid release file count")
            for row in rows:
                match = re.fullmatch(r"[0-9a-f]{64}  ([a-zA-Z0-9][a-zA-Z0-9_.+~-]*)", row)
                check(match, "Invalid recovery filename")
                name = match[1]
                check(name.endswith("_arm64.deb") if directory == packages
                      else name in ("rf-transport", "reference-app"), "Unexpected input")
                fetch(name, directory)
        if preserve_helpers:
            for name in ("guest.py", "start.sh"):
                fetch(name, source)
            return payload(state, source, packages, helpers=source)
        return payload(state, source, packages)


def validate_destination(state, config, target, port, backend):
    check(target.parent == state.parent and target != state and not target.exists()
          and not target.is_symlink(), "Recovery requires a new guest directory")
    check(all(type(p) is int and 1024 <= p <= 65535 for p in (port, backend))
          and len({port, backend, config["port"], config["backend"]}) == 4,
          "Recovery needs distinct unprivileged ports")


def restore(state, config, name, target, port, backend):
    """Only a new, private instance can receive any data from recovery."""
    validate_destination(state, config, target, port, backend)
    folder, keys, details = authenticate(state, name)
    with TemporaryDirectory(dir=state) as tmp:
        work = Path(tmp)
        pending = work / "new"
        pending.mkdir(mode=0o700)
        inputs = work / "inputs.ext4"
        unpack(folder, keys, details, "inputs", inputs)
        installed = fresh_release(pending, inputs)
        root = pending / "os.ext4"
        unpack(folder, keys, details, "os", root)
        # The guest init generates a new signing secret when this file is
        # absent. Change the still-offline temporary copy exclusively.
        subprocess.run([tool("debugfs"), "-w", "-R", "rm /scratch/identity/jwt", root],
                       check=True, capture_output=True, timeout=60)
        probe = subprocess.run([tool("debugfs"), "-R", "stat /scratch/identity/jwt", root],
                               check=True, capture_output=True, timeout=60,
                               env={**os.environ, "LC_ALL": "C"})
        check(b"Inode:" not in probe.stdout and b"File not found" in probe.stderr,
              "Could not rotate the restored guest identity")
        check_disk(root)
        selected = dict(config, previous=None, release=installed, port=port, backend=backend)
        save_json(pending / "config.json", selected)
        save_json(pending / "restored-from.json", {"backup": name, "release": details["release"]})
        # Reserve the final location exclusively. Publish the configuration last.
        target.mkdir(mode=0o700)
        for entry in (installed, "os.ext4", "restored-from.json", "config.json"):
            (pending / entry).rename(target / entry)
    return selected
