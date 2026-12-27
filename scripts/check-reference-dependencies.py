#!/usr/bin/env python3
"""Check reference build features and report RustSec matches without repository exclusions."""
import argparse
import collections
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PROFILES = {
    "postgres-local": (["--no-default-features"], False, False),
    "sqlite-local": (["--no-default-features", "--features", "sqlite"], True, False),
    "postgres-s3": (["--no-default-features", "--features", "s3"], False, True),
    "default": ([], True, False),
    "sqlite-s3": (["--features", "s3"], True, True),
}


def audit(no_fetch):
    command = ["cargo", "audit", "--json", "--file", str(ROOT / "Cargo.lock")]
    if no_fetch:
        command.append("--no-fetch")
    # cargo-audit discovers its configuration in the working directory.
    with tempfile.TemporaryDirectory(prefix="rf-advisories-") as directory:
        result = subprocess.run(command, cwd=directory, text=True, stdout=subprocess.PIPE)
    report = json.loads(result.stdout)
    vulnerabilities = report["vulnerabilities"]
    if result.returncode != int(bool(vulnerabilities["count"])):
        raise RuntimeError(f"cargo audit exited with status {result.returncode}")
    if report["settings"]["ignore"] or vulnerabilities["count"] != len(vulnerabilities["list"]):
        raise RuntimeError("Expected a complete advisory report without ignored IDs")
    print("Workspace lockfile matches without exclusions:", vulnerabilities["count"])
    matches = collections.defaultdict(list)
    for kind, items in {"vulnerability": vulnerabilities["list"], **report["warnings"]}.items():
        for item in items:
            package = item["package"]
            key = (package["name"], package["version"])
            matches[key].append((kind, (item.get("advisory") or {}).get("id", kind)))
    return matches


def dependencies(target, profile):
    flags, sqlite, s3 = PROFILES[profile]
    command = ["cargo", "tree", "--locked", "--color", "never", "-p", "reference-app",
               "--edges", "normal,build", "--prefix", "none", "--format", "{p}", *flags]
    if target:
        command.extend(["--target", target])
    rows = subprocess.check_output(command, cwd=ROOT, text=True).splitlines()
    packages = set()
    for line in rows:
        name, version, *_ = line.split()
        if not version.startswith("v"):
            raise ValueError(f"Unrecognized cargo tree row {line!r}")
        packages.add((name, version[1:]))
    names = {name for name, _ in packages}
    expected = {"reference-app": True, "rf": True, "sqlx-postgres": True,
                "jiff": True, "jiff-tzdb": True, "time": True, "chrono": False,
                "rf-view": False, "tera": False, "chrono-tz": False, "chrono-tz-build": False,
                "sqlx-mysql": False, "rsa": False, "protobuf": False,
                "aws-sdk-s3": s3, "aws-smithy-json": s3, "libsqlite3-sys": sqlite,
                "rusqlite": sqlite, "sqlx-sqlite": sqlite}
    for name, present in expected.items():
        if (name in names) != present:
            raise RuntimeError(f"{target or 'host'} {profile}: expected {name} present={present}")
    return packages


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", action="append", help="Rust target triple, repeatable. Defaults to the host.")
    parser.add_argument("--no-fetch", action="store_true", help="use the local advisory database")
    args = parser.parse_args()
    matches = audit(args.no_fetch)
    failed = False
    for target in args.target or [None]:
        for profile in PROFILES:
            packages = dependencies(target, profile)
            findings = collections.defaultdict(list)
            for package in sorted(packages):
                for kind, advisory in matches.get(package, ()):
                    findings[kind].append(f"{package[0]} {package[1]} ({advisory})")
            count = len(findings["vulnerability"])
            print(f"{target or 'host'} {profile}: {len(packages)} packages, {count} vulnerability matches")
            for kind, items in findings.items():
                if items:
                    print(f"  {kind}: {', '.join(items)}")
            if count or findings["unsound"] or findings["yanked"] or findings["unmaintained"]:
                failed = True
    if failed:
        raise SystemExit("A reference build contains a vulnerable, unsound, unmaintained or yanked dependency")
    print("Driver selection verified. Run the separate workspace audit and cargo deny checks as well.")


if __name__ == "__main__":
    main()
