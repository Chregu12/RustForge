"""Check authenticated SMTP with local, short-lived certificates and no external relay."""

import base64
import json
import os
from email.parser import BytesParser
from email.policy import default
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
from staging_tls import Certificate, executable


ROOT = Path(__file__).resolve().parent.parent
TEST = "authenticated_facade_verifies_tls_and_starttls_before_submission"


def check(ok, message):
    if not ok:
        raise AssertionError(message)


def build():
    output = subprocess.run(
        ["cargo", "test", "--locked", "-p", "rf-mail", "--test", "smtp_tls",
         "--no-run", "--message-format=json-render-diagnostics"],
        cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8",
    )
    artifacts = (json.loads(line) for line in output.stdout.splitlines())
    binaries = [a["executable"] for a in artifacts if a["reason"] == "compiler-artifact"
                and a["target"]["name"] == "smtp_tls" and a["executable"]]
    check(len(binaries) == 1, "Expected exactly one SMTP test binary")
    return binaries[0]


def certificates(work):
    executable()
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=work, stdout=subprocess.DEVNULL,
                       stderr=subprocess.PIPE, timeout=30, check=True)

    openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes",
            "-keyout", "ca.key", "-out", "ca.pem", "-days", "1", "-subj",
            "/CN=RustForge test root", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "relay.key",
            "-out", "relay.csr", "-subj", "/CN=RustForge loopback test")

    def certificate(name, san):
        (work / "leaf.cnf").write_text(
            f"subjectAltName={san}\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n",
            encoding="ascii",
        )
        openssl("x509", "-req", "-in", "relay.csr", "-CA", "ca.pem",
                "-CAkey", "ca.key", "-CAcreateserial", "-days", "1",
                "-extfile", "leaf.cnf", "-out", name)
        return Certificate(work / name, work / "relay.key")

    return certificate("relay.pem", "IP:127.0.0.1"), certificate("wrong.pem", "DNS:wrong.test")


def expect(reader, prefix):
    line = reader.readline(8192)
    check(line.endswith(b"\r\n") and line.startswith(prefix), f"Expected {prefix!r}")
    return line[:-2]


def begin_starttls(connection, *, offer=True):
    with connection.makefile("rb") as reader:
        connection.sendall(b"220 localhost ESMTP\r\n")
        expect(reader, b"EHLO ")
        if offer:
            connection.sendall(b"250-localhost\r\n250-AUTH PLAIN\r\n250 STARTTLS\r\n")
            check(expect(reader, b"STARTTLS") == b"STARTTLS", "Expected STARTTLS before authentication")
            connection.sendall(b"220 Begin TLS\r\n")
        else:
            connection.sendall(b"250-localhost\r\n250 AUTH PLAIN\r\n")
            command = reader.readline(8192)
            check(command in (b"", b"QUIT\r\n"), "Client attempted submission without STARTTLS")
            if command:
                connection.sendall(b"221 Bye\r\n")


def receive_message(connection, starttls, identity, sender, recipient, *, acknowledge=True):
    with connection.makefile("rb") as reader:
        if not starttls:
            connection.sendall(b"220 localhost ESMTP\r\n")
        expect(reader, b"EHLO ")
        connection.sendall(b"250-localhost\r\n250 AUTH PLAIN\r\n")
        prefix = b"AUTH PLAIN "
        auth = expect(reader, prefix)
        check(base64.b64decode(auth[len(prefix):], validate=True) == identity, "Unexpected test identity")
        connection.sendall(b"235 Authenticated\r\n")
        expect(reader, f"MAIL FROM:<{sender}>".encode("ascii"))
        connection.sendall(b"250 OK\r\n")
        expect(reader, f"RCPT TO:<{recipient}>".encode("ascii"))
        connection.sendall(b"250 OK\r\n")
        expect(reader, b"DATA")
        connection.sendall(b"354 End with a single dot\r\n")
        lines = []
        while True:
            line = expect(reader, b"")
            if line == b".":
                break
            check(len(lines) < 256, "Test message too large")
            lines.append(line[1:] if line.startswith(b"..") else line)
        if acknowledge:
            connection.sendall(b"250 Delivered\r\n")
            if reader.readline(8192) == b"QUIT\r\n":
                connection.sendall(b"221 Bye\r\n")
        return BytesParser(policy=default).parsebytes(b"\r\n".join(lines))


def exercise(listener, starttls, valid, wrong):
    for context, trusted in [(valid, False), (wrong, False), (valid, True)] * 2:
        connection, _ = listener.accept()
        with connection:
            connection.settimeout(10)
            if starttls:
                begin_starttls(connection)
            try:
                secured = context.wrap_socket(connection, server_side=True)
            except ssl.SSLError:
                if trusted:
                    raise
                continue
            with secured:
                check(trusted, "Client accepted an invalid certificate")
                mail = receive_message(secured, starttls, b"\0local-test\0fixture-only",
                                       "sender@example.test", "inbox@example.test")
                check(mail["Subject"] == "Zürich", "Incorrect MIME subject")
                check(mail.get_body().get_content().strip() == "Lokaler TLS-Test 🦀", "Incorrect body")


def main():
    binary = build()
    with tempfile.TemporaryDirectory(prefix="forge-smtp-") as base, socket.socket() as tls, \
            socket.socket() as starttls:
        work = Path(base)
        valid, wrong = certificates(work)
        for listener in (tls, starttls):
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.settimeout(25)
        env = dict(os.environ, RF_TEST_RELAY_CA=str(work / "ca.pem"),
                   RF_TEST_RELAY_TLS=str(tls.getsockname()[1]),
                   RF_TEST_RELAY_STARTTLS=str(starttls.getsockname()[1]))
        child = subprocess.Popen([binary, "--ignored", "--exact", TEST], env=env)
        try:
            exercise(tls, False, valid, wrong)
            exercise(starttls, True, valid, wrong)
            check(child.wait(timeout=20) == 0, "Rust mail test failed")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=10)
    print("Synchronous and async SMTP facades passed TLS and STARTTLS, including rejected roots and host names")


if __name__ == "__main__":
    main()
