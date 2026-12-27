# Isolated Linux staging

Run the release API, a PostgreSQL 15 cluster and a test mail sink in one
Debian 12 ARM64 guest. The host can be macOS or Linux. The VM does not need
a Docker daemon. The alternative [Compose setup](LINUX_STAGING.md) runs
nginx, PostgreSQL 18 and Mailpit in separate containers.

## Operate an installed guest

From the checkout that owns the state, run the following commands.

```sh
cargo staging-vm up
cargo staging-vm status
cargo staging-vm posts
cargo staging-vm tls-test
cargo staging-vm test
cargo staging-vm drill
cargo staging-vm load --profile mixed --requests 2400 --clients 12 --max-p95-ms 500
cargo staging-vm down
```

`up` starts the selected release in the background and checks readiness.
`status` checks the guest console, database and the actual HTTPS endpoint.
Use `posts` for a read-only API check. `test` creates two synthetic accounts,
checks the authenticated API, denies cross-account access and checks for one
mail delivery per account. `drill` additionally restarts the app, stops the
guest database and verifies that signup reports temporary unavailability.
It repeats registration after recovery and checks duplicate handling.
These operations write persistent test records. Never supply real user data.

The mixed load profile checks posts, account details, content, uploads, access
denials and revoked sessions over persistent HTTPS connections. It fails on an
unexpected status or body or when p95 exceeds the specified millisecond limit.
Measurements include local QEMU networking. They do not size a production host.

`down` requests a database shutdown, disk sync and guest power-off. It
retains the disk, the selected release and the previous release. Start it
again after restarting the host. No login item or launch agent is installed.
A full guest shutdown briefly interrupts service.

## Transport and local state

The default address is `https://127.0.0.1:28443`. The second loopback port
`28444` is QEMU's private listener. A [local forwarder](../scripts/staging-vm/ingress.py)
passes encrypted bytes unchanged and controls the rate at which connections
reach QEMU. The guest has no default route. QEMU restricts its user network.
The guest firewall boundary depends on those QEMU settings. Never expose
either listener or forward it onto a public interface.

Run `cargo staging-vm tls-test` for an independent OpenSSL probe of the
negotiated group, signature, certificate and two rejected peers.
The Rust client verifies the local certificate and requires TLS 1.3 with
pure ML-KEM-768. The certificate chain uses ML-DSA-65 signatures. Hybrid
and classical key exchanges cannot complete a handshake here. A standard
browser may be incompatible. Use `cargo staging-vm posts` instead of disabling
certificate checks. `RF_TRANSPORT_BIN` can select a trusted, prebuilt host
`rf-transport`. Without it, the client is built from the workspace.

PostgreSQL accepts only Unix socket connections using peer authentication.
The application, PostgreSQL and the mail service run under different
unprivileged guest accounts. The application requires authenticated
STARTTLS to the loopback SMTP relay. The relay's guest-local sink records
recipient digests for delivery checks and discards message contents.
It cannot deliver email to the internet.

The host stores the data disk, local logs, private release volumes, CA
certificates and operation locks beneath `.rustforge/linux-vm`, excluded
from Git and Docker contexts. Keep this directory private. Never include
it in an application release or share the guest disk. The manager only
starts a trusted local QEMU executable configured at installation.
Inspect `supervisor.log` and `serial.log` there if startup fails. A stale
`vm.pid` blocks a new start. Verify the previous VM really stopped before
recovering the disk. Do not signal a PID read from an old file.

## Install from trusted inputs

The manager does not download or trust an image based on a filename.
Verify upstream signatures and the source of your inputs first. Provide

- Python 3.11 or later, Rust with Cargo, QEMU for ARM64 with user-mode
  networking, e2fsprogs and OpenSSL 3.5 or later with ML-DSA support.
- An ARM64 Linux kernel with built-in virtio MMIO block and network drivers,
  ext4 and devtmpfs. The manager boots this kernel directly without an initrd.
- An unpacked Debian 12 ARM64 root tree with Bash, coreutils, util-linux,
  libpq runtime dependencies, Python 3, OpenSSL, dpkg, a C.UTF-8 locale and
  the standard daemon, www-data and nobody accounts. Use a clean tree with
  no personal files, databases, private keys, mounted devices or host secrets.
- A folder of Debian ARM64 packages containing PostgreSQL 15 server and
  client and their missing shared libraries. The tested Bookworm fixture
  includes libllvm14 and libz3-4. Supply an authenticated `SHA256SUMS` file
  with one line per `_arm64.deb`, a lowercase SHA-256 digest, two spaces and
  the basename. The program checks each copied package against this file.
- A folder containing compatible Linux ARM64 `reference-app` and `rf-transport`
  release executables and their `SHA256SUMS` in the same format. Build on
  Linux ARM64 with `cargo build --locked --release -p reference-app -p rf-transport`.
  Place only these two binaries in the folder before generating the manifest.

```sh
(cd "$BINARIES" && shasum -a 256 reference-app rf-transport > SHA256SUMS)
cargo staging-vm install --qemu "$QEMU" --kernel "$KERNEL" --firmware "$FIRMWARE" \
    --rootfs "$DEBIAN_ROOT" --packages "$PG_PACKAGES" --binaries "$BINARIES"
cargo staging-vm up
cargo staging-vm drill
```

Omit `--firmware` when QEMU finds its own data files. Use `--port` and
`--backend` during the first install to select distinct unprivileged
loopback ports. The guest receives a new ext4 root disk and a read-only
release disk. Host folders and the CA signing key are never shared.
The guest init scripts check the kernel and guest markers. Never run them
on the host. The host manager selects HVF on Apple Silicon, KVM on a
compatible Linux ARM64 host and emulation elsewhere. Native Windows runs
are covered by a separate [workflow](../.github/workflows/windows.yml).

## Upgrade, rotate certificates and roll back

Use only releases with mutually compatible schemas, upload formats and
PostgreSQL data directories. The commands keep the existing data disk.
They do not revert migrations. Obtain and test an independent backup before
running any incompatible change. This local rehearsal is for synthetic data.

```sh
cargo staging-vm upgrade --packages "$PG_PACKAGES" --binaries "$NEXT_BINARIES"
cargo staging-vm status
cargo staging-vm rollback
cargo staging-vm status
```

`upgrade` prepares the next release while the current one is serving. It
creates fresh 30-day leaf certificates, checks the existing API, writes test
data, cleanly stops the VM, switches the release selection, boots and checks
old data, revoked tokens, new logins, uploads and mail. A failed validation
triggers a switch back to the prior selection and a check of the original
test data. If VM ownership cannot be established, the manager refuses another
start. A running `rollback` performs these checks in the opposite direction.
A stopped `rollback` only changes the selection. A second successful rollback
switches back to the other release.

To renew certificates, run `upgrade` with the same trusted binaries and
package inputs before expiry. With an expired certificate, stop the guest
and run `install` with just `--binaries` and `--packages`, then `up` and
`drill`. This offline replacement cannot verify the old HTTPS deployment.
`switch.json`, `test.json`, `drill.json` and `load.json` contain results from
the last successful invocation of each operation. Check the recorded release
identifier before using them as evidence.

Run `python3 -B scripts/test-staging-vm.py` to check the host controls, failed
switch handling, manifest validation and local byte forwarding. For a live
application check use `cargo staging-vm drill`.
