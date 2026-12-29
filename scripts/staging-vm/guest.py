#!/usr/bin/env python3
"""Guest-only controls for a disposable, isolated QEMU test image."""
import base64
from contextlib import suppress
import ctypes
import fcntl
import hashlib
import hmac
import os
from pathlib import Path
import socket
import socketserver
import struct
import sys


def network():
    # Only QEMU's isolated SLIRP network, with no default route or DNS.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as handle:
        def ioctl(name, request, payload):
            return fcntl.ioctl(handle, request, struct.pack("16s24s", name, payload))

        def up(name):
            flags = struct.unpack_from("H", ioctl(name, 0x8913, b""), 16)[0]
            ioctl(name, 0x8914, struct.pack("H", flags | 1))

        up(b"lo")
        ifaces = [name for _, name in socket.if_nameindex()
                  if name != "lo" and (Path("/sys/class/net") / name / "device").exists()]
        if len(ifaces) != 1:
            raise RuntimeError(f"Expected one private NIC, found {ifaces!r} in {socket.if_nameindex()!r}")
        name = ifaces[0].encode("ascii")
        for req, ip in [(0x8916, "10.0.2.15"), (0x891C, "255.255.255.0")]:
            ioctl(name, req, struct.pack("H2x4s", socket.AF_INET, socket.inet_aton(ip)))
        up(name)
        print("GUEST_NETWORK_OK", flush=True)


class Sink(socketserver.StreamRequestHandler):
    """Record a recipient digest after DATA. Never relay or retain message bodies."""
    timeout = 15

    def send(self, message):
        self.wfile.write(message + b"\r\n")

    def handle(self):
        with suppress(OSError):
            self.dialogue()

    def dialogue(self):
        self.send(b"220 localhost ESMTP")
        authenticated = False
        sender = False
        recipient = None
        for _ in range(32):
            command = self.rfile.readline(4097)
            if not command or len(command) > 4096 or not command.endswith(b"\r\n"):
                return
            command = command[:-2]
            upper = command.upper()
            if upper.startswith(b"EHLO "):
                self.send(b"250-localhost\r\n250 AUTH PLAIN")
            elif upper == b"QUIT":
                self.send(b"221 Goodbye")
                return
            elif upper.startswith(b"AUTH PLAIN "):
                if not hmac.compare_digest(command[11:], self.server.auth):
                    self.send(b"535 Access denied")
                    return
                authenticated = True
                self.send(b"235 OK")
            elif not authenticated:
                self.send(b"530 Authentication required")
                return
            elif upper.startswith(b"MAIL FROM:"):
                sender = True
                recipient = None
                self.send(b"250 OK")
            elif sender and upper.startswith(b"RCPT TO:<") and b">" in command:
                recipient = command.split(b"<", 1)[1].split(b">", 1)[0]
                self.send(b"250 OK")
            elif recipient and upper == b"DATA":
                self.send(b"354 Continue")
                budget = 2 * 1024 * 1024
                while budget > 0:
                    line = self.rfile.readline(8193)
                    if not line or len(line) > 8192:
                        return
                    if line == b".\r\n":
                        break
                    budget -= len(line)
                else:
                    self.send(b"552 Too large")
                    return
                print("DELIVERED", hashlib.sha256(recipient).hexdigest(), flush=True)
                self.send(b"250 Queued")
                sender = False
                recipient = None
            elif upper == b"RSET":
                sender = False
                recipient = None
                self.send(b"250 Reset")
            elif upper == b"NOOP":
                self.send(b"250 OK")
            else:
                self.send(b"500 Invalid sequence")
                return


class Mailbox(socketserver.TCPServer):
    allow_reuse_address = True


def main():
    if len(sys.argv) != 2 or os.getpid() == 1:
        raise SystemExit("Expected guest helper mode")
    mode = sys.argv[1]
    if mode == "mailbox":
        password = Path("/run/mail/password").read_bytes().strip()
        with Mailbox(("127.0.0.1", 3025), Sink) as server:
            server.auth = base64.b64encode(b"\x00stage\x00" + password)
            server.serve_forever()
    else:
        # Host execution must never change network interfaces or power state.
        if (Path("/proc/1/cmdline").read_bytes().find(b"/usr/local/bin/rf-guest-init") < 0
                or "rustforge.private_vm=1" not in Path("/proc/cmdline").read_text().split()):
            raise SystemExit("Requires the RustForge guest init and kernel marker")
        if mode == "network":
            network()
        elif mode == "stop":
            os.sync()
            if ctypes.CDLL(None).reboot(0x4321FEDC):
                raise SystemExit("Guest power-off failed")
        else:
            raise SystemExit("Unknown mode")


if __name__ == "__main__":
    main()
