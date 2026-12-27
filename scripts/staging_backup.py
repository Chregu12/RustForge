"""Authenticated PostgreSQL and upload backups for the local Linux rehearsal.

Only a fresh, isolated Compose project can receive a restore. Recovery keys
are kept outside the backup set and are never mounted in any container.
"""
from __future__ import annotations

from dataclasses import replace
from datetime import datetime, timezone
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tarfile
from tempfile import TemporaryDirectory

from staging_checks import Probe, archive, check, exercise, restore

BACKUP_ID = re.compile(r"[0-9]{8}T[0-9]{6}Z-[0-9a-f]{16}")
UPLOAD = re.compile(r"uploads/[1-9][0-9]*/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}")
MEMBERS = ("database", "files")
KEYS = ("recovery.pem", "recipient.pem", "integrity.key")
# Keep old rehearsal data separate. No automatic read/write of a legacy key.
BACKUPS = "backups-pq"
RECOVERY = "recovery-pq"
SCHEME = "CMS-ML-KEM-768-AES-256-GCM"


def sha256(source):
    digest = hashlib.sha256()
    for block in iter(lambda: source.read(1024 * 1024), b""):
        digest.update(block)
    return digest.hexdigest()


def payload_id(path):
    with path.open("rb") as source:
        return sha256(source)


def regular(path):
    check(not path.is_symlink() and path.is_file() and path.stat().st_nlink == 1,
          "A backup file or recovery key is missing or linked")
    return path


def openssl(*args, data=b""):
    return subprocess.run(["openssl", *map(str, args)], check=True, input=data,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=900).stdout


def supports_kemri():
    try:
        version = re.match(rb"OpenSSL (\d+)\.(\d+)\.", openssl("version"))
    except (OSError, subprocess.SubprocessError):
        return False
    return bool(version and tuple(map(int, version.groups())) >= (3, 6))


def require_kemri():
    check(supports_kemri(), "CMS recovery requires OpenSSL 3.6 or later with ML-KEM support")


def create_keys(root):
    """Keep private recovery material separate from both the payload and Compose."""
    require_kemri()
    target = root / RECOVERY
    check(not target.is_symlink(), "Unexpected link at the recovery directory")
    if not target.exists():
        check(not any((root / BACKUPS).iterdir()),
              "Restore the original recovery directory before creating another backup")
        with TemporaryDirectory(dir=root) as tmp:
            folder = Path(tmp) / "recovery"
            folder.mkdir(mode=0o700)
            # Sign a key-encipherment certificate with a separate, transient CA.
            # The ML-KEM private key is never used for signing.
            ca = Path(tmp)
            openssl("req", "-x509", "-newkey", "ML-DSA-65", "-nodes", "-days", "3650",
                    "-subj", "/CN=RustForge staging recovery issuer", "-addext",
                    "basicConstraints=critical,CA:TRUE,pathlen:0", "-addext",
                    "keyUsage=critical,keyCertSign", "-addext", "subjectKeyIdentifier=hash",
                    "-keyout", ca / "issuer.key", "-out", ca / "issuer.pem")
            openssl("genpkey", "-algorithm", "ML-KEM-768", "-out", folder / KEYS[0])
            openssl("pkey", "-in", folder / KEYS[0], "-pubout", "-out", ca / "public.pem")
            (ca / "leaf.cfg").write_text(
                "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,keyEncipherment\n"
                "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n", encoding="ascii")
            openssl("x509", "-new", "-force_pubkey", ca / "public.pem", "-subj",
                    "/CN=RustForge local staging backup", "-CA", ca / "issuer.pem",
                    "-CAkey", ca / "issuer.key", "-days", "3650", "-extfile", ca / "leaf.cfg",
                    "-out", folder / KEYS[1])
            openssl("verify", "-x509_strict", "-CAfile", ca / "issuer.pem", folder / KEYS[1])
            (folder / KEYS[2]).write_bytes(secrets.token_bytes(32))
            for name in KEYS:
                (folder / name).chmod(0o600)
            validate_keys(folder)
            folder.rename(target)
    return validate_keys(target)


def validate_keys(folder):
    check(folder.is_dir() and not folder.is_symlink(), "Missing staging recovery directory")
    for path in [folder] + [regular(folder / x) for x in KEYS]:
        if os.name == "posix":
            info = path.stat()
            check(info.st_uid == os.getuid() and not (info.st_mode & 0o077),
                  "Restore private permissions for staging recovery material")
    check((folder / KEYS[2]).stat().st_size == 32, "Invalid recovery key")
    require_kemri()
    private_public_key = openssl("pkey", "-in", folder / KEYS[0], "-passin", "pass:", "-pubout")
    recipient_public_key = openssl("x509", "-in", folder / KEYS[1], "-noout", "-pubkey")
    # Read the algorithm OID from the SubjectPublicKeyInfo alone. Never trust
    # the subject, extension strings or filename to identify a public key type.
    structure = openssl("asn1parse", "-inform", "PEM", data=recipient_public_key)
    algorithms = [line.rsplit(b":", 1)[-1].strip() for line in structure.splitlines()
                  if b"prim: OBJECT" in line]
    check(algorithms == [b"ML-KEM-768"], "Recovery requires a pure ML-KEM-768 recipient")
    check(private_public_key == recipient_public_key, "Recovery key and certificate differ")
    return folder


def encrypt(src, dest, keys):
    validate_keys(keys)
    openssl("cms", "-encrypt", "-binary", "-stream", "-aes-256-gcm", "-in", src, "-outform",
            "DER", "-out", dest, "-recip", keys / KEYS[1])


def decrypt(src, dest, keys):
    validate_keys(keys)
    openssl("cms", "-decrypt", "-binary", "-inform", "DER", "-in", src, "-out", dest,
            "-recip", keys / KEYS[1], "-inkey", keys / KEYS[0], "-passin", "pass:")


def signature(keys, metadata):
    return hmac.digest((keys / KEYS[2]).read_bytes(), metadata, "sha256")


def inventory(stage):
    """Hash row contents within PostgreSQL. No raw rows enter a report."""
    def query(text):
        return stage.execute("postgres", "psql", "-X", "-qAt", "--no-password", "-v",
                             "ON_ERROR_STOP=1", "-U", "rf_app", "-d", "rustforge",
                             "-c", text).decode("ascii").splitlines()

    tables = ("users", "posts", "files", "revoked_tokens", "jobs", "failed_jobs")
    # The cache generation exists from the authenticated replicas release.
    # Keep verifying earlier six-table backups against their original schema.
    if query("SELECT to_regclass('public.rf_posts_cache_state') IS NOT NULL") == ["t"]:
        tables += ("rf_posts_cache_state",)
    sql = " UNION ALL ".join(
        f"""SELECT '{table}', count(*), encode(sha256(convert_to(coalesce(
            string_agg(h, '' ORDER BY h COLLATE "C"), ''), 'UTF8')), 'hex')
            FROM (SELECT encode(sha256(convert_to(to_jsonb(t)::text, 'UTF8')), 'hex') h
                  FROM public.{table} t) row_hashes""" for table in tables)

    catalog = {}
    for line in query(sql):
        name, count, digest = line.split("|")
        catalog[name] = {"rows": int(count), "sha256": digest}
    check(set(catalog) == set(tables), "Incomplete database inventory")
    # Older schemas have no disk/ready fields. Those bytes remain mandatory.
    # Only a recorded local write that has not yet been published can be absent.
    rows = query("""SELECT f.path, CASE WHEN to_jsonb(f)->>'ready' = '0'
                    AND to_jsonb(f)->>'disk' = 'local'
                    AND to_jsonb(f)->>'user_id' = split_part(f.path, '/', 2)
                    THEN 'pending' ELSE 'required' END
                    FROM public.files f ORDER BY f.path COLLATE "C" """)
    paths = {}
    for line in rows:
        path, _, state = line.partition("|")
        check(UPLOAD.fullmatch(path) and path not in paths and state in ("pending", "required"),
              "Invalid upload catalog")
        paths[path] = state
    check(len(paths) == catalog["files"]["rows"], "Incomplete upload catalog")
    return catalog, paths


def upload_inventory(tar_path, paths):
    """Allow only the reference app's upload tree. Never extract onto the host."""
    found = {}
    with tarfile.open(tar_path, "r:") as data:
        for entry in data:
            name = entry.name.removeprefix("./")
            if entry.isdir():
                check(name in ("", ".", "uploads", "uploads/.rf-health") or re.fullmatch(r"uploads/[1-9][0-9]*", name),
                      "Unexpected directory in the upload archive")
                continue
            check(entry.isreg() and not entry.issparse() and UPLOAD.fullmatch(name)
                  and name not in found, "Invalid upload archive member")
            with data.extractfile(entry) as raw:
                found[name] = sha256(raw)
    required = ({path for path, state in paths.items() if state == "required"}
                if isinstance(paths, dict) else set(paths))
    # If pending bytes exist, authenticate them too and require the same set
    # and content after restore. Never accept a file with no database entry.
    check(required <= set(found) <= set(paths), "Upload bytes and database references differ")
    return hashlib.sha256(json.dumps(found, sort_keys=True).encode("ascii")).hexdigest()


def seal(stage, plain, target, keys, catalog, paths):
    check(BACKUP_ID.fullmatch(target.name), "Invalid backup identifier")
    target.mkdir(mode=0o700)
    uploads = upload_inventory(plain / "files", paths)
    digests = {}
    for name in MEMBERS:
        cipher = target / (name + ".cms")
        encrypt(plain / name, cipher, keys)
        cipher.chmod(0o600)
        digests[name] = payload_id(cipher)
    details = dict(version=2, scheme=SCHEME, id=target.name, project=stage.project, image=stage.image,
                   uploads=uploads, tables=catalog, sha256=digests)
    manifest = json.dumps(details, sort_keys=True).encode("ascii")
    (target / "manifest.json").write_bytes(manifest)
    (target / "manifest.mac").write_bytes(signature(keys, manifest))
    return details


def verify(folder, keys, project):
    check(BACKUP_ID.fullmatch(folder.name) and not folder.is_symlink()
          and folder.is_dir(), "Expected a local backup ID")
    metadata = regular(folder / "manifest.json")
    check(metadata.stat().st_size < 16384, "Invalid backup manifest")
    manifest = metadata.read_bytes()
    mac = regular(folder / "manifest.mac")
    check(mac.stat().st_size == 32 and hmac.compare_digest(signature(keys, manifest), mac.read_bytes()),
          "Backup manifest authentication failed")
    details = json.loads(manifest)
    check(details["version"] == 2 and details.get("scheme") == SCHEME
          and details["project"] == project and details["id"] == folder.name
          and re.fullmatch(r"sha256:[0-9a-f]{64}", details["image"]), "Unexpected backup identity")
    for name in MEMBERS:
        path = regular(folder / (name + ".cms"))
        check(payload_id(path) == details["sha256"][name], "Backup contents failed integrity check")
    return details


def summary(details):
    return dict(backup=details["id"], scheme=details["scheme"], backup_image=details["image"],
                rows={name: entry["rows"] for name, entry in details["tables"].items()})


def backup(stage, ensure_private):
    root = stage.secrets.parent
    location = root / BACKUPS
    ensure_private(location)
    keys = create_keys(root)
    Probe(stage).ready()
    name = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ-") + secrets.token_hex(8)
    with TemporaryDirectory(dir=root) as scratch:
        temp = Path(scratch)
        catalog, paths = archive(stage, temp, inspect=inventory)
        folder = temp / name
        details = seal(stage, temp, folder, keys, catalog, paths)
        # Decrypt and compare before publishing. A key mismatch must fail the
        # first backup, well before an operator needs to restore anything.
        verify(folder, keys, stage.project)
        for member in MEMBERS:
            trial = temp / (member + ".readback")
            decrypt(folder / (member + ".cms"), trial, keys)
            check(payload_id(trial) == payload_id(temp / member), "Backup readback failed")
            trial.unlink()
        folder.rename(location / name)
    return dict(**summary(details), readback=True)


def read_backup(root, project, name, ensure_private):
    """Authenticate the selection before creating any containers or plaintext."""
    check(BACKUP_ID.fullmatch(name), "Invalid backup identifier")
    check(root.is_dir() and (root / BACKUPS).is_dir(), "Missing staging backup directory")
    ensure_private(root)
    ensure_private(root / BACKUPS)
    folder = root / BACKUPS / name
    keys = validate_keys(root / RECOVERY)
    return folder, keys, verify(folder, keys, project)


def restore_payload(copy, folder, keys, details):
    check(copy.project != details["project"] and copy.image == details["image"],
          "The recovery project or selected image does not match the restore plan")
    with TemporaryDirectory(dir=copy.secrets.parent) as tmp:
        work = Path(tmp)
        for member in MEMBERS:
            decrypt(folder / (member + ".cms"), work / member, keys)

        def check_rows(clone):
            catalog, paths = inventory(clone)
            check(catalog == details["tables"], "Restored rows differ from the signed manifest")
            check(upload_inventory(work / "files", paths) == details["uploads"],
                  "Backup differs from the signed upload inventory")
            return paths

        paths = restore(copy, work, before_files=check_rows)
        with (work / "restored.tar").open("xb") as output:
            copy.execute("app", "tar", "-c", "-C", "/var/lib/rustforge", ".", stdout=output)
        check(upload_inventory(work / "restored.tar", paths) == details["uploads"],
              "Restored file bytes differ from the signed manifest")
        Probe(copy).send("GET", "/posts")
    return dict(**summary(details), verified_rows=True, verified_files=True, verified_http=True)


def verify_backup(stage, name, ensure_private):
    folder, keys, details = read_backup(stage.secrets.parent, stage.project, name, ensure_private)
    copy = replace(stage.isolated_copy(), image=details["image"], previous=None)
    check(copy.project != stage.project and copy.project.startswith("rustforge-drill-"),
          "Restore needs a separate project")
    try:
        result = restore_payload(copy, folder, keys, details)
        exercise(copy)
        return result
    finally:
        copy.compose("down", "--volumes", "--remove-orphans")
