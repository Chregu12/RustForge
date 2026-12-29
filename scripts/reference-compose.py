#!/usr/bin/env python3
"""Prepare local Compose credentials and probe the reference API over verified TLS."""
import argparse
import os
from pathlib import Path
import secrets
import subprocess
import sys

import staging as cli
from staging_tls import Connection, executable


def initialize(folder, renew, restore):
    if not folder.is_absolute() or folder.is_symlink():
        raise ValueError("Use an absolute private RF_REFERENCE_DIR")
    if renew != folder.exists():
        raise ValueError("Choose a new secret directory for init or the existing one for renewal")
    cli.CREDENTIALS = folder
    cli.STATE = folder.parent
    cli.SETTINGS = folder / "active.json"
    if renew:
        cli.check_credentials()
    cli.provision(renew=renew)
    cli.check_credentials()
    if restore:
        url = (folder / "db-url").read_text("ascii")
        restored = folder / "db-url-restore"
        with restored.open("x", encoding="ascii") as stream:
            stream.write(url.replace("/rustforge?", "/rustforge_restore?"))
        restored.chmod(0o444 if os.name == "posix" else 0o600)
    print("Prepared private Compose credentials. Certificates expire in 30 days.")


def request(folder, args):
    # Tests must use the same strict rustls transport as the server, even on
    # systems whose curl or Python links against a pre-ML-KEM TLS library.
    headers = {}
    for header in args.header:
        key, value = header.split(":", 1)
        headers[key] = value.strip()
    body = args.data.encode("utf-8") if args.data is not None else None
    if args.upload or args.other:
        boundary = secrets.token_hex(24)
        headers["Content-Type"] = "multipart/form-data; boundary=" + boundary
        disposition = b'form-data; name="other"\r\n\r\nmissing file'
        if args.upload:
            disposition = (b'form-data; name="file"; filename="upload.txt"\r\n'
                           b'Content-Type: application/octet-stream\r\n\r\n' + args.upload.read_bytes())
        body = (b"--" + boundary.encode() + b"\r\nContent-Disposition: " + disposition
                + b"\r\n--" + boundary.encode() + b"--\r\n")
    client = Connection(args.port, folder / "ca.pem")
    try:
        client.request(args.method, args.path, body, headers)
        response = client.getresponse()
        data = response.read()
        args.output.write_bytes(data)
        args.headers.write_bytes(response.headers.as_bytes())
        print(response.status)
    finally:
        client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(required=True, dest="action")
    init = commands.add_parser("init", help="Create new private material outside the source tree")
    init.add_argument("--restore-test", action="store_true")
    commands.add_parser("renew", help="Renew private test certificates while Compose is down")
    commands.add_parser("client", help="Build or locate the pinned RustForge TLS test client")
    probe = commands.add_parser("request")
    probe.add_argument("--port", type=int, required=True)
    probe.add_argument("--headers", type=Path, required=True)
    probe.add_argument("--output", type=Path, required=True)
    probe.add_argument("--header", action="append", default=[])
    payload = probe.add_mutually_exclusive_group()
    payload.add_argument("--upload", type=Path)
    payload.add_argument("--other", action="store_true")
    payload.add_argument("--data")
    probe.add_argument("method")
    probe.add_argument("path")
    args = parser.parse_args()
    if args.action == "client":
        print(executable())
        return
    folder = Path(os.environ["RF_REFERENCE_DIR"])
    if args.action == "request":
        request(folder, args)
    else:
        initialize(folder, args.action == "renew", getattr(args, "restore_test", False))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"Reference Compose failed: {error}")
