# RustForge — Release Engineering Guide

> **Monorepo policy:** RustForge is NOT published to crates.io. All releases are
> git tags on the `main` branch. Downstreams consume the framework as a git or
> path dependency (see [Downstream consumption](#downstream-consumption) below).

---

## Table of contents

1. [SemVer policy](#semver-policy)
2. [Stable supported surface](#stable-supported-surface)
3. [Experimental surface (not covered by 1.0 guarantee)](#experimental-surface)
4. [MSRV policy](#msrv-policy)
5. [Deprecation policy](#deprecation-policy)
6. [Downstream consumption](#downstream-consumption)
7. [Release procedure](#release-procedure)
8. [Security](#security)

---

## SemVer policy

RustForge follows [Semantic Versioning 2.0.0](https://semver.org/).

| Change kind | Version bump |
|---|---|
| Breaking change to a **Stable** public API | MAJOR (1.x → 2.0.0) |
| New backward-compatible feature on Stable surface | MINOR (1.0.x → 1.1.0) |
| Bug fix, docs, internal refactor (no API change) | PATCH (1.0.0 → 1.0.1) |
| Experimental crate (any change) | No semver guarantee — may break at any patch |

Pre-release identifiers (`-rc.N`, `-beta.N`, `-alpha.N`) signal that the API
may still change before the final release. Downstreams that need stability
should pin to a final tag, not an `-rc` tag.

**The 1.0 guarantee covers only the Stable surface listed below.** Internal
crates, experimental crates, and example crates carry no compatibility promise.

---

## Stable supported surface

The [package roster](TIERS.md) lists the 34 stable crates. The
[core API](STABLE_CORE.md) covers callable handlers, implicit and explicit
awaits, validation, models and service facades. After 1.0, incompatible
changes to that surface require a major release. Before each release, check
the [verification report](PRODUCTION_READINESS.md) for runtime coverage and
known limitations of each deployment profile.

## Experimental surface

Beta, experimental and stub packages fall outside that contract. Read
the maturity tag in each manifest and the corresponding entry in
[TIERS.md](TIERS.md) before adding a dependency. A workspace build also
compiles tools and examples that an application may never link. Use
`cargo tree --locked -p reference-app --edges normal,build` with the intended
feature flags to review a specific binary's dependencies.

---

## MSRV policy

### Declared MSRV

Use **Rust 1.94.1 or newer**. The workspace declares this minimum in
[Cargo.toml](../Cargo.toml). The database layer uses SeaORM 2 and SQLx 0.9
even when SQLite is disabled. Both require at least Rust 1.94.0. The locked
AWS SDKs require 1.94.1. Keep one supported baseline for both driver sets.

### Tested toolchains

Use the **Rust 1.96.0** version pinned in [rust-toolchain.toml](../rust-toolchain.toml)
for workspace development and the Clippy gate. The [MSRV job](../.github/workflows/ci.yml)
explicitly overrides the workspace pin. To reproduce the checks, run the following
from the repository root.

```sh
rustup toolchain install 1.94.1 --profile minimal
cargo +1.94.1 check --locked -p rf -p reference-app --no-default-features
cargo +1.94.1 check --locked -p rf-core -p rf-web -p rf-validation \
  -p rf-macros -p rf-routing -p rf-storage -p rf -p rustforge \
  -p reference-app -p rf-swagger --features rf/sqs-queue,rf/s3-sigv4a
```

Test additional drivers and optional extensions with the deployment toolchain.

### MSRV bump policy

Bumping the MSRV is treated as a **MINOR** version bump (not MAJOR) in 1.x,
following common Rust ecosystem practice. An MSRV bump must be documented in
the CHANGELOG and announced in the release notes with at least one release
cycle of notice. The updated `rust-version` field is the authoritative source
of truth; prose documentation here is kept in sync.

---

## Deprecation policy

### How an API gets deprecated

1. **Mark** — Add `#[deprecated(since = "X.Y.Z", note = "Use Foo instead")]`
   to the item in the source. The deprecation message must name the
   replacement or explain why the API is being removed.

2. **Changelog** — Add an entry under `### Deprecated` in the CHANGELOG for
   the same version that introduces the annotation.

3. **Grace period** — A deprecated item must survive at least **one MINOR
   release** (e.g. deprecated in 1.1.0, removable no earlier than 1.2.0).
   For high-impact items that appear in many downstream applications, the
   grace period should be at least **two MINOR releases**.

4. **Remove** — The item is removed in a subsequent release. In 1.x this
   requires a MAJOR bump (2.0.0). In 0.x, a MINOR bump is sufficient.

### Experimental crates

Experimental crates carry no deprecation guarantee. Items may be removed
without the grace period above. Consumers of experimental crates must pin to
an exact git revision and test upgrades themselves.

---

## Downstream consumption

Because RustForge is **not published to crates.io**, downstreams consume it
via git or path dependencies.

### Path dependency for this checkout

The new server and controller examples use local changes. Point Cargo at
the checkout containing those changes. For a sibling directory named
`RustForge`, use the following entry.

```toml
[dependencies]
rf = { path = "../RustForge/crates/rf" }
```

The [minimal generator](../crates/forge-cli/src/commands/new.rs) computes
the path for you. A build that uses this path needs the framework source
at build time. Commit the consuming application's lockfile.

### Git dependencies

For a published revision, select a tested tag or full commit and use the same
revision for each RF dependency. The following example targets the older
release candidate. It predates the APIs in the current README.

```toml
[dependencies]
rf = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.2" }
```

### Version scheme

The [workspace](../Cargo.toml) targets `1.0.0-rc.3`. Packages that declare
`version.workspace = true` inherit this number. Check independent package
versions in their manifests, including the [alternate umbrella](../crates/rustforge/Cargo.toml)
and [Forge CLI](../crates/forge-cli/Cargo.toml). A Git tag identifies the
whole checkout.

---

## Release procedure

Before tagging a candidate, repeat the [dependency review](PRODUCTION_READINESS.md#dependency-review)
on the exact lockfile. Run the following commands independently with
`cargo-audit`, `cargo-deny`, Node.js 20+, PostgreSQL server tools and a Docker engine with BuildKit.

```sh
cargo audit
cargo deny --locked check
python3 scripts/check-reference-dependencies.py --target x86_64-unknown-linux-gnu --target aarch64-unknown-linux-gnu
python3 scripts/check-guide-examples.py --http --postgres-bin "$(pg_config --bindir)"
bash scripts/reference-container-smoke.sh
bash scripts/reference-container-smoke.sh --postgres
```

The profile check examines the four [driver combinations](../examples/reference-app/README.md#build-profiles)
without project exclusions. It fails on unexpected driver selection and on
vulnerability, unsoundness, maintenance or yanked-version findings in any profile.
Review all warnings and the workspace checks separately. Repeat the
[service tests](GETTING_STARTED.md#isolated-postgresql-and-redis) and the
[deployment checks](PRODUCTION_READINESS.md#before-approving-a-deployment)
for the selected build.

Release RustForge as a Git tag using the following steps.

1. **Update CHANGELOG.md** — Add a `## [X.Y.Z] - YYYY-MM-DD` section at the
   top of the file. Follow the Keep-a-Changelog format.

2. **Update workspace version** — Edit `version = "..."` in
   `[workspace.package]` (root `Cargo.toml`). Review separately versioned packages and
   update those included in the release.

3. **Run the workspace gate** — The tree must be 0-warning clean:
   ```sh
   RUSTFLAGS="-Dwarnings" cargo check --locked --workspace
   RUSTFLAGS="-Dwarnings" cargo check --locked --workspace --all-features --lib --tests
   ```

4. **Run the full test suite** locally:
   ```sh
   cargo test --locked --workspace
   ```

5. **Commit** with message `release: vX.Y.Z` followed by the standard trailer.

6. **Tag** the release commit:
   ```sh
   git tag -a vX.Y.Z -m "RustForge vX.Y.Z"
   ```

7. **Push** the commit and tag:
   ```sh
   git push origin main
   git push origin vX.Y.Z
   ```

8. **Create a GitHub Release** from the tag, pasting the CHANGELOG section as
   the release notes.

---

## Security

Security vulnerabilities must be reported privately before public disclosure.
See [SECURITY.md](../SECURITY.md) for the full threat model, security-relevant
defaults, responsible disclosure process, and the official reporting contact.

### Encrypted release artifacts

Use [rf_artifact.py](../scripts/rf_artifact.py) after a build to protect a
binary or a source archive during storage and transfer. This optional step
leaves the checkout, Git history and build output unchanged. Only distribute
the resulting `.rfa` file. Anyone with access to the deployment host may be
able to read the restored binary.

On both hosts, use Python 3.12 on Linux and a local filesystem with hard links.
From the repository root, install the dependency into a virtual environment.

```sh
python3 -m venv "$HOME/.rf-artifact-env"
. "$HOME/.rf-artifact-env/bin/activate"
python -m pip install -r scripts/requirements-artifact.txt
python scripts/test_rf_artifact.py
```

Generate each pair once on its own host. Keep the unencrypted `private.pem`
files outside the repository in protected storage (mode 0600). Back up the
recipient key securely. Losing it makes existing packages unrecoverable.

```sh
# Deployment host
python scripts/rf_artifact.py keygen recipient "$HOME/.rf-recipient"

# Release host
python scripts/rf_artifact.py keygen signer "$HOME/.rf-signer"
```

Exchange only the two public keys over an authenticated channel. Save
`.rf-recipient/public.pem` as `$HOME/recipient.pem` on the release host and
`.rf-signer/public.pem` as `$HOME/signer.pem` on the deployment host.
Pin the trusted signer independently of the package.

```sh
# Release host
cargo build --locked --release -p reference-app --no-default-features
python scripts/rf_artifact.py seal target/release/reference-app reference-app.rfa \
  --recipient-key "$HOME/recipient.pem" --signing-key "$HOME/.rf-signer/private.pem"

# Deployment host, after transferring reference-app.rfa
python scripts/rf_artifact.py unseal reference-app.rfa ./reference-app \
  --verification-key "$HOME/signer.pem" --decryption-key "$HOME/.rf-recipient/private.pem" &&
  chmod 700 ./reference-app
```

Choose a new output path for every operation. The tool processes up to
256 MiB in memory and never runs the output. For source code, use
`git archive -o source.tar.gz HEAD` and substitute the archive for the binary.
Skip chmod for archives. Protect the plaintext copies separately.

Format v1 signs the entire header and AES-256-GCM ciphertext (including the
16-byte tag) with ML-DSA-87. The authenticated header contains the ASCII
prefix `RustForge-artifact`, version byte 1, a fresh ML-KEM-1024 encapsulation
and a random 12-byte nonce. HKDF-SHA256 derives the AES key from the shared
secret using the prefix and version as context. Unsealing verifies the
signature before decapsulation and checks the tag before writing any output.
Track release versions separately to prevent replay of earlier valid packages.
