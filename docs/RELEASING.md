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

The supported workspace toolchain is **Rust 1.96.0**, pinned in
`rust-toolchain.toml`. The release lockfile and current database, mail, and
storage dependencies determine this baseline. The `msrv` CI job checks both
facades and the reference application on Rust 1.96.0 with `--locked`.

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

Use a local checkout or a pinned Git revision. RustForge distributes this
candidate through GitHub.

### Path dependency for this checkout

[Forge](../crates/forge-cli/README.md) writes the dependencies and database
driver patches for new applications. For a sibling project, copy the
[manifest example](BUILD_AN_API.md#create-an-application) to the consuming
workspace root and adjust the relative paths. Keep the checkout and its
`vendor/` directory available at build time.

### Git dependencies

Select a published [release](https://github.com/Chregu12/RustForge/releases).
The manifest below targets the `v1.0.0-rc.3` tag. Before the tag is available,
replace each `tag` with `rev` and set its value to the same full commit hash.
Cargo applies patches at the root of the consuming workspace. Include all
five entries there to keep database transports on the same revision as `rf`.

```toml
[dependencies]
rf = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3", default-features = false, features = ["sqlite"] }

[patch.crates-io]
sqlx-core = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3" }
sqlx-postgres = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3" }
sqlx-mysql = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3" }
mongodb = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3" }
tiberius = { git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.3" }
```

For a new project, start with a copy of the release lockfile. Run
`cargo check`, review the resolved sources with `cargo tree`, and commit
the application's `Cargo.lock`. Use `cargo build --locked` in CI. Cargo
can report unused patches for drivers disabled in your feature set.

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
`cargo-audit`, `cargo-deny`, Node.js 20+, PostgreSQL server tools, Python 3.11+,
`jq`, a Docker engine with BuildKit and Compose v2, and the OpenSSL CLI
required by the [Linux staging guide](LINUX_STAGING.md#prepare-the-host).

```sh
cargo audit
cargo deny --locked check
python3 scripts/check-reference-dependencies.py --target x86_64-unknown-linux-gnu --target aarch64-unknown-linux-gnu
python3 scripts/check-guide-examples.py --http --postgres-bin "$(pg_config --bindir)"
cargo e2e-check --postgres --compose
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
