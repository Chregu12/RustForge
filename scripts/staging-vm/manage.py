#!/usr/bin/env python3
"""Local RustForge Linux VM with private storage and a loopback TLS listener."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import platform
import re
from tempfile import TemporaryDirectory
import signal
import subprocess
import sys
import time

if os.name != "posix":
    raise SystemExit("The isolated Linux VM requires a macOS or Linux host")

import fcntl

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import recovery
from image import digest, install, payload, selection, tool
from check import Guest, GuestProbe, exercise
from staging import save_json
from staging_checks import account_journey, check, eventually, load_test, verify_ingress, verify_transition

STATE = HERE.parents[1] / ".rustforge" / "linux-vm"


def instance_path(instance):
    if instance is None:
        return STATE
    check(isinstance(instance, str) and re.fullmatch(r"[a-z0-9][a-z0-9-]{0,11}", instance),
          "Use 1 to 12 lowercase letters, numbers and hyphens for the instance name")
    return STATE.with_name(STATE.name + "-" + instance)


def check_target_length(path):
    check(len(bytes(path / "ctl.sock")) < 104, "Move the checkout to a shorter path for UNIX sockets")


def private_state(instance=None):
    os.umask(0o077)
    state = instance_path(instance)
    check_target_length(state)
    for path in (state.parent, state):
        check(not path.is_symlink(), "Refusing a linked VM directory")
        path.mkdir(mode=0o700, exist_ok=True)
        stat = path.stat()
        check(stat.st_uid == os.getuid() and not stat.st_mode & 0o077,
              f"VM state must be private and owned by your account at {path}")
    return state


class Busy(RuntimeError):
    """Another supervisor or operation owns this lock."""


@contextmanager
def lock(path):
    check(not path.is_symlink(), "Unexpected linked VM lock")
    with path.open("a+b") as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise Busy("VM operation in progress") from exc
        yield


def active(state):
    try:
        with lock(state / "service.lock"):
            return False
    except Busy:
        return True


def verified_release(state, config):
    release = selection(state, config["release"])
    metadata = release / "release.json"
    check(metadata.is_file() and not metadata.is_symlink(), "Missing release manifest")
    details = json.loads(metadata.read_text())
    image = release / "payload.ext4"
    check(not image.is_symlink() and digest(image) == details["image"], "Release disk changed")
    ca = release / "ca.pem"
    check(ca.is_file() and not ca.is_symlink(), "Missing CA certificate")
    if "ca" in details:
        check(digest(ca) == details["ca"], "Release CA changed")
    else:
        # The first guest format pinned only the complete release disk.
        original = subprocess.run([tool("debugfs"), "-R", "cat /ca.pem", image],
                                  capture_output=True, check=True, timeout=60).stdout
        check(original and original == ca.read_bytes(), "Release CA changed")
    return release


def command(state, config):
    port = config["backend"]
    check(all(type(config[k]) is int and 1024 <= config[k] <= 65535 for k in ("port", "backend"))
          and port != config["port"], "Invalid loopback ports")
    verified_release(state, config)
    root = state / "os.ext4"
    check(root.is_file() and not root.is_symlink(), "Missing private VM disk")
    check(not (state / "vm.pid").exists(), "Guest PID file still present. Check its owner first")
    args = [config["qemu"]]
    if config["firmware"]:
        args += ["-L", config["firmware"]]
    accelerator = "tcg"
    if platform.machine().lower() in ("arm64", "aarch64"):
        if sys.platform == "darwin":
            accelerator = "hvf"
        elif os.access("/dev/kvm", os.R_OK | os.W_OK):
            accelerator = "kvm"
    cpu = "max" if accelerator == "tcg" else "host"
    return args + [
        "-machine", f"virt,accel={accelerator}", "-cpu", cpu, "-smp", "1", "-m", "896",
        "-display", "none", "-nodefaults", "-no-reboot", "-monitor", "none",
        "-kernel", config["kernel"],
        "-append", "console=ttyAMA0 root=/dev/vda rw rootwait init=/usr/local/bin/rf-guest-init "
                   "panic=1 loglevel=4 rustforge.private_vm=1",
        "-drive", "if=none,id=root,format=raw,file=os.ext4",
        "-drive", f"if=none,id=inputs,format=raw,readonly=on,file={config['release']}/payload.ext4",
        "-device", "virtio-blk-device,drive=inputs", "-device", "virtio-blk-device,drive=root",
        "-netdev", f"user,id=stage,restrict=on,ipv6=off,hostfwd=tcp:127.0.0.1:{port}-10.0.2.15:8443",
        "-device", "virtio-net-device,netdev=stage",
        "-chardev", "socket,id=ctl,path=ctl.sock,server=on,wait=off,logfile=serial.log,logappend=on",
        "-serial", "chardev:ctl", "-pidfile", "vm.pid",
    ]


def guest_for(state, config):
    return Guest(state, config["port"], selection(state, config["release"]))


def supervise(state, config):
    """The two children are the only processes this supervisor owns."""
    with lock(state / "service.lock"):
        args = command(state, config)
        log = state / "serial.log"
        log.touch(mode=0o600, exist_ok=True)
        offset = log.stat().st_size
        stopping = False

        def shutdown(*_):
            nonlocal stopping
            stopping = True

        signal.signal(signal.SIGTERM, shutdown)
        signal.signal(signal.SIGINT, shutdown)
        proxy = None
        marker = state / "serving.json"
        marker.unlink(missing_ok=True)
        vm = subprocess.Popen(args, cwd=state, stdin=subprocess.DEVNULL)
        try:
            def booted():
                check(vm.poll() is None and not stopping, "VM failed during startup")
                with log.open("rb") as records:
                    records.seek(offset)
                    return b"GUEST_HTTPS_READY" in records.read()

            eventually(booted, 240, "No readiness signal from VM")
            proxy = subprocess.Popen([sys.executable, "-B", str(HERE / "ingress.py"),
                                      "--port", str(config["port"]), "--backend", str(config["backend"])],
                                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
            check(proxy.stdout.readline().strip() == f"Ready on 127.0.0.1:{config['port']}".encode(),
                  "Ingress could not bind")
            save_json(marker, {"pid": os.getpid(), "release": config["release"]})
            while not stopping and vm.poll() is None:
                check(proxy.poll() is None, "Ingress exited")
                time.sleep(.5)
        finally:
            marker.unlink(missing_ok=True)
            if proxy is not None and proxy.poll() is None:
                proxy.terminate()
                proxy.wait(timeout=15)
            if vm.poll() is None:
                # Stop with PostgreSQL's clean shutdown and a final sync.
                # Never signal a process identified by a stored PID.
                try:
                    guest_for(state, config).control("stop")
                finally:
                    vm.wait(timeout=90)


def up(state, config):
    marker = state / "serving.json"
    if not active(state):
        with (state / "supervisor.log").open("ab") as log:
            command_line = [sys.executable, "-B", str(HERE / "manage.py")]
            if state != STATE:
                instance = state.name[len(STATE.name) + 1:]
                check(state == instance_path(instance), "Invalid serving directory")
                command_line += ["--instance", instance]
            process = subprocess.Popen([*command_line, "serve"],
                                       stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                       start_new_session=True)
        def ready():
            check(process.poll() is None, "VM startup failed. Inspect the private supervisor.log")
            return marker.is_file() and json.loads(marker.read_text()).get("pid") == process.pid
        eventually(ready, 260, "Timed out starting the local VM")
    check(marker.is_file(), "Guest is not ready")
    return status(state, config)


def status(state, config):
    check(active(state), "VM is stopped")
    guest = guest_for(state, config)
    check(b"GUEST_STATUS pg=1" in guest.control("status"), "PostgreSQL unavailable")
    GuestProbe(guest).ready()
    print(f"{config['release']} ready at https://127.0.0.1:{guest.port} via TLSv1.3 MLKEM768")


def down(state, config):
    if active(state):
        guest_for(state, config).control("stop")
        eventually(lambda: not active(state), 90, "Supervisor is still running")
    check(not (state / "vm.pid").exists(), "Guest process may still be running")
    print("VM stopped. The database and uploads are retained.", flush=True)


def replace_live(state, config, candidate):
    """For backward-compatible schemas only. This never rewinds the database."""
    check(active(state), "Start the current release for a verified switch")
    before = guest_for(state, config)
    verified_release(state, candidate)
    status(state, config)
    fixture = account_journey(GuestProbe(before))
    settings = state / "config.json"
    down(state, config)
    try:
        save_json(settings, candidate)
        up(state, candidate)
        probe = GuestProbe(guest_for(state, candidate))
        probe.validate_persistence(fixture)
        account_journey(probe)
    except BaseException:
        # The previously healthy release must remain selectable even when
        # startup fails. Never start a second process on top of a running VM.
        if active(state):
            down(state, candidate)
        check(not (state / "vm.pid").exists(), "Inspect the stopped guest before recovery")
        save_json(settings, config)
        up(state, config)
        GuestProbe(guest_for(state, config)).validate_persistence(fixture)
        print("Restored and verified the preceding release.", file=sys.stderr, flush=True)
        raise
    print("Verified old data, login, mail, uploads, access controls and revoked sessions.",
          flush=True)
    save_json(state / "switch.json", {"from": config["release"], "to": candidate["release"],
                                      "persistence": True, "accounts": True})


def renew_tls(state, config):
    """Use only files from the verified read-only release disk for renewal."""
    selected = verified_release(state, config)
    running = active(state)
    check(running or not (state / "vm.pid").exists(), "Guest process may still be running")
    name = recovery.fresh_release(state, selected / "payload.ext4", preserve_helpers=True)
    candidate = dict(config, previous=config["release"], release=name)
    fresh = verified_release(state, candidate)
    old = json.loads((selected / "release.json").read_text())
    new = json.loads((fresh / "release.json").read_text())
    check(all(old[key] == new[key] for key in ("binaries", "packages")),
          "Release inputs changed during certificate renewal")
    check(digest(selected / "ca.pem") != digest(fresh / "ca.pem"),
          "Certificate authority did not rotate")
    if running:
        replace_live(state, config, candidate)
    else:
        save_json(state / "config.json", candidate)
    print("Renewed local CA and service certificates for", name, flush=True)


def verify_backup(state, name):
    report = recovery.verify_disks(state, name)
    save_json(state / "backup.json", report)
    print(json.dumps(report, sort_keys=True), flush=True)


def take_backup(state, config):
    release = verified_release(state, config)
    keys = recovery.prepare(state)
    with TemporaryDirectory(dir=state) as tmp:
        copy = Path(tmp) / "os.ext4"
        running = active(state)
        if running:
            down(state, config)
        try:
            recovery.copy_stopped(state, copy)
        finally:
            if running:
                up(state, config)
        # Compression, encryption and verification run with the main guest back up.
        name = recovery.seal(state, keys, copy, release)
    verify_backup(state, name)
    return name


def recover(state, config, args):
    target = instance_path(args.destination)
    recovery.validate_destination(state, config, target, args.port, args.backend)
    check_target_length(target)
    fixture = None
    if args.action == "backup-drill":
        status(state, config)
        fixture = account_journey(GuestProbe(guest_for(state, config)))
        name = take_backup(state, config)
        GuestProbe(guest_for(state, config)).validate_persistence(fixture)
    else:
        name = args.backup
    candidate = recovery.restore(state, config, name, target, args.port, args.backend)
    print(f"Prepared isolated recovery instance {args.destination}", flush=True)
    with lock(target / "operation.lock"):
        try:
            up(target, candidate)
            guest = guest_for(target, candidate)
            if fixture is not None:
                verify_transition(guest, fixture, True)
            report = exercise(guest, False)
            report["tested_database_outage"] = report.pop("recovery")
            report.update(backup=name, restored=True, session_keys_rotated=True,
                          instance=args.destination, release=candidate["release"],
                          verified_preexisting_accounts=fixture is not None)
            save_json(target / "restore.json", report)
        finally:
            if active(target):
                down(target, candidate)
    if fixture is not None:
        GuestProbe(guest_for(state, config)).validate_persistence(fixture)
    print(json.dumps(report, sort_keys=True))


def run(state, args):
    settings = state / "config.json"
    check(not settings.is_symlink(), "Invalid VM configuration")
    config = json.loads(settings.read_text()) if settings.exists() else None
    if args.action == "install":
        check(not active(state) and not (state / "vm.pid").exists(), "Stop the VM before installing")
        return install(state, args, config)
    check(config is not None, "Install a local VM release first")
    if args.action == "backup":
        take_backup(state, config)
        return
    if args.action == "verify-backup":
        return verify_backup(state, args.backup)
    if args.action == "renew-tls":
        return renew_tls(state, config)
    if args.action in ("backup-drill", "restore"):
        return recover(state, config, args)
    if args.action == "upgrade":
        check(active(state), "Start the VM before a verified upgrade")
        name = payload(state, args.binaries, args.packages)
        candidate = dict(config, previous=config["release"], release=name)
        return replace_live(state, config, candidate)
    if args.action == "rollback":
        previous = selection(state, config.get("previous"))
        candidate = dict(config, previous=config["release"], release=previous.name)
        if active(state):
            return replace_live(state, config, candidate)
        check(not (state / "vm.pid").exists(), "Guest process may still be running")
        verified_release(state, candidate)
        save_json(settings, candidate)
        print("Selected", previous.name, "with existing data")
        return
    if args.action == "serve":
        return supervise(state, config)
    if args.action == "up":
        return up(state, config)
    if args.action == "down":
        return down(state, config)
    if args.action == "status":
        return status(state, config)
    guest = guest_for(state, config)
    if args.action == "posts":
        print(json.dumps(GuestProbe(guest).send("GET", "/posts"), ensure_ascii=False))
        return
    if args.action == "tls-test":
        result = verify_ingress(guest)
    elif args.action == "load":
        check(1 <= args.clients <= 32 and args.clients <= args.requests <= 20000
              and args.max_p95_ms > 0, "Invalid load test limits")
        case = None
        if args.profile == "mixed":
            check(args.requests >= 6, "Mixed traffic requires at least six requests")
            case = account_journey(GuestProbe(guest))
        result = load_test(guest, args.requests, args.clients, args.max_p95_ms,
                           args.profile, fixture=case)
    else:
        result = exercise(guest, args.action == "drill")
    result.update(release=config["release"])
    save_json(state / (args.action + ".json"), result)
    print(json.dumps(result, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", help="Name of a separate local staging guest")
    actions = parser.add_subparsers(dest="action", required=True)
    for action in ["up", "down", "status", "test", "posts", "rollback", "serve"]:
        actions.add_parser(action)
    actions.add_parser("backup", help="Take an encrypted cold backup. Briefly stop the guest if active.")
    verify = actions.add_parser("verify-backup", help="Authenticate, decrypt and check both guest disks")
    verify.add_argument("backup", help="Authenticated backup identifier")
    actions.add_parser("renew-tls", help="Reissue the installed release's CA and certificates")
    for action in ("restore", "backup-drill"):
        capture = actions.add_parser(action, help="Recover into a new independent guest, verify and stop it")
        if action == "restore":
            capture.add_argument("backup", help="Authenticated backup identifier")
        capture.add_argument("--as", dest="destination", required=True)
        capture.add_argument("--port", type=int, default=28543)
        capture.add_argument("--backend", type=int, default=28544)
    actions.add_parser("tls-test", help="Check the leaf signature and reject hybrid and classical key exchange")
    actions.add_parser("drill", help="Restart this VM's API and briefly stop its PostgreSQL server")
    prepare = actions.add_parser("install", help="Prepare a stopped VM from trusted local files")
    for name in ("rootfs", "packages", "binaries", "qemu", "kernel", "firmware"):
        prepare.add_argument("--" + name, type=Path, required=name in ("packages", "binaries"))
    prepare.add_argument("--port", type=int, default=28443)
    prepare.add_argument("--backend", type=int, default=28444)
    upgrade = actions.add_parser("upgrade", help="Check old and new data across a compatible release switch")
    for name in ("packages", "binaries"):
        upgrade.add_argument("--" + name, type=Path, required=True)
    load = actions.add_parser("load")
    load.add_argument("--requests", type=int, default=120)
    load.add_argument("--clients", type=int, default=4)
    load.add_argument("--profile", choices=["public", "mixed"], default="public")
    load.add_argument("--max-p95-ms", type=int, default=500)
    args = parser.parse_args()
    state = private_state(args.instance)
    if args.action == "serve":
        return run(state, args)
    with lock(state / "operation.lock"):
        return run(state, args)


if __name__ == "__main__":
    main()
