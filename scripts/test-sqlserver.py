#!/usr/bin/env python3
"""Run the SQL Server dialect and TLS-peer tests, plus an opt-in engine test."""

import argparse
import os
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
DSN = "RF_ORM_TEST_SQLSERVER_CONNECTION"


def cargo_test(*args, package="rf-orm"):
    subprocess.run(
        ["cargo", "test", "--locked", "--offline", "-p", package, "--features", "sqlserver", *args],
        cwd=ROOT,
        check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--engine", action="store_true", help=f"run against the disposable instance selected by {DSN}"
    )
    args = parser.parse_args()
    if args.engine and not os.environ.get(DSN, "").strip():
        parser.error(f"--engine requires {DSN}")
    cargo_test("--lib", "sqlserver")
    cargo_test("--test", "sqlserver_tls")
    cargo_test("--lib", "sqlserver", package="rf-eloquent")
    if args.engine:
        cargo_test("--test", "sqlserver_facade", "--", "--ignored", "--exact",
                   "sql_server_facade_supports_crud_pagination_savepoints_and_scoped_wipe")
        cargo_test("--test", "sqlserver_models", "--", "--ignored", "--exact",
                   "sqlserver_typed_models_migrations_and_savepoints", package="rf-eloquent")


if __name__ == "__main__":
    main()
