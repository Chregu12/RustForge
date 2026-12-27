"""Run a consumer with one renamed public dependency outside the RustForge workspace."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PACKAGES = {"rf": ROOT / "crates/rf", "rf-full": ROOT / "extensions/rf-full"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", choices=PACKAGES, nargs="?", default="rf")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--release", action="store_true")
    args = parser.parse_args()
    dependency = json.dumps(PACKAGES[args.package].as_posix(), ensure_ascii=False)
    # The fixture uses a file-backed SQLite database. The lean rf dependency
    # intentionally omits this driver. rf-full already enables it through rf.
    database = ', features = ["sqlite"]' if args.package == "rf" else ""
    overrides = "\n".join(
        f"{name} = {{ path = {json.dumps((ROOT / 'vendor' / name).as_posix())} }}"
        for name in ("sqlx-core", "sqlx-postgres", "sqlx-mysql", "mongodb", "tiberius")
    )
    # Avoid a fresh build for every invocation. Inherit the CI target cache.
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    with tempfile.TemporaryDirectory(prefix="rf externe App ü ") as tmp:
        project = Path(tmp)
        (project / "src").mkdir()
        shutil.copyfile(ROOT / "scripts/fixtures/public_facades.rs", project / "src/main.rs")
        # Seed the new dependency graph with the exact workspace versions. Cargo
        # replaces the root package and prunes unused crates in this private copy.
        shutil.copyfile(ROOT / "Cargo.lock", project / "Cargo.lock")
        (project / "Cargo.toml").write_text(
            f"""[workspace]
[package]
name = "rf-public-facades"
version = "0.0.0"
edition = "2021"
publish = false

[dependencies]
kit = {{ package = "{args.package}", path = {dependency}, default-features = false{database} }}

[patch.crates-io]
{overrides}
""",
            encoding="utf-8",
        )
        command = [os.environ.get("CARGO", "cargo"), "run", "--target-dir", str(target)]
        if args.release:
            command.append("--release")
        if args.offline:
            command.append("--offline")
        subprocess.run(command, cwd=project, check=True)
    print(f"External {args.package} consumer passed with no other direct dependency")


if __name__ == "__main__":
    main()
