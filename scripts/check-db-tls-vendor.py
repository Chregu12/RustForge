#!/usr/bin/env python3
"""Verify the database driver vendor tree from Cargo registry archives and reviewed patches."""

import argparse
import hashlib
import os
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from urllib.request import urlopen


ROOT = Path(__file__).resolve().parents[1]
# Registry checksums from the pre-patch workspace Cargo.lock. Cargo removes these
# checksums from the current lock when the crates are resolved as path dependencies.
CRATES = {
    "tiberius": ("0.13.0", "e07324791de2bdaed058af4aa433a0b5ec5c0beac407a9797419c19805df2415"),
    "mongodb": ("3.11.0", "60938225c35a391e1664afbfcfcf597959a6b0deaf55e9c7a32cd10944b21ec1"),
    "sqlx-core": ("0.9.1", "c08f9787cc5aff062567dea2205f8ae37a617b04342633ab4f74944858ea6072"),
    "sqlx-mysql": ("0.9.1", "19eeb93b96eb10a3a59dfb436f3daf87d2fc41168ed9e9dc153ec8257dd6a761"),
    "sqlx-postgres": ("0.9.1", "b0e9e02f764a1fe640eeefc8eb33eeddd274204654ec9f2db8ff851a1dee2364"),
}
# Never install upstream direnv shell hooks into a developer checkout.
EXCLUDED = {"Cargo.lock", ".envrc"}


def archive_path(cache, name, package, digest, download=None):
    archives = sorted(cache.glob(f"*/{package}.crate"))
    for archive in archives:
        if hashlib.sha256(archive.read_bytes()).hexdigest() == digest:
            return archive
    if archives:
        raise ValueError(f"no cached {package}.crate matches its pinned registry checksum")
    if download is None:
        raise ValueError(f"{package}.crate was not found in {cache}. Retry with --fetch.")
    # Only pinned crates may be fetched. Do not alter Cargo's own cache.
    path = download / f"{package}.crate"
    with urlopen(f"https://static.crates.io/crates/{name}/{package}.crate", timeout=60) as source:
        data = source.read(16 * 1024 * 1024 + 1)
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"downloaded {package}.crate differs from the pinned checksum")
    path.write_bytes(data)
    return path


def unpack(archive, package, target):
    with tarfile.open(archive) as source:
        for member in source:
            name = PurePosixPath(member.name)
            if name.is_absolute() or not name.parts or name.parts[0] != package or ".." in name.parts:
                raise ValueError(f"unexpected archive path {member.name!r}")
            relative = PurePosixPath(*name.parts[1:])
            if str(relative) in EXCLUDED or member.isdir():
                continue
            if not member.isfile():
                raise ValueError(f"unexpected archive entry type for {member.name!r}")
            path = target.joinpath(*relative.parts)
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as output:
                shutil.copyfileobj(source.extractfile(member), output)


def prepare_tests(name, source):
    """Keep upstream driver tests usable without shipping reusable signing keys."""
    if name == "tiberius":
        for item in ("customCA.key", "server.key", "server.pem", "passphrase.txt", "customCA.srl"):
            (source / "docker" / "certs" / item).unlink()
    elif name == "sqlx-core":
        manifest = source / "Cargo.toml"
        content = manifest.read_text(encoding="utf-8")
        content = content.replace("[dev-dependencies.tempfile]",
                                  '[dev-dependencies.rcgen]\nversion = "0.14.12"\n\n[dev-dependencies.tempfile]')
        manifest.write_bytes(content.encode("utf-8"))
        tls = source / "src/net/tls/tls_rustls.rs"
        contents = tls.read_text(encoding="utf-8")
        start = contents.index("    // A self-signed certificate and its key, for the test server only.")
        end = contents.index("    /// A peer that takes every write", start)
        contents = contents[:start] + contents[end:]
        contents = contents.replace(
            "        let ca = crate::net::tls::CertificateInput::Inline(CERT.as_bytes().to_vec());",
            """        let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let ca = crate::net::tls::CertificateInput::Inline(identity.cert.pem().into_bytes());""")
        contents = contents.replace("CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap()",
                                    "identity.cert.der().clone()")
        contents = contents.replace("PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap()",
                                    "PrivateKeyDer::Pkcs8(identity.signing_key.serialize_der().into())")
        tls.write_bytes(contents.encode("utf-8"))
    elif name in ("sqlx-mysql", "sqlx-postgres"):
        options = source / "src/options/mod.rs"
        contents = options.read_text(encoding="utf-8")
        start = contents.index("    /// Sets the SSL client key as a PEM-encoded byte slice.")
        end = contents.index("    pub fn ssl_client_key_from_pem", start)
        ty = "MySql" if name == "sqlx-mysql" else "Pg"
        example = f"""    /// Sets the SSL client key as a PEM-encoded byte slice.
    ///
    /// Load the private key at runtime from a protected file.
    ///
    /// ```no_run
    /// # use {name.replace('-', '_')}::{{{ty}SslMode, {ty}ConnectOptions}};
    /// let key = std::fs::read("/run/secrets/client.pem")?;
    /// let options = {ty}ConnectOptions::new()
    ///     .ssl_mode({ty}SslMode::VerifyFull)
    ///     .ssl_client_key_from_pem(key);
    /// # Ok::<_, std::io::Error>(())
    /// ```
"""
        if name == "sqlx-mysql":
            example = example.replace("VerifyFull", "VerifyIdentity")
        options.write_bytes((contents[:start] + example + contents[end:]).encode("utf-8"))


def files(root):
    if not root.is_dir():
        raise ValueError(f"missing directory {root}")
    result = {}
    for path in root.rglob("*"):
        if path.is_symlink():
            raise ValueError(f"unexpected symlink {path}")
        if path.is_file():
            result[path.relative_to(root)] = hashlib.sha256(path.read_bytes()).hexdigest()
    return result


def compare(expected, actual):
    originals, current = files(expected), files(actual)
    mismatches = sorted(path for path in originals.keys() | current.keys()
                        if originals.get(path) != current.get(path))
    if mismatches:
        raise ValueError(f"{actual.name} differs from registry source plus overlay:\n"
                         + "\n".join(f"  {path.as_posix()}" for path in mismatches))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo-home", type=Path,
                        default=Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")))
    parser.add_argument("--rebuild", type=Path, metavar="NEW_DIRECTORY",
                        help="write a fresh copy outside the existing vendor directory")
    parser.add_argument("--fetch", action="store_true",
                        help="download missing pinned registry archives into temporary storage")
    args = parser.parse_args()
    with (ROOT / "Cargo.lock").open("rb") as stream:
        lock = tomllib.load(stream)
    for package in lock["package"]:
        pin = CRATES.get(package["name"])
        if pin and pin[0] == package["version"] and package.get("source", "").startswith("registry+"):
            if package.get("checksum") != pin[1]:
                raise ValueError(f"workspace lock checksum differs for {package['name']}")

    with tempfile.TemporaryDirectory(prefix="rf-db-tls-vendor-") as scratch:
        expected = Path(scratch) / "vendor"
        expected.mkdir()
        for name, (version, digest) in CRATES.items():
            package = f"{name}-{version}"
            archive = archive_path(args.cargo_home / "registry" / "cache", name, package, digest,
                                   Path(scratch) if args.fetch else None)
            source = expected / name
            unpack(archive, package, source)
            patch = ROOT / "vendor" / "db-tls-patches" / f"{name}.patch"
            subprocess.run(["git", "apply", "--whitespace=nowarn", str(patch)], cwd=source, check=True)
            prepare_tests(name, source)
            if name == "mongodb":
                # The archive declares Apache-2.0 and includes its upstream
                # README notice. Include the standard license with the source.
                (source / "LICENSE").write_bytes((ROOT / "LICENSE").read_bytes().replace(b"\r\n", b"\n"))
            if args.rebuild is None:
                compare(source, ROOT / "vendor" / name)
            print(f"{package}: pinned source and overlay verified")

        if args.rebuild:
            shutil.copytree(expected, args.rebuild)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
