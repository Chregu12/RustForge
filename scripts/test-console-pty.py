#!/usr/bin/env python3
"""Verify real terminal input, cancellation, password echo and detached input.

Run after cargo build --locked -p rf-console --example release_prompt.
Optional --forge checks the interactive generator in a private temporary app.
The generated project is local and no worker or deployment is started.
"""
import argparse
import errno
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import time


class Terminal:
    def __init__(self, args, cwd=None):
        import pty
        import termios
        import fcntl
        import struct

        self.output = bytearray()
        self.pos = 0
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            try:
                fcntl.ioctl(1, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 110, 0, 0))
                os.environ["TERM"] = "xterm-256color"
                if cwd:
                    os.chdir(cwd)
                os.execv(args[0], args)
            except BaseException:
                os._exit(127)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self.pid is not None:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
            self.pid = None
        os.close(self.fd)

    def read(self, timeout):
        if not select.select([self.fd], [], [], max(0, timeout))[0]:
            raise TimeoutError("no terminal output")
        try:
            data = os.read(self.fd, 8192)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            data = b""
        self.output.extend(data)
        if len(self.output) > 1024 * 1024:
            raise AssertionError("excessive terminal output")
        return data

    def expect(self, needle):
        target = needle.encode()
        end = time.monotonic() + 20
        while True:
            found = self.output.find(target, self.pos)
            if found >= 0:
                self.pos = found + len(target)
                return
            if time.monotonic() > end or not self.read(end - time.monotonic()):
                raise AssertionError(f"terminal did not produce {needle!r}")

    def send(self, data, *, hidden=False):
        if hidden:
            import termios

            limit = time.monotonic() + 5
            while termios.tcgetattr(self.fd)[3] & termios.ECHO:
                if time.monotonic() >= limit:
                    raise AssertionError("password input still echoes")
                time.sleep(0.01)
        os.write(self.fd, data)

    def finish(self, success=True):
        end = time.monotonic() + 20
        while self.read(end - time.monotonic()):
            if time.monotonic() > end:
                raise TimeoutError("terminal did not close")
        _, status = os.waitpid(self.pid, 0)
        self.pid = None
        code = os.waitstatus_to_exitcode(status)
        if (code == 0) != success:
            raise AssertionError(f"unexpected command exit {code}")


def run_example(binary):
    detached = subprocess.run(
        [binary], input=b"ignored\n", stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        timeout=10, check=False,
    )
    if detached.returncode == 0 or b"NonInteractive" not in detached.stderr:
        raise AssertionError("detached command must return a non-interactive error")
    with Terminal([binary]) as terminal:
        terminal.expect("Project name")
        terminal.send(b"\x03")
        terminal.expect("Cancelled")
        terminal.finish(False)
    secret = os.urandom(12).hex().encode()
    with Terminal([binary]) as terminal:
        terminal.expect("Project name")
        terminal.send(b"\r")
        terminal.expect("A value is required.")
        terminal.send(b"Demo\r")
        terminal.expect("Worker count")
        terminal.send(b"0\r")
        terminal.expect("Enter a whole number")
        terminal.send(b"12\r")
        terminal.expect("1/2")
        terminal.send(b"\x1b[B")
        terminal.expect("2/2")
        terminal.send(b"\r")
        terminal.expect("Example password")
        terminal.send(secret + b"\n", hidden=True)
        terminal.expect("Show summary?")
        terminal.send(b"y")
        terminal.expect("project=Demo workers=12 target=1")
        terminal.finish()
        if secret in terminal.output:
            raise AssertionError("password appeared in the terminal output")
    print("terminal validation, choices, echo, cancellation and detached execution passed")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("example", type=Path)
    parser.add_argument("--forge", type=Path)
    args = parser.parse_args()
    if sys.platform == "win32":
        parser.error("the PTY check requires Unix, use the cross-platform Rust tests on Windows")
    run_example(str(args.example.resolve(strict=True)))
    if args.forge:
        run_forge(str(args.forge.resolve(strict=True)))


def run_forge(forge):
    with tempfile.TemporaryDirectory(prefix="rustforge-console-") as folder:
        app = Path(folder) / "interactive"
        subprocess.run([forge, "new", "interactive"], check=True, cwd=folder, timeout=30)
        with Terminal([forge, "make:model"], app) as terminal:
            terminal.expect("Model name")
            terminal.send(b"Message\r")
            for label, response in (("Create migration?", b"y"), ("Create factory?", b"n"),
                                    ("Create seeder?", b"n"), ("Add timestamps?", b"n"),
                                    ("Add soft deletes?", b"y")):
                terminal.expect(label)
                terminal.send(response)
            terminal.finish()
        with Terminal([forge, "make:controller"], app) as terminal:
            terminal.expect("Controller name")
            terminal.send(b"Message\r")
            terminal.expect("1/4")
            terminal.send(b"\x1b[B")
            terminal.expect("2/4")
            terminal.send(b"\r")
            terminal.expect("Create route?")
            terminal.send(b"y")
            terminal.expect("Add to resource routes?")
            terminal.send(b"y")
            terminal.finish()
        model = (app / "src/models/message.rs").read_text()
        migration = next((app / "src/migrations").glob("*_create_messages_table/up.sql")).read_text()
        controller = (app / "src/controllers/message_controller.rs").read_text()
        if "deleted_at" not in migration or "created_at" in migration or "restore(" not in model:
            raise AssertionError("model or migration ignored the selected options")
        if "inventory::submit!" not in controller:
            raise AssertionError("generated controller has no route registration")
        print("interactive model, migration and controller generation passed")


if __name__ == "__main__":
    main()
