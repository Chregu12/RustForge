"""Build private, local-only Debian guest volumes from operator-supplied inputs."""
import hashlib
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from staging import issue_certificates, save_json
from staging_checks import check


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def tool(name):
    for folder in ["/opt/homebrew/opt/e2fsprogs/sbin", "/usr/sbin", "/sbin"]:
        binary = Path(folder, name)
        if binary.is_file():
            return str(binary)
    found = shutil.which(name)
    check(found is not None, "Install e2fsprogs to prepare VM images")
    return found


def files(source, target, *, packages=False):
    """Copy only the files named in a trusted release manifest. Reject path traversal."""
    entries = {}
    manifest = source / "SHA256SUMS"
    check(manifest.is_file() and not manifest.is_symlink(), "Expected a regular SHA256SUMS file")
    for line in manifest.read_text(encoding="ascii").splitlines():
        match = re.fullmatch(r"([a-f0-9]{64})  ([a-zA-Z0-9_.+~-]+)", line)
        check(match, "Invalid SHA256SUMS entry")
        expected, name = match.groups()
        if packages:
            check(name.endswith("_arm64.deb"), "Expected ARM64 PostgreSQL runtime packages")
        else:
            check(name in ("reference-app", "rf-transport"), "Unexpected release file")
        original = source / name
        check(original.is_file() and not original.is_symlink() and name not in entries,
              "Missing, duplicate or linked release file")
        destination = target / name
        shutil.copyfile(original, destination)
        check(digest(destination) == expected, f"Release digest mismatch for {name}")
        if not packages:
            with destination.open("rb") as binary:
                header = binary.read(20)
            check(header[:6] == b"\x7fELF\x02\x01" and header[18:20] == b"\xb7\x00",
                  "Expected a little-endian Linux ARM64 executable")
        destination.chmod(0o644 if packages else 0o755)
        entries[name] = expected
    if packages:
        check(all(any(key.startswith(prefix) for key in entries)
                  for prefix in ("postgresql-15_", "postgresql-client-15_")),
              "Supply the Debian PostgreSQL 15 server and client")
    else:
        check(set(entries) == {"reference-app", "rf-transport"}, "Incomplete release")
    manifest = target / "SHA256SUMS"
    manifest.write_text("".join(f"{sha}  {name}\n" for name, sha in entries.items()), encoding="ascii")
    manifest.chmod(0o644)
    return entries


def volume(directory, path, label, mib):
    check(not path.exists(), "Refusing to replace a disk")
    subprocess.run([tool("mke2fs"), "-q", "-F", "-t", "ext4", "-L", label,
                    "-d", directory, path, f"{mib}M"], check=True, timeout=900)
    path.chmod(0o600)


def base_disk(state, base):
    """Only mutate a newly created image. Never mount a host directory in QEMU."""
    for path in ("usr/bin/bash", "usr/bin/python3", "usr/local/bin", "dev", "etc/passwd"):
        check((base / path).exists(), "Supply a clean, unpacked Debian 12 ARM64 root tree")
    check(not (base / "usr/local/bin/rf-guest-init").exists(), "Supply a fresh guest tree")
    with TemporaryDirectory(dir=state) as tmp:
        disk = Path(tmp) / "os.ext4"
        volume(base, disk, "rf-vm-stage", 3072)
        shutil.copyfile(HERE / "rf-guest-init", Path(tmp) / "init")
        (Path(tmp) / "marker").write_text("RustForge private staging VM\n", encoding="ascii")
        operations = [f"mkdir /{name}" for name in ("sys", "proc", "run", "scratch", "stage", "tmp")
                      if not (base / name).exists()]
        operations += ["set_inode_field /tmp mode 041777", "write init /usr/local/bin/rf-guest-init",
                       "set_inode_field /usr/local/bin/rf-guest-init mode 0100755",
                       "write marker /rustforge-staging-image"]
        subprocess.run([tool("debugfs"), "-w", "-f", "-", disk], cwd=tmp,
                       input=("\n".join(operations) + "\n").encode("ascii"),
                       check=True, timeout=60, stdout=subprocess.DEVNULL)
        for remote, local in (("usr/local/bin/rf-guest-init", "init"),
                              ("rustforge-staging-image", "marker")):
            installed = subprocess.check_output([tool("debugfs"), "-R", f"cat /{remote}", disk])
            check(installed == (Path(tmp) / local).read_bytes(), "Guest init installation failed")
        disk.rename(state / "os.ext4")


def payload(state, binaries, packages, *, helpers=HERE):
    release = state / ("release-" + secrets.token_hex(8))
    release.mkdir(mode=0o700)
    with TemporaryDirectory(dir=state) as tmp:
        source = Path(tmp) / "source"
        source.mkdir()
        source.chmod(0o755)
        artifacts = files(binaries, source)
        package_dir = source / "postgres-packages"
        package_dir.mkdir()
        package_dir.chmod(0o755)
        package_files = files(packages, package_dir, packages=True)
        for name in ("guest.py", "start.sh"):
            shutil.copyfile(helpers / name, source / name)
            (source / name).chmod(0o644)
        # CA signing material is never on either guest disk.
        signing = Path(tmp) / "signing"
        signing.mkdir(mode=0o700)
        issue_certificates(signing)
        for name in ("app.pem", "app.key", "smtp.pem", "smtp.key", "ca.pem"):
            shutil.copyfile(signing / name, source / name)
            (source / name).chmod(0o600 if name.endswith(".key") else 0o644)
        shutil.copyfile(signing / "ca.pem", release / "ca.pem")
        size = sum(path.stat().st_size for path in source.rglob("*") if path.is_file())
        volume(source, release / "payload.ext4", "rf-vm-inputs", 96 + size * 2 // 1048576)
    save_json(release / "release.json", {"binaries": artifacts,
                                         "packages": package_files,
                                         "ca": digest(release / "ca.pem"),
                                         "image": digest(release / "payload.ext4")})
    return release.name


def selection(state, name):
    check(isinstance(name, str) and re.fullmatch("release-[0-9a-f]{16}", name),
          "Invalid release name")
    selected = state / name
    check(selected.is_dir() and not selected.is_symlink(), "Missing release directory")
    return selected


def install(state, args, current):
    check(args.binaries and args.packages, "Supply a release manifest and Debian package manifest")
    if current is None:
        for param in (args.qemu, args.kernel):
            check(param and param.is_file(), "Supply a local QEMU executable and guest kernel")
        check(args.rootfs or (state / "os.ext4").is_file(), "Supply a Debian ARM64 guest root")
        check(sys.platform in ("linux", "darwin"), "The VM host must be Linux or macOS")
        current = {"qemu": str(args.qemu.resolve(strict=True)),
                   "kernel": str(args.kernel.resolve(strict=True)),
                   "firmware": str(args.firmware.resolve(strict=True)) if args.firmware else None,
                   "port": args.port, "backend": args.backend}
    else:
        check(not any([args.qemu, args.kernel, args.firmware, args.rootfs]),
              "Releases use the original VM settings and disk")
    check(current["port"] != current["backend"] and
          all(1024 <= current[k] <= 65535 for k in ("port", "backend")),
          "Select distinct unprivileged loopback ports")
    name = payload(state, args.binaries, args.packages)
    if args.rootfs:
        check(not (state / "os.ext4").exists(), "Refusing to overwrite a guest disk")
        base_disk(state, args.rootfs.resolve(strict=True))
    current.update(previous=current.get("release"), release=name)
    save_json(state / "config.json", current)
    print("Installed", name, "on the stopped VM")
