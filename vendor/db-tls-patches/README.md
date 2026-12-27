# Database TLS patches

RustForge uses the released SQLx 0.9.1, Tiberius 0.13.0 and MongoDB Rust
driver 3.11.0 sources with local patches. Each directory retains the crate's published
source and Cargo manifest, the recorded upstream revision in
`.cargo_vcs_info.json`, and its license notices. The nested registry
`Cargo.lock` files are omitted because RustForge resolves the dependencies
in its own workspace lock. The verifier excludes the upstream `.envrc`
development hook to avoid shipping shell commands and test credentials.
The packaging step removes the bundled Tiberius test keys. For SQLx it
generates the loopback test identity in memory and updates client key
examples to read from protected runtime files. The rebuild and the verifier
use the same transformations on the pinned source. Run
`python3 scripts/check-db-tls-vendor.py` to check every shipped file.

The Tiberius patch aligns strict LOGIN7 and LOGINACK handling with TDS 8.
See the [SQL Server checks](../../docs/LARAVEL_13_DATA.md) for the tested scope.
The MongoDB archive declares Apache 2.0 and
ships a README notice. A copy of the standard Apache 2.0 license accompanies
that crate here.

The patches use AWS-LC's Rustls provider with only the `MLKEM768` named
group and TLS 1.3. Rustls verifies the server's certificate chain and
hostname. SQLx accepts its existing mode names and applies verification to
every TLS connection. The PostgreSQL and MySQL protocol upgrade paths
require TLS before sending authentication data, except when explicitly
disabled for loopback or a local socket. MongoDB enables TLS by default on
all seeds and discovered members. It permits `tls=false` only with a
single local seed, fixes the topology to that seed, and rejects unsafe
certificate settings. The patches reuse each driver's protocol framing,
pooling, trust stores, and client-certificate support.

Application roots resolving `rf-orm` must point Cargo to these four patch
directories. See [the ORM guide](../../crates/rf-orm/README.md) for examples.
Cargo resolves all compatible users of the four upstream package names
through the same replacements, including SeaORM and direct SQLx consumers.
The RustForge policy markers make incomplete patch configuration a compile
error for `rf-orm`. A Cargo project that independently uses unpatched
databases does not inherit this transport policy.

## Verify and update

From the RustForge workspace, run the following with Python 3.11+, Git, and
the exact original registry archives available in the Cargo cache.

```bash
python3 scripts/check-db-tls-vendor.py
```

The script checks each archive against the pre-patch registry checksum,
applies the reviewed patch in a temporary directory, and compares every
vendored file by SHA-256. Use `--cargo-home PATH` for a non-default cache.
Use `--rebuild NEW_DIRECTORY` to reconstruct a separate copy for review.

When upgrading drivers, capture original checksums from the registry
`Cargo.lock` entries before applying replacement paths. Re-review transport
selection, certificate checks, protocol upgrades, and plaintext handling
against the new source. Refresh the corresponding patches and checksum
pins, then run the vendor verifier, the ORM tests, and the PostgreSQL
positive and negative TLS probes in the ORM guide. Verify the resolved
versions in consumer Cargo roots too.
