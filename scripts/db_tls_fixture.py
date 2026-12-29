#!/usr/bin/env python3
"""Generate an ephemeral CA and localhost certificate for database tests."""

import argparse
from pathlib import Path
import subprocess


def run(*args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def make_ca(openssl, path, name, algorithm):
    run(openssl, "req", "-x509", "-newkey", algorithm, "-nodes", "-days", "1",
        "-subj", f"/CN={name}", "-addext", "basicConstraints=critical,CA:TRUE",
        "-keyout", path / f"{name}.key", "-out", path / f"{name}.pem",
        capture_output=True)


def make_certs(openssl, path, algorithm, *, loopback_ip=False):
    make_ca(openssl, path, "fixture-ca", algorithm)
    make_ca(openssl, path, "wrong-ca", algorithm)
    extensions = path / "server.ext"
    san = "DNS:localhost,IP:127.0.0.1" if loopback_ip else "DNS:localhost"
    extensions.write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature\n"
        "extendedKeyUsage=serverAuth\n"
        f"subjectAltName={san}\n",
        encoding="ascii",
    )
    run(openssl, "req", "-newkey", algorithm, "-nodes", "-subj", "/CN=localhost",
        "-keyout", path / "server.key", "-out", path / "server.csr", capture_output=True)
    run(openssl, "x509", "-req", "-days", "1", "-in", path / "server.csr",
        "-CA", path / "fixture-ca.pem", "-CAkey", path / "fixture-ca.key",
        "-CAcreateserial", "-extfile", extensions, "-out", path / "server.crt",
        capture_output=True)
    (path / "server.key").chmod(0o600)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--openssl", default="openssl")
    parser.add_argument("--certificate-algorithm", default="ML-DSA-65", choices=["ML-DSA-65", "rsa:2048"])
    parser.add_argument("--loopback-ip", action="store_true", help="also include IP:127.0.0.1 in the SAN")
    args = parser.parse_args()
    make_certs(args.openssl, args.directory, args.certificate_algorithm, loopback_ip=args.loopback_ip)


if __name__ == "__main__":
    main()
