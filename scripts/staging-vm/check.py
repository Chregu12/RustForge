#!/usr/bin/env python3
"""Host-side exercises for the local, dedicated RustForge guest only."""
import hashlib
import os
from pathlib import Path
import socket
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from staging_checks import (Probe, account_journey, check, check_outage,
                            check_recovery, eventually)


class Guest:
    def __init__(self, path, port, release):
        self.path = path.resolve(strict=True)
        self.port = port
        self.secrets = release
        self.serial = self.path / "serial.log"
        self.socket = self.path / "ctl.sock"
        info = self.path.stat()
        check(info.st_uid == os.getuid() and not info.st_mode & 0o077,
              "Expected a private guest directory owned by the caller")
        check(1024 <= port <= 65535, "Choose a loopback port above 1023")
        check(self.socket.is_socket() and not self.socket.is_symlink(),
              "The guest is not running")
        check(self.serial.is_file() and not self.serial.is_symlink(), "Missing guest console log")

    def log(self, since=0):
        with self.serial.open("rb") as handle:
            handle.seek(since)
            return handle.read()

    def control(self, action):
        marker = {"status": b"GUEST_STATUS pg=", "restart-app": b"GUEST_HTTPS_READY",
                  "pause-db": b"GUEST_PG_DOWN", "resume-db": b"GUEST_PG_UP",
                  "stop": b"GUEST_STAGE_EXIT=0"}[action]
        pos = self.serial.stat().st_size
        with socket.socket(socket.AF_UNIX) as channel:
            channel.settimeout(5)
            channel.connect(str(self.socket))
            channel.sendall((action + "\n").encode("ascii"))
            eventually(lambda: marker in self.log(pos), 60, "Guest did not confirm " + action)
        if action == "stop":
            eventually(lambda: not self.socket.exists(), 20, "Guest did not power off")
        return self.log(pos)


class GuestProbe(Probe):
    def internal(self, path, *, status=False):
        if not status:
            return self.send("GET", path, raw=True)
        connection = self.connect()
        try:
            connection.request("GET", path)
            reply = connection.getresponse()
            reply.read()
            return str(reply.status).encode("ascii")
        finally:
            connection.close()

    def await_mail(self, emails):
        hashes = [b"DELIVERED " + hashlib.sha256(email.encode("ascii")).hexdigest().encode("ascii")
                  for email in emails]

        def present():
            output = self.stage.log()
            return all(output.count(digest) == 1 for digest in hashes)

        eventually(present, 45, "Expected authenticated STARTTLS mail exactly once")


def exercise(guest, drill):
    probe = GuestProbe(guest)
    probe.ready()
    check(b"GUEST_STATUS pg=1" in guest.control("status"), "Database unavailable")
    start = guest.serial.stat().st_size
    fixture = account_journey(probe)
    print("Two accounts, cross-account denial, revocation, posts, uploads and mail passed", flush=True)
    if drill:
        guest.control("restart-app")
        probe.ready()
        probe.validate_persistence(fixture)
        print("Application restart preserved data and session revocation", flush=True)
        try:
            guest.control("pause-db")
            pending = check_outage(probe, fixture)
        finally:
            guest.control("resume-db")
        check_recovery(probe, pending)
        probe.validate_persistence(fixture)
        print("Database outage, recovery and registration replay passed", flush=True)
    metrics = probe.internal("/metrics")
    output = guest.log(start)
    check(b"http_requests_total{" in metrics, "Missing metrics")
    check(output.count(b"SMTP STARTTLS TLSv1.3 MLKEM768") >= (3 if drill else 2),
          "Missing SMTP negotiation evidence")
    check(b"GUEST_PEER_ONLY" in guest.log().rsplit(b"GUEST_NETWORK_OK", 1)[-1],
          "Database must be local to the guest")
    values = [fixture[key] for key in ("owner", "other", "revoked")]
    values.extend(credentials["password"] for credentials in fixture["credentials"])
    if drill:
        values.append(pending["password"])
    check(all(value.encode() not in metrics + output for value in values), "Sensitive log content")
    return dict(tls="TLSv1.3 MLKEM768", smtp="STARTTLS MLKEM768", postgres="local peer",
                isolation=True, uploads=True, mail=True, metrics=True, restart=drill, recovery=drill)
