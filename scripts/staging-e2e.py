#!/usr/bin/env python3
"""Exercise a disposable Linux deployment without reading the user's staging settings."""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import secrets
from tempfile import TemporaryDirectory

import staging as cli
import staging_backup
from staging_checks import check, drill, exercise, load_test, verify_handshakes, verify_transition
from staging_tls import executable


def recover_separately(stage, name, account):
    """Restore without relying on the source deployment's credentials."""
    cli.save_json(cli.SETTINGS, {"project": stage.project})
    target = cli.recovery_slot("rehearsal")
    source = cli.SETTINGS.read_bytes()
    try:
        result = cli.recover(cli.STATE, target, name, None)
        check(cli.SETTINGS.read_bytes() == source, "Recovery changed the original selection")
        check(result["invalidated_sessions"], "The recovery instance must have a new signing key")
        with cli.state_directory(target):
            restored = cli.Stage(**json.loads(cli.SETTINGS.read_text(encoding="utf-8")))
            check(restored.project != stage.project and restored.port != stage.port,
                  "The recovery project must be independent")
            restored.compose("down")
            restored.up()
            verify_transition(restored, account, invalidate_sessions=True)
        cli.Probe(stage).validate_persistence(account)
        return dict(independent=True, restart=True, new_credentials=True, verified_rows=True,
                    verified_files=True, verified_http=True)
    finally:
        with cli.state_directory(target):
            marker = target / "restore-started.json"
            if marker.exists():
                copy = cli.Stage(**json.loads(marker.read_text(encoding="utf-8")))
                check(copy.project.startswith("rustforge-restore-") and copy.project != stage.project,
                      "Refusing cleanup outside rehearsal")
                copy.compose("down", "--volumes", "--remove-orphans", timeout=240)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True, help="Previously built local application image")
    args = parser.parse_args()
    cli.require_local_linux()
    staging_backup.require_kemri()
    executable()
    image = cli.local_image(args.image)
    with TemporaryDirectory(prefix="rf-staging-check-") as temp:
        cli.STATE = Path(temp).resolve()
        cli.CREDENTIALS = cli.STATE / "secrets"
        cli.SETTINGS = cli.STATE / "active.json"
        cli.provision()
        stage = cli.Stage("rustforge-drill-" + secrets.token_hex(6), image, 0).isolated_copy()
        check(stage.project.startswith("rustforge-drill-"), "Temporary deployment required")
        try:
            stage.up()
            report, account = exercise(stage)
            report.update(verify_handshakes(stage))
            cli.rotate_certificates(stage)
            cli.Probe(stage).validate_persistence(account)
            report["certificate_rotation"] = True
            report["load"] = load_test(stage, 120, 4, 1000, profile="mixed")
            saved = staging_backup.backup(stage, cli.ensure_private)
            report["recovery"] = staging_backup.verify_backup(stage, saved["backup"], cli.ensure_private)
            report["separate_restore"] = recover_separately(stage, saved["backup"], account)
            report["drill"] = drill(stage)
            cli.Probe(stage).validate_persistence(account)
            print(json.dumps(report, indent=2))
        finally:
            stage.compose("down", "--volumes", "--remove-orphans", timeout=240)


if __name__ == "__main__":
    main()
