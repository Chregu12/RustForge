#!/usr/bin/env python3
"""Host-side staging contract tests. No external services, VM or root privileges."""
import asyncio
import gzip
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

if os.name != "posix":
    raise unittest.SkipTest("The VM manager runs on macOS or Linux")

VM = Path(__file__).resolve().parent / "staging-vm"
sys.path.insert(0, str(VM))
import image
import ingress
import manage
import recovery
from staging_backup import supports_kemri

CURRENT = "release-" + "a" * 16
PREVIOUS = "release-" + "b" * 16


class StagingVM(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.state = Path(tmp.name).resolve()
        self.settings = self.state / "config.json"
        self.config = dict(release=CURRENT, previous=PREVIOUS, port=28443,
                           backend=28444, kernel="/test-kernel", qemu="/test-qemu", firmware=None)
        manage.save_json(self.settings, self.config)
        (self.state / "os.ext4").touch()
        for name in (CURRENT, PREVIOUS):
            release = self.state / name
            release.mkdir()
            for file in ("ca.pem", "payload.ext4"):
                (release / file).write_bytes(name.encode())
            manage.save_json(release / "release.json", {
                "image": image.digest(release / "payload.ext4"),
                "ca": image.digest(release / "ca.pem"),
            })

    def test_boot_is_isolated_and_never_reuses_an_unknown_pid(self):
        args = manage.command(self.state, self.config)
        self.assertIn("user,id=stage,restrict=on,ipv6=off,hostfwd=tcp:127.0.0.1:28444-10.0.2.15:8443", args)
        self.assertFalse(set(args) & {"-virtfs", "-fsdev", "-vnc", "-qmp"})
        self.assertIn("readonly=on", " ".join(args))
        for port, backend in [(0, 9001), (9000, 9000), (9000, 65536), (9000, "22")]:
            with self.subTest(port=port, backend=backend), self.assertRaises(RuntimeError):
                manage.command(self.state, dict(self.config, port=port, backend=backend))
        (self.state / "vm.pid").write_text("2")
        with self.assertRaises(RuntimeError):
            manage.command(self.state, self.config)
        self.assertTrue((self.state / "vm.pid").exists())

    def test_only_private_owned_unlinked_state_is_accepted(self):
        with patch.object(manage, "STATE", self.state / "private" / "vm"):
            old = os.umask(0o077)
            self.addCleanup(os.umask, old)
            root = manage.private_state()
            root.chmod(0o755)
            with self.assertRaisesRegex(RuntimeError, "private"):
                manage.private_state()
            root.rmdir()
            root.symlink_to(self.state, target_is_directory=True)
            with self.assertRaisesRegex(RuntimeError, "linked"):
                manage.private_state()

    def test_operation_lock_and_supervisor_are_independent(self):
        with manage.lock(self.state / "operation.lock"):
            with self.assertRaises(manage.Busy), manage.lock(self.state / "operation.lock"):
                self.fail("concurrent operation")
            self.assertFalse(manage.active(self.state))
            with manage.lock(self.state / "service.lock"):
                self.assertTrue(manage.active(self.state))
        self.assertFalse(manage.active(self.state))
        (self.state / "service.lock").unlink()
        (self.state / "service.lock").symlink_to(self.settings)
        with self.assertRaisesRegex(RuntimeError, "linked"):
            manage.active(self.state)

    def test_stopped_rollback_changes_only_the_release_pointer(self):
        args = SimpleNamespace(action="rollback")
        manage.run(self.state, args)
        after = json.loads(self.settings.read_text())
        self.assertEqual(after, dict(self.config, release=PREVIOUS, previous=CURRENT))
        self.assertEqual((self.state / "os.ext4").read_bytes(), b"")
        manage.run(self.state, args)
        self.assertEqual(json.loads(self.settings.read_text()), self.config)

    def test_bad_release_cannot_change_selection_or_stop_current_service(self):
        for name in ("../release", "release-/tmp", None, "release-" + "f" * 16):
            with self.assertRaises(RuntimeError):
                image.selection(self.state, name)
        for file in ("ca.pem", "payload.ext4"):
            path = self.state / PREVIOUS / file
            original = path.read_bytes()
            path.write_bytes(b"changed")
            with self.assertRaisesRegex(RuntimeError, "changed"):
                manage.run(self.state, SimpleNamespace(action="rollback"))
            self.assertEqual(json.loads(self.settings.read_text()), self.config)
            path.write_bytes(original)

    def test_tls_renewal_preserves_executables_and_selects_only_a_new_ca(self):
        old, new = self.state / CURRENT, self.state / PREVIOUS
        for release in (old, new):
            meta = release / "release.json"
            details = json.loads(meta.read_text())
            details.update(binaries={"rf-transport": "abc", "reference-app": "def"},
                           packages={"postgresql": "1234"})
            manage.save_json(meta, details)
        candidate = dict(self.config, release=PREVIOUS, previous=CURRENT)
        args = SimpleNamespace(action="renew-tls")
        with patch.object(recovery, "fresh_release", return_value=PREVIOUS) as rebuild, \
                patch.object(manage, "active", return_value=True), \
                patch.object(manage, "replace_live") as switch:
            manage.run(self.state, args)
            rebuild.assert_called_once_with(self.state, old / "payload.ext4", preserve_helpers=True)
            switch.assert_called_once_with(self.state, self.config, candidate)
        with patch.object(recovery, "fresh_release", return_value=PREVIOUS) as rebuild:
            (self.state / "vm.pid").touch()
            with self.assertRaisesRegex(RuntimeError, "may still be running"):
                manage.run(self.state, args)
            rebuild.assert_not_called()
            (self.state / "vm.pid").unlink()
            for key in ("binaries", "packages"):
                manage.save_json(new / "release.json", dict(details, **{key: {}}))
                with self.assertRaisesRegex(RuntimeError, "inputs changed"):
                    manage.run(self.state, args)
                self.assertEqual(json.loads(self.settings.read_text()), self.config)
            manage.save_json(new / "release.json", details)
            rebuild.return_value = CURRENT
            with self.assertRaisesRegex(RuntimeError, "authority did not rotate"):
                manage.run(self.state, args)
            rebuild.return_value = PREVIOUS
            manage.run(self.state, args)
            self.assertEqual(json.loads(self.settings.read_text()), candidate)
            (new / "payload.ext4").write_bytes(b"corrupted")
            rebuild.reset_mock()
            with self.assertRaisesRegex(RuntimeError, "disk changed"):
                manage.run(self.state, args)
            rebuild.assert_not_called()

    def test_post_switch_failure_restarts_previous_release_and_rechecks_original_fixture(self):
        prior = dict(self.config)
        next_release = dict(self.config, release=PREVIOUS, previous=CURRENT)
        with patch.object(manage, "active", return_value=True), \
             patch.object(manage, "status"), patch.object(manage, "guest_for"), \
             patch.object(manage, "GuestProbe") as probe, \
             patch.object(manage, "account_journey", return_value="old-login"), \
             patch.object(manage, "up") as up, patch.object(manage, "down") as down:
            validate = probe.return_value.validate_persistence
            validate.side_effect = [RuntimeError("failed candidate"), None]
            with self.assertRaisesRegex(RuntimeError, "failed candidate"):
                manage.replace_live(self.state, prior, next_release)
            self.assertEqual([item.args[1] for item in down.call_args_list], [prior, next_release])
            self.assertEqual([item.args[1] for item in up.call_args_list], [next_release, prior])
            self.assertEqual([item.args for item in validate.call_args_list], [("old-login",)] * 2)
        self.assertEqual(json.loads(self.settings.read_text()), self.config)
        self.assertFalse((self.state / "switch.json").exists())

    def test_release_manifests_reject_traversal_wrong_architecture_and_duplicates(self):
        package = self.state / "binaries"
        package.mkdir()
        # Only a file-format header is required for this parser fixture.
        header = b"\x7fELF\x02\x01" + bytes(12) + b"\xb7\x00"
        binary = package / "rf-transport"
        binary.write_bytes(header)
        (package / "reference-app").write_bytes(header)
        digest = image.digest(binary)
        line = f"{digest}  rf-transport\n"
        valid = line + f"{digest}  reference-app\n"
        def copy(text):
            (package / "SHA256SUMS").write_text(text)
            with TemporaryDirectory(dir=self.state) as folder:
                return image.files(package, Path(folder))
        self.assertEqual(len(copy(valid)), 2)
        for invalid in (line, line * 2, valid.replace("reference-app", "../reference-app"),
                        valid.replace(digest, "0" * 64), valid + "invalid\n"):
            with self.subTest(value=invalid), self.assertRaises(RuntimeError):
                copy(invalid)
        binary.write_bytes(header[:-2] + b"\x3e\x00")
        with self.assertRaisesRegex(RuntimeError, "ARM64"):
            copy(valid.replace(digest, image.digest(binary), 1))
        binary.unlink()
        binary.symlink_to(package / "reference-app")
        with self.assertRaisesRegex(RuntimeError, "linked"):
            copy(valid)


    def test_named_instances_are_bounded_and_cannot_escape_private_state(self):
        for name in ("", "..", "/tmp/stage", "_", "-x", "x" * 13, "green/blue", "a.b"):
            with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, "instance name"):
                manage.instance_path(name)
        self.assertEqual(manage.instance_path("green-2"), manage.STATE.with_name("linux-vm-green-2"))
        self.assertEqual(manage.instance_path(None), manage.STATE)

    def test_restore_refuses_existing_disk_or_conflicting_listener_before_any_shutdown(self):
        target = self.state.parent / (self.state.name + "-new")
        for port, backend in ((self.config["port"], 28544), (1, 28544), (28543, 28543),
                              (28543, self.config["backend"]), (28543, 70000)):
            with self.assertRaisesRegex(RuntimeError, "ports"):
                recovery.validate_destination(self.state, self.config, target, port, backend)
        with self.assertRaisesRegex(RuntimeError, "new guest"):
            recovery.restore(self.state, self.config, "invalid", self.state, 28543, 28544)
        with patch.object(manage, "STATE", self.state), patch.object(manage, "down") as down:
            args = SimpleNamespace(action="backup-drill", destination="fresh", port=28443, backend=28544)
            with self.assertRaisesRegex(RuntimeError, "ports"):
                manage.recover(self.state, self.config, args)
            down.assert_not_called()

    def test_recovery_bounds_expansion_and_preserves_sparse_tail(self):
        source = self.state / "compressed"
        expected = b"hello" + bytes(2 * recovery.CHUNK)
        source.write_bytes(gzip.compress(expected))
        restored = self.state / "restored"
        recovery.inflate(source, restored, len(expected))
        self.assertEqual(restored.read_bytes(), expected)
        for delta in (-1, 1):
            with self.assertRaisesRegex(RuntimeError, "Oversized|Truncated"):
                recovery.inflate(source, self.state / f"other{delta}", len(expected) + delta)
        with self.assertRaises(FileExistsError):
            recovery.inflate(source, restored, len(expected))

    @unittest.skipUnless(supports_kemri(), "OpenSSL 3.6 or later required")
    def test_sealed_guest_authenticates_both_objects_before_restore(self):
        keys = recovery.prepare(self.state)
        root = self.state / "os.ext4"
        root.write_bytes(b"test guest disk")
        with patch.object(recovery, "check_disk"):
            name = recovery.seal(self.state, keys, root, self.state / CURRENT)
        folder, keys, details = recovery.authenticate(self.state, name)
        self.assertEqual(sorted(p.name for p in folder.iterdir()),
                         ["inputs.cms", "manifest.json", "manifest.mac", "os.cms"])
        self.assertEqual(details["scheme"], "CMS-ML-KEM-768-AES-256-GCM")
        args = SimpleNamespace(action="verify-backup", backup=name)
        with patch.object(manage, "down") as stop, patch.object(recovery, "check_disk") as fsck:
            manage.run(self.state, args)
            self.assertEqual(fsck.call_count, 2)
            for call in fsck.call_args_list:
                self.assertFalse(call.args[0].exists())
            report = json.loads((self.state / "backup.json").read_text())
            self.assertEqual(report["backup"], name)
            self.assertEqual(report["volumes"], ["inputs", "os"])
            self.assertTrue(report["readback"])
            stop.assert_not_called()
            (self.state / "backup.json").unlink()
            fsck.side_effect = RuntimeError("bad filesystem")
            with self.assertRaisesRegex(RuntimeError, "bad filesystem"):
                manage.run(self.state, args)
            self.assertFalse((self.state / "backup.json").exists())
            self.assertFalse(fsck.call_args.args[0].exists())
        with patch.object(recovery, "check_disk"):
            for key, data in [("os", root.read_bytes()), ("inputs", CURRENT.encode())]:
                output = self.state / ("restored-" + key)
                recovery.unpack(folder, keys, details, key, output)
                self.assertEqual(output.read_bytes(), data)
        for member in ("manifest.json", "manifest.mac", "inputs.cms", "os.cms"):
            file = folder / member
            original = file.read_bytes()
            file.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
            with self.subTest(member=member), patch.object(recovery, "decrypt") as decrypt:
                with self.assertRaisesRegex(RuntimeError, "authentication failed|failed verification"):
                    recovery.authenticate(self.state, name)
                decrypt.assert_not_called()
            file.write_bytes(original)
        for invalid in ("../" + name, "", None):
            with self.assertRaisesRegex(RuntimeError, "identifier"):
                recovery.authenticate(self.state, invalid)

    def test_guest_scripts_are_syntax_checked_and_refuse_a_host_shell(self):
        for file in (VM / "rf-guest-init", VM / "start.sh"):
            subprocess.run(["bash", "-n", file], check=True)
            result = subprocess.run(["bash", file], capture_output=True, timeout=5)
            self.assertNotEqual(result.returncode, 0)


class StageIngress(unittest.IsolatedAsyncioTestCase):
    async def test_fragmented_bytes_pass_once_and_an_idle_client_does_not_block(self):
        seen = []
        payload = b"\x16" + bytes(range(256)) * 512
        async def echo(reader, writer):
            try:
                data = await reader.readexactly(len(payload))
                seen.append(data)
                writer.write(data)
                await writer.drain()
            finally:
                writer.close()
                await writer.wait_closed()

        upstream = await asyncio.start_server(echo, "127.0.0.1", 0, family=socket.AF_INET)
        async with upstream:
            relay = ingress.Ingress(upstream.sockets[0].getsockname()[1])
            listener = await asyncio.start_server(relay.serve, "127.0.0.1", 0)
            async with listener:
                port = listener.sockets[0].getsockname()[1]
                _, idle = await asyncio.open_connection("127.0.0.1", port)
                reader, active = await asyncio.open_connection("127.0.0.1", port)
                try:
                    active.write(payload[:1])
                    await active.drain()
                    await asyncio.sleep(0)
                    active.write(payload[1:])
                    await active.drain()
                    received = await asyncio.wait_for(reader.readexactly(len(payload)), 5)
                    self.assertEqual(received, payload)
                    self.assertEqual(seen, [payload])
                finally:
                    for writer in (active, idle):
                        writer.close()
                        await writer.wait_closed()
                    await asyncio.wait_for(asyncio.gather(*relay.active), 5)
                self.assertFalse(relay.active)


if __name__ == "__main__":
    unittest.main()
