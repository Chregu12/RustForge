import contextlib
import io
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import rf_artifact as rf


def run(*args):
    with patch.object(sys, "argv", ["rf_artifact.py", *map(str, args)]):
        rf.main()


class ArtifactTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "app"
        self.source.write_bytes(bytes(range(256)) * 16)
        self.package = self.root / "app.rfa"
        self.output = self.root / "restored"
        self.recipient = self.root / "recipient"
        self.signer = self.root / "signer"
        run("keygen", "recipient", self.recipient)
        run("keygen", "signer", self.signer)
        self.seal(self.package)

    def seal(self, path):
        run(
            "seal",
            self.source,
            path,
            "--signing-key",
            self.signer / "private.pem",
            "--recipient-key",
            self.recipient / "public.pem",
        )

    def unseal(self):
        run(
            "unseal",
            self.package,
            self.output,
            "--decryption-key",
            self.recipient / "private.pem",
            "--verification-key",
            self.signer / "public.pem",
        )

    def reject(self, action, reason):
        with (
            contextlib.redirect_stderr(io.StringIO()) as stderr,
            self.assertRaises(SystemExit) as e,
        ):
            action()
        self.assertEqual(e.exception.code, 2)
        self.assertIn(reason, stderr.getvalue())

    def test_round_trip(self):
        other = self.root / "second.rfa"
        self.seal(other)
        self.assertNotEqual(self.package.read_bytes(), other.read_bytes())
        self.assertNotIn(self.source.read_bytes(), self.package.read_bytes())
        self.unseal()
        self.assertEqual(self.output.read_bytes(), self.source.read_bytes())
        for path in (
            self.signer / "private.pem",
            self.recipient / "private.pem",
            self.output,
        ):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)

    def test_no_overwrite(self):
        self.output.write_bytes(b"keep")
        self.reject(self.unseal, "Errno 17")
        self.assertEqual(self.output.read_bytes(), b"keep")

    def test_tampering_and_truncation(self):
        original = self.package.read_bytes()
        for index in (len(rf.MAGIC), rf.KEM_END, rf.HEADER_SIZE, -1):
            with self.subTest(index=index):
                changed = bytearray(original)
                changed[index] ^= 1
                self.package.write_bytes(changed)
                self.reject(self.unseal, "authentication failed")
                self.assertFalse(self.output.exists())
        self.package.write_bytes(original[: rf.OVERHEAD - 1])
        self.reject(self.unseal, "unsupported artifact format")
        self.assertFalse(self.output.exists())

    def test_wrong_keys(self):
        for role in ("recipient", "signer"):
            wrong = self.root / ("wrong-" + role)
            run("keygen", role, wrong)
            with patch.object(self, role, wrong):
                self.reject(self.unseal, "authentication failed")
                self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
