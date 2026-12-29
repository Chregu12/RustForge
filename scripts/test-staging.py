#!/usr/bin/env python3
"""Fail-closed deployment checks. Use cargo staging drill for the live rehearsal."""
from dataclasses import asdict, replace
import json
import io
import tarfile
import os
import ssl
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import staging as cli
import staging_checks as checks
import staging_backup as backups
from staging_tls import connection_error


class StagingTests(unittest.TestCase):
    def test_transport_errors_keep_the_reason_but_never_echo_diagnostics(self):
        for reason, kind in [
            (b"TIMEOUT", TimeoutError), (b"REFUSED", ConnectionRefusedError),
            (b"INTERRUPTED", ConnectionResetError), (b"NETWORK", ConnectionError),
            (b"CERTIFICATE", ssl.SSLCertVerificationError),
            (b"TRUST", ssl.SSLCertVerificationError), (b"TLS", ssl.SSLError),
            (b"unexpected", ConnectionError),
        ]:
            with self.subTest(reason=reason):
                error = connection_error(b"ERROR " + reason + b"\n", b"secret certificate details")
                self.assertIs(type(error), kind)
                self.assertNotIn("secret", str(error))
        self.assertIsInstance(connection_error(b"", b"invalid certificate"),
                              ssl.SSLCertVerificationError)

    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name)
        patcher = patch.multiple(cli, STATE=self.path, SETTINGS=self.path / "active.json",
                                 CREDENTIALS=self.path / "secret")
        patcher.start()
        self.addCleanup(patcher.stop)
        self.stage = cli.Stage("rustforge-stage-0123456789ab", "sha256:" + "1" * 64, 18543)
        self.new = "sha256:" + "2" * 64
        self.stage.save()

    def test_recovery_instance_is_separate_and_cannot_be_reused(self):
        before = cli.SETTINGS.read_bytes()
        for name in ("", ".", "../other", "work/else", "My-Slot", "x" * 41):
            with self.assertRaises(RuntimeError):
                cli.recovery_slot(name)
        target = cli.recovery_slot("safe")
        target.mkdir(mode=0o700)
        with patch.object(cli, "docker") as docker:
            with self.assertRaisesRegex(RuntimeError, "unused recovery instance"):
                cli.recover(self.path, target, "invalid", None)
            docker.assert_not_called()
        with cli.state_directory(target):
            self.assertEqual(cli.CREDENTIALS, target / "secrets")
            self.assertFalse(cli.SETTINGS.exists())
        self.assertEqual(cli.SETTINGS.read_bytes(), before)

    def test_recovery_rejects_preexisting_resources_or_unlabelled_volumes(self):
        copy = replace(self.stage, project="rustforge-restore-0123456789ab")
        target = cli.recovery_slot("collision")
        target.mkdir(mode=0o700)
        with cli.state_directory(target), patch.object(cli, "docker") as docker:
            docker.return_value = b"other-container"
            with self.assertRaisesRegex(RuntimeError, "already in use"):
                copy.claim_recovery()
            docker.side_effect = [b"", b"", b"", f"{copy.project}_uploads\n".encode()]
            with self.assertRaisesRegex(RuntimeError, "volume already exists"):
                copy.claim_recovery()
            self.assertFalse((target / "restore-started.json").exists())
            docker.side_effect = None
            docker.return_value = b""
            copy.claim_recovery()
            with self.assertRaisesRegex(RuntimeError, "already started"):
                copy.claim_recovery()
            copy.save()
            with self.assertRaisesRegex(RuntimeError, "unused recovery slot"):
                copy.require_empty_recovery()

    def test_failed_persistent_restore_preserves_original_and_stops_its_own_project(self):
        target = cli.recovery_slot("failure")
        source = cli.SETTINGS.read_bytes()
        metadata = (self.path, self.path, {"image": self.stage.image})
        def fail(stage, *_):
            stage.claim_recovery()
            raise RuntimeError("invalid rows")
        with patch.object(cli, "read_backup", return_value=metadata), \
                patch.object(cli, "local_image", return_value=self.stage.image), \
                patch.object(cli, "provision"), patch.object(cli, "check_credentials"), \
                patch.object(cli, "docker", return_value=b""), \
                patch.object(cli, "restore_payload", side_effect=fail), \
                patch.object(cli.Stage, "compose", autospec=True) as compose, \
                self.assertRaisesRegex(RuntimeError, "invalid rows"):
            cli.recover(self.path, target, "synthetic", None)
        stage, *commands = compose.call_args.args
        self.assertTrue(stage.project.startswith("rustforge-restore-"))
        self.assertEqual(commands, ["down"])
        self.assertEqual(cli.SETTINGS.read_bytes(), source)
        self.assertFalse((target / "active.json").exists())

    def test_concurrent_deployments_fail_and_lock_is_reusable(self):
        with cli.operation_lock():
            with self.assertRaises(RuntimeError), cli.operation_lock():
                self.fail("second lock acquired")
        with cli.operation_lock():
            self.assertTrue(cli.SETTINGS.exists())

    def test_bindings_and_project_selection_fail_closed(self):
        with patch.object(cli, "docker") as docker:
            for values in ({"port": 22}, {"port": 65536}, {"image": "latest"},
                           {"project": "other-project"}, {"project": "rustforge-stage-abc"}):
                with self.assertRaises(RuntimeError):
                    replace(self.stage, **values).compose("ps")
            with self.assertRaises(RuntimeError):
                self.stage.isolated_copy().save()
            with self.assertRaises(RuntimeError):
                checks.restore(self.stage, self.path)
            docker.assert_not_called()

    def test_remote_and_windows_network_hosts_are_refused_before_connecting(self):
        for host in ("tcp://example.test", "ssh://example.test", "npipe:////host/pipe/docker_engine"):
            with patch.dict(os.environ, {"DOCKER_HOST": host}, clear=True), \
                    patch.object(cli, "docker") as docker, self.assertRaises(RuntimeError):
                cli.require_local_linux()
            docker.assert_not_called()

    def test_compose_ignores_environment_overrides(self):
        with patch.dict(os.environ, {"RF_STAGE_IMAGE": "other", "COMPOSE_FILE": "unrelated.yml",
                                     "RF_STAGE_UNKNOWN": "unexpected"}), patch.object(cli, "docker") as docker:
            self.stage.compose("ps")
        env = docker.call_args.kwargs["env"]
        self.assertEqual(env["RF_STAGE_IMAGE"], self.stage.image)
        self.assertEqual(env["COMPOSE_DISABLE_ENV_FILE"], "1")
        self.assertNotIn("COMPOSE_FILE", env)
        self.assertNotIn("RF_STAGE_UNKNOWN", env)

    def test_preview_failure_does_not_deploy_or_save_candidate(self):
        with patch.object(cli, "preview_upgrade", side_effect=RuntimeError("invalid schema")), \
                patch.object(cli.Stage, "up") as start, self.assertRaises(RuntimeError):
            self.stage.activate(self.new)
        start.assert_not_called()
        self.assertEqual(json.loads(cli.SETTINGS.read_text()), asdict(self.stage))

    def test_full_check_failure_restores_running_release_and_persisted_selection(self):
        with patch.object(cli, "preview_upgrade", return_value={}), \
                patch.object(cli, "verify_transition"), \
                patch.object(cli, "exercise", side_effect=RuntimeError("upload failed")), \
                patch.object(cli.Stage, "up", autospec=True) as start, self.assertRaises(RuntimeError):
            self.stage.activate(self.new)
        self.assertEqual([call.args[0].image for call in start.call_args_list],
                         [self.new, self.stage.image])
        self.assertEqual(json.loads(cli.SETTINGS.read_text()), asdict(self.stage))

    def test_only_compatible_upgrades_become_a_rollback_target(self):
        with patch.object(cli, "preview_upgrade", return_value={}), \
                patch.object(cli, "verify_transition") as verify, \
                patch.object(cli, "exercise"), patch.object(cli.Stage, "up"):
            self.assertEqual(self.stage.activate(self.new).previous, self.stage.image)
            upgraded = self.stage.activate(self.new, invalidate_sessions=True)
            self.assertIsNone(upgraded.previous)
            verify.assert_called_with(upgraded, {}, True)
            self.assertEqual(json.loads(cli.SETTINGS.read_text()), asdict(upgraded))
            with self.assertRaises(RuntimeError):
                upgraded.activate(self.new, invalidate_sessions=True)

    def test_credential_directory_ownership_and_secret_preservation_on_renewal(self):
        def certificates(path):
            for file in cli.CERT_FILES:
                (path / file).write_text("test-only material")
        with patch.object(cli, "issue_certificates", side_effect=certificates):
            with self.assertRaises(RuntimeError):
                cli.provision()
            cli.SETTINGS.unlink()
            cli.provision()
            old = [(cli.CREDENTIALS / file).read_bytes() for file in ("admin", "jwt", "db-url", "smtp")]
            cli.provision(renew=True)
            self.assertEqual(old, [(cli.CREDENTIALS / file).read_bytes()
                                   for file in ("admin", "jwt", "db-url", "smtp")])
            if os.name == "posix":
                self.assertEqual(cli.CREDENTIALS.stat().st_mode & 0o077, 0)
                cli.CREDENTIALS.chmod(0o755)
                with self.assertRaises(RuntimeError):
                    cli.provision()

    def test_legacy_or_incomplete_configuration_cannot_reuse_volumes(self):
        cli.ensure_private(cli.CREDENTIALS)
        with self.assertRaisesRegex(RuntimeError, "legacy"):
            cli.check_credentials()
        for name in [*cli.CERT_FILES, "db-user", "db-url", "jwt", "admin", "smtp", "smtp-auth"]:
            (cli.CREDENTIALS / name).write_text("3" * 64)
        (cli.CREDENTIALS / "db-url").write_text("postgres://example?sslmode=disable")
        with self.assertRaisesRegex(RuntimeError, "transport"):
            cli.check_credentials()

    def test_certificate_failure_rolls_back_the_entire_chain(self):
        cli.SETTINGS.unlink()
        generation = iter(["initial", "renewed"])

        def certificates(path):
            material = next(generation)
            for name in cli.CERT_FILES:
                (path / name).write_text(material)
        with patch.object(cli, "issue_certificates", side_effect=certificates):
            cli.provision()
            self.stage.save()
            with patch.object(cli.Stage, "up") as up, \
                    patch.object(cli, "verify_handshakes", side_effect=RuntimeError("TLS failed")), \
                    self.assertRaisesRegex(RuntimeError, "TLS failed"):
                cli.rotate_certificates(self.stage)
            self.assertEqual(up.call_count, 2)
            self.assertTrue(all((cli.CREDENTIALS / name).read_text() == "initial"
                                for name in cli.CERT_FILES))

    def test_a_verified_chain_alone_cannot_pass_staging(self):
        from subprocess import CompletedProcess
        classical = b"TLSv1.3\nVerification: OK\nNegotiated TLS1.3 group: X25519\nSignature type: mldsa65\n"
        for output in [classical, classical.replace(b"X25519", b"MLKEM768").replace(b"mldsa65", b"rsa_pss")]:
            with patch.object(checks.subprocess, "run", return_value=CompletedProcess([], 0, output)), \
                    self.assertRaisesRegex(RuntimeError, "negotiated parameters"):
                checks.verify_handshakes(self.stage)

    def test_limits_checked_before_connecting(self):
        for count, clients, threshold in ((0, 1, 100), (1, 2, 100), (100, 33, 10),
                                           (20001, 1, 10), (100, 4, 0)):
            with self.assertRaises(RuntimeError):
                checks.load_test(self.stage, count, clients, threshold)

    def test_artifact_capture_always_restarts_even_on_failed_dump(self):
        with patch.object(cli.Stage, "compose"), patch.object(cli.Stage, "up") as up, \
                patch.object(cli.Stage, "execute", side_effect=OSError("disk full")), \
                self.assertRaises(OSError):
            checks.archive(self.stage, self.path)
        up.assert_called_once()


    def sample_archive(self, path, upload, kind=tarfile.REGTYPE):
        with tarfile.open(path, "w") as tape:
            info = tarfile.TarInfo(upload)
            info.type = kind
            info.size = 7
            tape.addfile(info, io.BytesIO(b"example"))

    def test_upload_backup_distinguishes_pending_objects_and_required_bytes(self):
        path = self.path / "files"
        key = "uploads/1/bd6b040e-e087-4cfc-ac59-cbfedbe7e32e"
        with tarfile.open(path, "w") as tape:
            directory = tarfile.TarInfo("./uploads/.rf-health")
            directory.type = tarfile.DIRTYPE
            tape.addfile(directory)
        missing = backups.upload_inventory(path, {key: "pending"})
        with self.assertRaises(RuntimeError):
            backups.upload_inventory(path, {key: "required"})
        self.sample_archive(path, key)
        digest = backups.upload_inventory(path, {key: "pending"})
        self.assertNotEqual(missing, digest)
        self.assertEqual(backups.upload_inventory(path, {key: "required"}), digest)
        self.sample_archive(path, "uploads/.rf-health/stale")
        with self.assertRaises(RuntimeError):
            backups.upload_inventory(path, {key: "pending"})

    def test_restore_rejects_traversal_device_links_and_mismatched_file_tables(self):
        path = self.path / "files"
        example = "uploads/1/bd6b040e-e087-4cfc-ac59-cbfedbe7e32e"
        for member, kind in (("../" + example, tarfile.REGTYPE), ("/" + example, tarfile.REGTYPE),
                             (example, tarfile.SYMTYPE), (example, tarfile.CHRTYPE),
                             (example, tarfile.LNKTYPE)):
            self.sample_archive(path, member, kind)
            with self.assertRaises(RuntimeError):
                backups.upload_inventory(path, [member])
        self.sample_archive(path, "./" + example)
        backups.upload_inventory(path, [example])
        with self.assertRaises(RuntimeError):
            backups.upload_inventory(path, [])

    def test_backup_selection_cannot_rename_or_replace_active_project(self):
        for name in ("..", "/other", "20261201T123456Z-000000000000000/../active.json", ""):
            with patch.object(cli, "docker") as docker, self.assertRaises(RuntimeError):
                backups.verify_backup(self.stage, name, cli.ensure_private)
            docker.assert_not_called()

    @patch.object(backups, "require_kemri", return_value=None)
    def test_recovery_directory_loss_blocks_silent_key_replacement(self, _):
        (self.path / backups.BACKUPS / "existing").mkdir(parents=True)
        with self.assertRaises(RuntimeError):
            backups.create_keys(self.path)
        self.assertFalse((self.path / backups.RECOVERY).exists())

    def test_no_recovery_downgrade_without_an_openssl_kem_recipient(self):
        with patch.object(backups, "supports_kemri", return_value=False), self.assertRaisesRegex(
                RuntimeError, "OpenSSL 3.6"):
            backups.create_keys(self.path)
        self.assertFalse((self.path / backups.RECOVERY).exists())

    @unittest.skipUnless(backups.supports_kemri(), "OpenSSL 3.6+ required for CMS KEMRI")
    def test_cms_backup_readback_and_tamper_detection_before_container_start(self):
        root = self.path
        (root / backups.BACKUPS).mkdir(mode=0o700)
        keys = backups.create_keys(root)
        plain = root / "source"
        plain.mkdir()
        payload = b"private database marker"
        (plain / "database").write_bytes(payload)
        upload = "uploads/3/bd6b040e-e087-4cfc-ac59-cbfedbe7e32e"
        self.sample_archive(plain / "files", upload)
        dest = root / backups.BACKUPS / "20261227T123456Z-0000000000000001"
        details = backups.seal(self.stage, plain, dest, keys, {}, [upload])
        self.assertEqual(details["version"], 2)
        self.assertEqual(details["scheme"], backups.SCHEME)
        header = backups.openssl("cms", "-cmsout", "-print", "-inform", "DER", "-in", dest / "database.cms")
        for item in (b"id-smime-ori-kem", b"ML-KEM-768", b"aes-256-gcm"):
            self.assertIn(item, header)
        files = {p.name: p.read_bytes() for p in dest.iterdir()}
        self.assertEqual(set(files), {"database.cms", "files.cms", "manifest.json", "manifest.mac"})
        self.assertNotIn(payload, b"".join(files.values()))
        backups.decrypt(dest / "database.cms", root / "readback", keys)
        self.assertEqual((root / "readback").read_bytes(), payload)
        self.assertEqual(backups.verify(dest, keys, self.stage.project), details)
        with self.assertRaises(RuntimeError):
            backups.verify(dest, keys, self.stage.project + "x")
        for name, data in files.items():
            (dest / name).write_bytes(bytes([data[0] ^ 1]) + data[1:])
            with patch.object(cli, "docker") as docker, patch.object(backups, "decrypt") as decrypt:
                with self.assertRaises(RuntimeError):
                    backups.verify_backup(self.stage, dest.name, cli.ensure_private)
                docker.assert_not_called()
                decrypt.assert_not_called()
            (dest / name).write_bytes(data)

    @unittest.skipUnless(backups.supports_kemri(), "OpenSSL 3.6+ required for CMS KEMRI")
    def test_replacing_recipient_rejects_classical_or_mismatched_key_before_encryption(self):
        (self.path / backups.BACKUPS).mkdir()
        keys = backups.create_keys(self.path)
        recipient = keys / backups.KEYS[1]
        original = recipient.read_bytes()
        source = self.path / "test"
        source.write_bytes(b"fixture")
        destination = self.path / "test.cms"
        backups.openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                        "-subj", "/CN=Wrong transport", "-keyout", self.path / "wrong",
                        "-out", recipient)
        recipient.chmod(0o600)
        with self.assertRaisesRegex(RuntimeError, "ML-KEM-768"):
            backups.encrypt(source, destination, keys)
        recipient.write_bytes(original)
        backups.openssl("genpkey", "-algorithm", "ML-KEM-768", "-out", keys / backups.KEYS[0])
        with self.assertRaisesRegex(RuntimeError, "differ"):
            backups.encrypt(source, destination, keys)
        self.assertFalse(destination.exists())


if __name__ == "__main__":
    unittest.main()
