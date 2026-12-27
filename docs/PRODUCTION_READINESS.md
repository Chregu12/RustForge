# Production readiness of the JSON API

**27 December 2026 · RustForge 1.0.0-rc.3**

Hold public launch until the intended release commit passes the platform
checks and a rehearsal with the deployment's actual configuration. The
[release verification record](RELEASE_VERIFICATION.md) identifies earlier
snapshots, test counts and gaps. The [reference API](../examples/reference-app/README.md)
is the deployment example. The [blog](../examples/blog-slice/src/main.rs)
is a smaller example that uses an in-memory database.

## Reference application profiles

The reference application's default build includes SQLite, PostgreSQL and
local file storage. Its `s3` feature forwards to the `rf/s3` compatibility
alias for the S3 driver. In production, the reference application requires a
configured PostgreSQL database regardless of the selected build profile.

| Profile | Build from the workspace root |
| --- | --- |
| PostgreSQL and local files | `cargo build --release --locked -p reference-app --no-default-features` |
| SQLite and PostgreSQL with local files | `cargo build --release --locked -p reference-app` |
| PostgreSQL and S3 | `cargo build --release --locked -p reference-app --no-default-features --features s3` |
| SQLite, PostgreSQL and S3 | `cargo build --release --locked -p reference-app --features s3` |

The PostgreSQL-only profiles exclude SQLite. All five tested configurations,
including the default and explicit SQLite selections, exclude Chrono,
MySQL and the template engine from the reference application.

## Dependency review

The [profile checker](../scripts/check-reference-dependencies.py) verifies
driver selection and matches the lockfile against the advisory database.
Its checks passed on the integration build for Linux x86-64, Linux ARM64
and Windows MSVC x64. The [workspace audit](RELEASE_VERIFICATION.md#dependency-review)
also covers optional packages and development tools.

The workspace requires Rust 1.96 and uses SeaORM 2.0.4 and SQLx 0.9.1.
The native SQLite facade uses rusqlite 0.43.0. Cargo resolves
`libsqlite3-sys` 0.40.0 for the bundled SQLite build. The [container build](../Dockerfile)
pins its SQLite source separately. Review the applicable SQLite advisory
and verify the runtime source ID for each artifact. The database vendor
check verifies the pinned archives and patches, including the strict SQL
transport changes.

```sh
cargo audit
cargo deny --locked check
cargo tree --locked -p reference-app -e normal,build --target aarch64-unknown-linux-gnu
cargo tree --locked -p reference-app --no-default-features --features s3 -e normal,build --target x86_64-unknown-linux-gnu
cargo tree --locked --workspace --all-features -i chrono
python3 scripts/check-db-tls-vendor.py
python3 scripts/check-reference-dependencies.py --target x86_64-unknown-linux-gnu \
  --target aarch64-unknown-linux-gnu --target x86_64-pc-windows-msvc
```

### Timestamps in application and database models

The facade and authentication helpers use Jiff. SQLx, SeaORM models and
GraphQL use types from the `time` crate. See the [timestamp guide](wiki/Laravel-Syntax.md#timestamps-in-application-and-database-models)
for concrete mappings. Verify time zones, offset conversions and existing
column types on a restored copy before changing a production schema.

## Local verification

| Area | Observed scope |
| --- | --- |
| Linux ARM64 | An isolated Debian 12 run passed 5,800 workspace tests and recorded 675 ignored cases. Separate checks exercised PostgreSQL, Redis, authenticated SMTP, SFTP and generated applications. |
| Linux x86-64 | An emulated Debian 13 guest exercised optimized Forge and reference binaries with SQLite and PostgreSQL 17.12, including queue execution, restart and SIGTERM. The PostgreSQL test used guest-local unencrypted loopback. A separate HTTPS test verified pure ML-KEM-768, ML-DSA-65 and CA rejection. |
| Linux containers | [x86-64](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307257851) and [ARM64](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307258205) passed the reference API and PostgreSQL Compose rehearsal on `24413bf9`, including encrypted recovery and pure ML-KEM transport for ingress, API, PostgreSQL and SMTP. |
| Linux staging | [The private VM](LINUX_VM_STAGING.md) preserved accounts, token revocations and uploads through a release switch, rollback and encrypted recovery into a second VM. The [artifact digests and measurements](RELEASE_VERIFICATION.md#release-candidate-status-27-december) identify the tested build. [Docker staging](LINUX_STAGING.md) used TLS 1.3 with pure ML-KEM-768 for the API, SMTP and PostgreSQL 18. Six table digests matched after PostgreSQL WAL recovery following a host resource incident. |
| Native database fixtures | [The data guide](LARAVEL_13_DATA.md) records socket-only tests against MySQL Community 8.4.13, MariaDB 11.8.10 and PostgreSQL 16 with pgvector 0.8.1. The local SQL Server peer checks TDS 8 login, parameter binding and transaction messages. A compatible SQL Server engine is still required for engine verification. |
| Windows | GNU/LLVM cross-checks and Wine smoke tests exercised portable binaries. Check the [Windows MSVC results](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml) on the intended revision, including native console shutdown, SQLite and PostgreSQL. |

### Local concurrency sample

A private VM run recorded a p95 of 10.12 ms for 2,400 mixed requests from
12 clients. Treat that measurement as a regression result from the stated
fixture. Establish capacity and tail latency on staging hardware with the
intended concurrency and service configuration.

Run the production and end-to-end gates on the exact revision you plan
to deploy. The E2E runner provisions its own test data. PostgreSQL requires
local server tools, SMTP requires OpenSSL, and Compose requires Docker and
the pinned base images. See the [reproduction steps](RELEASE_VERIFICATION.md#reproduce-the-checks).

```sh
cargo fetch --locked
cargo production-check --list
cargo production-check
cargo e2e-check --list --postgres --smtp --compose
cargo e2e-check --postgres --smtp --compose
```

## Before approving a deployment

- **Artifacts and platform.** Freeze the commit and image digest. Run the
  required native jobs and record the checks, failures and intentionally
  excluded features.
- **TLS and secrets.** Follow the [reference Compose instructions](../examples/reference-app/README.md#container-deployment)
  and [staging runbook](LINUX_STAGING.md). Verify certificate names, CA
  distribution and rotation. The verified network listeners require
  TLS 1.3 with pure ML-KEM-768. Give application, database and backup
  processes only the credentials and volume access they need.
- **Recovery.** Back up database records and uploaded objects together.
  Restore both into separate locations. Test readiness during an outage,
  liveness, recovery, token revocation and queue retries before opening
  traffic. Verify compatibility with the previous artifact before rollback.
- **Provider and capacity checks.** Exercise the actual storage, mail and
  other configured services with isolated accounts. Verify permissions,
  idempotent retries, saturation and alert thresholds at representative load.

See the [release checklist](RELEASING.md), [package maturity](TIERS.md)
and the [Laravel 13 coverage matrix](LARAVEL_13_PARITY.md).
