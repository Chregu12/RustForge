#!/usr/bin/env python3
"""Probe the actual deployment CLI on loopback with ephemeral ML-DSA identities."""
import argparse
from pathlib import Path
import socket
import subprocess
import tempfile
import time

from db_tls_fixture import make_certs

ALGORITHM = "ML-DSA-65"


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def client_certificate(root, name):
    (root / "client.ext").write_text(
        "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n"
        "extendedKeyUsage=clientAuth\n", encoding="ascii")
    subprocess.run(["openssl", "req", "-newkey", ALGORITHM, "-nodes", "-subj", f"/CN={name}",
                    "-keyout", f"{name}.key", "-out", f"{name}.csr"], cwd=root,
                   check=True, capture_output=True, timeout=15)
    subprocess.run(["openssl", "x509", "-req", "-days", "1", "-in", f"{name}.csr",
                    "-CA", "fixture-ca.pem", "-CAkey", "fixture-ca.key", "-CAcreateserial",
                    "-extfile", "client.ext", "-out", f"{name}.crt"], cwd=root, check=True,
                   capture_output=True, timeout=15)


def exercise(binary, root):
    make_certs("openssl", root, ALGORITHM, loopback_ip=True)
    for name in ("operator", "stranger"):
        client_certificate(root, name)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    peer = f"127.0.0.1:{port}"
    (root / "server.toml").write_text(
        "[tasks.check]\ncommands = ['echo side-effect >> receipts', 'echo private-log']\n"
        "[tasks.unlisted]\ncommands = ['echo unlisted >> receipts']\n",
        encoding="ascii")
    (root / "client.toml").write_text(
        f'[agents.stage]\nurl="https://{peer}"\nca="fixture-ca.pem"\n'
        'certificate="operator.crt"\nkey="operator.key"\n'
        '[tasks.check]\nservers=["stage"]\n', encoding="ascii")
    receipts = root / "receipts"

    def probe(group, identity="operator", task="check", body=b""):
        args = ["openssl", "s_client", "-quiet", "-tls1_3", "-groups", group, "-verify_return_error",
                "-verify_ip", "127.0.0.1", "-CAfile", "fixture-ca.pem", "-connect", peer]
        if identity:
            args += ["-cert", f"{identity}.crt", "-key", f"{identity}.key"]
        request = (f"POST /v1/tasks/{task} HTTP/1.1\r\nHost: {peer}\r\n"
                   f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n").encode("ascii")
        return subprocess.run(args, input=request + body, cwd=root, capture_output=True,
                              timeout=10, check=False)

    groups = subprocess.check_output(["openssl", "list", "-tls-groups", "-tls1_3"], text=True)
    for group in ("X25519", "X25519MLKEM768", "MLKEM768"):
        check(group.lower() in groups.lower().replace(":", " ").replace(",", " ").split(), f"missing test group {group}")
    process = subprocess.Popen([binary, "--file", "server.toml", "serve", "--bind", peer,
                                "--ca", "fixture-ca.pem", "--certificate", "server.crt",
                                "--key", "server.key", "--client-certificate", "operator.crt",
                                "--allow", "check"], cwd=root)
    try:
        deadline = time.monotonic() + 15
        while True:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                    break
            except OSError:
                check(process.poll() is None and time.monotonic() < deadline, "agent did not start")
                time.sleep(0.05)
        for group in ("X25519", "X25519MLKEM768"):
            result = probe(group)
            check(result.returncode != 0 and b"HTTP/" not in result.stdout
                  and b"alert" in result.stderr.lower(), f"unexpected handshake for {group}")
        for identity in ("", "stranger"):
            check(b"HTTP/" not in probe("MLKEM768", identity).stdout, "unauthorized request")
        check(b" 404 " in probe("MLKEM768", task="unlisted").stdout, "unlisted task accepted")
        check(b" 400 " in probe("MLKEM768", body=b"ignored").stdout, "body accepted")
        check(not receipts.exists(), "unexpected execution during rejection probes")
        reply = probe("MLKEM768")
        check(b" 204 " in reply.stdout and b"x-envoy-exit: 0" in reply.stdout.lower()
              and b"private-log" not in reply.stdout, "pure ML-KEM request failed")
        done = subprocess.run([binary, "--file", "client.toml", "run", "check"], cwd=root,
                              check=True, capture_output=True, timeout=15)
        check(b"private-log" not in done.stdout + done.stderr, "agent log crossed network")
        check(receipts.read_text(encoding="ascii").splitlines() == ["side-effect"] * 2,
              "expected exactly two authorized executions")
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
    print("Envoy mTLS passed with ML-KEM-768 and ML-DSA-65. Rejected classical and hybrid groups, "
          "unknown and missing client identities, unsanctioned tasks and request bodies.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default="target/debug/rf-envoy", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="rf-envoy-") as folder:
        exercise(args.binary.resolve(strict=True), Path(folder))


if __name__ == "__main__":
    main()
