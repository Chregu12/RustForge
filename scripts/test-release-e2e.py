#!/usr/bin/env python3
"""Exercise the release runner without a real database or external commands."""

from argparse import Namespace
from contextlib import redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
from runpy import run_path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

from reference_app import check_mail, wait_for_mail

api = run_path(str(Path(__file__).with_name("release-e2e.py")))
runner = api["verify"].__globals__


class ReleaseChecks(unittest.TestCase):
    def test_delayed_mail_still_requires_exactly_one_delivery_per_account(self):
        with TemporaryDirectory() as tmp:
            work = Path(tmp)
            mailbox = work / "mailbox"
            mailbox.mkdir()
            addresses = ["first@example.test", "second@example.test"]
            first = mailbox / "1.eml"
            first.write_text(addresses[0], encoding="ascii")
            second = mailbox / "2.eml"
            with patch("reference_app.time.sleep",
                       side_effect=lambda _: second.write_text(addresses[1], encoding="ascii")) as poll:
                wait_for_mail(work, len(addresses))
                poll.assert_called_once()
            check_mail(work, addresses)
            second.write_text(addresses[0], encoding="ascii")
            with self.assertRaises(AssertionError):
                check_mail(work, addresses)
            second.unlink()
            with patch("reference_app.time.monotonic", side_effect=[0, 16]):
                with self.assertRaisesRegex(AssertionError, "Timed out"):
                    wait_for_mail(work, len(addresses))

    def test_environment_excludes_existing_database_and_transport_settings(self):
        dangerous = (
            "DATABASE_URL", "SMOKE_DATABASE_URL", "RF_FORGE_TEST_POSTGRES_URL",
            "JWT_SECRET", "SMTP_HOST", "SMTP_PASS", "PGPASSWORD", "PGHOST",
            "PGSERVICEFILE", "SMOKE_COMPOSE_OVERRIDE", "COMPOSE_FILE", "APP_IMAGE",
            "MAIL_MAILBOX", "RF_STORAGE_ROOT", "MAIL_FROM", "SMOKE_BINARY",
            "RF_TLS_CERT_FILE", "RF_TLS_KEY_FILE", "RF_TRANSPORT_BIN", "DATABASE_URL_FILE",
            "JWT_SECRET_FILE",
        )
        values = {name: "unrelated" for name in dangerous}
        with patch.dict(os.environ, dict(values, CARGO_BUILD_JOBS="2"), clear=True):
            self.assertEqual(api["test_environment"](), {"CARGO_BUILD_JOBS": "2"})

    def test_cargo_outputs_accept_spaces_and_reject_missing_or_ambiguous_executables(self):
        def artifact(name, path):
            return json.dumps({
                "reason": "compiler-artifact", "target": {"kind": ["bin"], "name": name},
                "executable": str(path),
            }) + "\n"

        with TemporaryDirectory(prefix="RustForge Zürich ") as tmp:
            forge = Path(tmp).resolve() / "forge.exe"
            app = forge.with_name("reference-app.exe")
            forge.touch()
            app.touch()
            probe = forge.with_name("rf-transport.exe")
            probe.touch()
            output = artifact("forge", forge)
            with self.assertRaises(ValueError):
                api["executables"](output)
            output += artifact("reference-app", app)
            with self.assertRaises(ValueError):
                api["executables"](output)
            output += artifact("rf-transport", probe)
            self.assertEqual(api["executables"](output), (forge, app, probe))
            with self.assertRaises(ValueError):
                api["executables"](output + artifact("forge", app))
            with self.assertRaises(FileNotFoundError):
                api["executables"](artifact("forge", forge.with_name("missing")))

    def test_list_is_side_effect_free(self):
        args = Namespace(postgres=True, postgres_bin=None, list=True, smtp=True, compose=True)
        with redirect_stdout(StringIO()) as plan, patch.object(subprocess, "run") as command:
            api["verify"](args)
        command.assert_not_called()
        self.assertIn("PostgreSQL outage", plan.getvalue())
        self.assertIn("Generated Compose", plan.getvalue())
        self.assertIn("STARTTLS", plan.getvalue())
        self.assertNotIn("passed", plan.getvalue())

    def test_failed_starter_stops_private_cluster_and_prevents_later_steps(self):
        server = Mock()
        server.pid_file.exists.return_value = True
        server.url = "private-api-database"
        server.create_starter_database.return_value = "private-starter-database"
        fixtures = {"Postgres": Mock(return_value=server), "postgres_bin": Mock(return_value=Path("."))}
        paths = (Path("release/forge"), Path("release/reference-app"), Path("release/rf-transport"))
        args = Namespace(postgres=False, postgres_bin=Path("."), list=False, smtp=False, compose=True)
        commands = []

        def run(*command, env):
            commands.append((command, env))
            if "--postgres" in command:
                raise subprocess.CalledProcessError(7, command)

        with patch.dict(runner, RECOVERY=fixtures, executables=Mock(return_value=paths), run=run,
                        target_directory=Mock(return_value=Path("target"))), \
                patch.object(subprocess, "run"), redirect_stdout(StringIO()):
            with self.assertRaises(subprocess.CalledProcessError):
                api["verify"](args)
        server.stop.assert_called_once_with()
        self.assertEqual(len(commands), 4)
        self.assertNotIn("SMOKE_DATABASE_URL", commands[0][1])
        self.assertNotIn("RF_FORGE_TEST_POSTGRES_URL", commands[1][1])
        self.assertEqual(commands[2][1]["SMOKE_DATABASE_URL"], server.url)
        self.assertEqual(commands[3][1]["RF_FORGE_TEST_POSTGRES_URL"], "private-starter-database")

    def test_exact_cargo_binary_when_target_triple_and_stale_binary_are_present(self):
        with TemporaryDirectory(prefix="Forge Zürich ") as directory:
            root = Path(directory).resolve()
            triple = "x86_64-pc-windows-msvc"
            stale = root / "release" / "release-demo.exe"
            selected = root / triple / "release" / "release-demo.exe"
            for file in (stale, selected):
                file.parent.mkdir(parents=True)
                file.touch()
            response = json.dumps({
                "reason": "compiler-artifact",
                "target": {"kind": ["bin"], "name": "release-demo"},
                "executable": str(selected),
            })
            env = {"CARGO_BUILD_TARGET": triple, "CARGO": "local-cargo"}
            metadata = Mock(stdout=json.dumps({"target_directory": str(root)}))
            with patch.object(subprocess, "run", side_effect=[metadata, Mock(stdout=response)]) as call:
                self.assertEqual(api["target_directory"](env), root)
                exe = api["STARTER"]["starter_executable"](root, env)
            self.assertEqual(exe, selected)
            self.assertIn("metadata", call.call_args_list[0].args[0])
            self.assertIn("--locked", call.call_args_list[1].args[0])
            self.assertIn("local-cargo", call.call_args_list[1].args[0])

    def test_invalid_cargo_target_directory_stops_the_run(self):
        for bad in (None, "", "relative/directory"):
            response = Mock(stdout=json.dumps({"target_directory": bad}))
            with patch.object(subprocess, "run", return_value=response), self.assertRaises(ValueError):
                api["target_directory"]({})

    def test_foreign_postmaster_file_cannot_be_stopped(self):
        with TemporaryDirectory(prefix="rf-pid-") as directory:
            root = Path(directory).resolve()
            with patch("socket.socket") as socket:
                socket.return_value.__enter__.return_value.getsockname.return_value = ("127.0.0.1", 54321)
                postgres = api["RECOVERY"]["Postgres"](root, root, 15)
            postgres.data.mkdir()
            postgres.pid_file.write_text(f"99999\n{root}\n1\n{postgres.port}\n\n")
            with patch.object(subprocess, "run") as command:
                with self.assertRaises(AssertionError):
                    postgres.stop()
            command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
