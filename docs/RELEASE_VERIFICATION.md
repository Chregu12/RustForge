# RustForge release verification

**RustForge 1.0.0-rc.3 is a release candidate.** Before opening public
traffic, verify the selected revision on the target operating system and
rehearse the deployment with the actual ingress, credentials and providers.
Check the [release notes](https://github.com/Chregu12/RustForge/releases),
[platform checks](https://github.com/Chregu12/RustForge/actions) and
[Laravel 13 coverage matrix](LARAVEL_13_PARITY.md) for scope and gaps.

## Release candidate status, 27 December

At `24413bf9`, GitHub Actions passed the PostgreSQL deployment tests on
[Linux x86-64](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307257851)
and [Linux ARM64](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307258205).
Both runs replaced the application and database containers, restored a
backup, verified rows and upload contents, and tested graceful shutdown.
Both runs rotated certificates and verified the ingress, API, PostgreSQL
and SMTP endpoints with ML-KEM-768 and ML-DSA-65. The negative probes
rejected X25519 and X25519MLKEM768.
The [generated Forge application](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307257863)
also passed its Compose test.

On that revision the [default workspace suite](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307257918)
reported 5,914 passed and 588 ignored. The [MySQL job](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307258037)
reported MLKEM768 for the live connection. The [backend run](https://github.com/Chregu12/RustForge/actions/runs/52165235236/job/161307257830)
then exposed a missing SQLite feature in the isolated Breeze browser fixture.
The [fixture](../extensions/rf-breeze/tests/generated_browser.rs) now selects
the driver explicitly. Local Chrome tests passed for both the basic and Vite
starters, including login, restart and logout.

The integrated reference application passed the following checks on macOS
ARM64 with Rust 1.96. These results cover the integration checkout.

| Scenario | Result |
| --- | --- |
| [Private files](../scripts/reference-app-smoke.py) | Legacy ownership, rollback writes, unpublished rows and cross-account reads checked. A 2 MiB file round-tripped byte for byte. One more byte returned HTTP 413. |
| [Outage and recovery](../scripts/reference-app-recovery.py) | PostgreSQL 16 stopped and restarted under the same API process. Three users retained their data. Readiness failed during the outage and revoked tokens stayed invalid. |
| [Replicas](../scripts/reference-app-replicas.py) | SQLite and PostgreSQL each passed concurrent startup, a killed publisher, worker retry, Redis outage and replay into a restored file mailbox. |
| [S3-compatible storage](../scripts/reference-app-storage.py) | Two instances with SQLite, then PostgreSQL 16, shared a private SeaweedFS 4.57 bucket. Reads and writes recovered after the storage service restarted. An interrupted upload remained private. |
| [SMTP](../scripts/reference-app-smtp.py) | The client rejected an untrusted relay. A worker killed before the SMTP acknowledgement redelivered after its lease expired. SMTP delivery can occur more than once. |
| [TLS](../scripts/reference-app-e2e.py) | Implicit TLS and required STARTTLS delivered mail. Unknown roots, mismatched identities and a relay omitting STARTTLS failed closed. |
| [Database backup](../scripts/staging_backup.py) | A PostgreSQL 16 dump and restore preserved all seven table digests. The legacy six-table inventory passed. A missing private upload with the wrong owner failed verification. |
| [Staging checks](../scripts/test-staging.py) | 24 Compose tests and 14 [VM tests](../scripts/test-staging-vm.py) passed. They exercise the control scripts separately from a live deployment. |

An optimized [Debian 12 ARM64 deployment](LINUX_VM_STAGING.md) built from
`24413bf9` ran in a private VM with PostgreSQL 15 over a local socket. The test switched releases,
rolled back and upgraded again. Accounts, posts, private uploads and session
revocations survived. The database outage and restart drill passed. A second
VM restored the encrypted backup and repeated the access and mail checks.
The HTTPS probe negotiated TLS 1.3, ML-KEM-768 and ML-DSA-65. It rejected
both X25519MLKEM768 and X25519. A local mixed load of 2,400 requests from
12 clients measured 12.78 ms at p95 and 22.09 ms at p99. Production capacity
depends on the actual host and network.

| Linux staging artifact | SHA-256 |
| --- | --- |
| `reference-app` | `cb6cceecac78b0a24add77910c94db76f7b4769b11e096436e859660765b7789` |
| `rf-transport` | `09c8774bc1b45a8e612cd472b2af0682627212f029f1977a9ecf49611ede66db` |

The [first native Windows run](https://github.com/Chregu12/RustForge/actions/runs/52152836045)
on `5050da00` stopped at a queue doctest. The [corrected example](../crates/rf-queue/README.md)
uses an async context. Check the [Windows workflow](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml)
and [Linux jobs](https://github.com/Chregu12/RustForge/actions/workflows/ci.yml)
on the exact revision you plan to deploy.

The following are observations from development snapshots. Record a green
run for the commit you deploy. Test results from an earlier build do not
automatically transfer to a different commit.

- One isolated Debian 12 ARM64 run passed 5,800 workspace tests with 675
  ignored. A separate integration run exercised PostgreSQL 15, Redis,
  authenticated SMTP, SFTP, generated applications and outage recovery.
- On Debian 13 x86-64 under emulation, optimized Forge and reference
  binaries exercised SQLite and PostgreSQL 17.12, queue execution, restarts
  and SIGTERM. A separate HTTPS run checked ML-KEM-768, ML-DSA-65 and
  rejection of an untrusted CA. The PostgreSQL 17 database test used
  unencrypted guest-local loopback. It provides no database TLS evidence.
- The [private VM](LINUX_VM_STAGING.md) preserved accounts, revocations and
  uploads across a release switch, rollback and recovery into a second VM.
  In one 2,400-request mixed run with 12 clients, p95 was 10.12 ms.
  This is a local regression measurement.
- [Docker staging](LINUX_STAGING.md) used TLS 1.3 and pure ML-KEM-768
  for the application, SMTP and PostgreSQL 18. A host resource incident
  interrupted the test environment. After an immediate PostgreSQL shutdown,
  WAL recovery completed. All six table digests matched the encrypted
  backup. The instance was stopped cleanly. A fresh isolated container
  checked the relay's SIGTERM drain as PID 1.
- Private socket tests passed with MySQL 8.4.13, MariaDB 11.8.10 and
  PostgreSQL 16 with pgvector 0.8.1. See the [driver guide](LARAVEL_13_DATA.md).
  The TDS 8 tests use a local protocol peer. An actual SQL Server engine
  with compatible transport is still needed to certify that driver.
- Windows GNU/LLVM cross-compilation and Wine smoke tests exercise portable
  binaries. Wine did not complete the native console signal test. Use the
  [Windows MSVC workflow](../.github/workflows/windows.yml) for release
  approval, including the native console and PostgreSQL paths.
- The public checkout must contain no reusable secret keys. OIDC and Teams
  test issuers create a new signing identity per run. Database driver
  preparation removes upstream test key files and regenerates the SQLx
  test identity in memory.

## Interpreting the earlier runs

The workspace was under active development during these checks. The labels
below are the first twelve characters of the SHA-256 of each run's
`Cargo.lock`. They identify the dependency set. Two revisions can share a
lockfile. Retain the exact commit, artifact digest, environment and logs for
every release cut. Never add the test counts across rows, as the same tests
run in several configurations. The ignored column identifies checks that did
not execute in that run, including opt-in backends and documentation examples.

| Dependency set | Platform and command scope | Passed | Failed | Ignored |
| --- | --- | ---: | ---: | ---: |
| `15fb7c2001ca` | macOS ARM64, workspace default features | 5,199 | 0 | 478 |
| `15fb7c2001ca` | macOS ARM64, workspace all features | 5,305 | 0 | 541 |
| `15fb7c2001ca` | Debian ARM64 guest, workspace all features | 5,305 | 0 | 541 |
| `5032efb72101` | Debian ARM64 guest, workspace all features | 5,308 | 0 | 543 |
| `be395f12ce68` | macOS ARM64, workspace default features | 5,228 | 0 | 485 |
| `be395f12ce68` | macOS ARM64, workspace all features | 5,340 | 0 | 548 |
| `be395f12ce68` | Debian ARM64 guest, workspace all features | 5,340 | 0 | 548 |
| `7d0fea36d50e` | macOS ARM64, workspace default features | 5,219 | 0 | 511 |
| `7d0fea36d50e` | macOS ARM64, workspace all features | 5,349 | 0 | 570 |
| `7d0fea36d50e` | Debian ARM64 guest, workspace all features | 5,349 | 0 | 570 |
| `51780233af3d` | macOS ARM64, workspace default features | 5,281 | 0 | 528 |
| `51780233af3d` | macOS ARM64, workspace all features | 5,421 | 0 | 593 |
| `51780233af3d` | Debian ARM64 guest, workspace all features | 5,421 | 0 | 593 |
| `c28485945682` | macOS ARM64, workspace default features | 5,332 | 0 | 533 |
| `c28485945682` | macOS ARM64, workspace all features | 5,478 | 0 | 598 |
| `c28485945682` | Debian ARM64 guest, workspace all features | 5,478 | 0 | 598 |
| `23bb22dfcc09` | macOS ARM64, workspace default features | 5,346 | 0 | 533 |
| `23bb22dfcc09` | macOS ARM64, workspace all features | 5,492 | 0 | 599 |
| `23bb22dfcc09` | Debian ARM64 guest, workspace all features | 5,492 | 0 | 599 |
| `7e7c525712f7` | macOS ARM64, workspace default features | 5,386 | 0 | 540 |
| `7e7c525712f7` | macOS ARM64, workspace all features | 5,515 | 0 | 603 |
| `7e7c525712f7` | Debian ARM64 guest, workspace all features | 5,515 | 0 | 603 |

The `504f12f2d547` manifest covered 1,785 files with SHA-256
`d3a051e223e80630d7701414be36eb41f555ee8597d1c51ac19ce5cc09e0a33b`.
An emulated Debian 13 x86-64 guest passed 233 tests in 59 groups,
plus the reference and generated API journeys on SQLite and PostgreSQL 17.
Six Windows x64 GNU/LLVM build and lint checks passed. Wine ran 130 tests
in 27 groups with 19 ignored. A separate optimized Windows starter probe
passed migrations, caches, JWT CRUD, restart and worker acknowledgement.
The unmodified starter test timed out waiting for shutdown after the
Windows console break signal. A standalone Python control also failed to
receive a break signal under Wine. Native MSVC execution remains required.

The `7e7c525712f7` manifest covered 1,776 files with SHA-256
`a379ac4efd625f89bb201a51955bc43c4d6bc96df07894bc54ce6c7ed92c1109`.
The ARM64 guest passed 4,459 executable tests and 1,056 doctests. An
emulated Debian 13 x86-64 guest passed 200 checks in 53 groups and the
reference and generated API journeys with both SQLite and PostgreSQL.
The macOS release runner passed both local API journeys on each backend
and the PostgreSQL outage and recovery check. The Compose reference
deployment recovered from an outage and a backup restore. Both generated
Compose projects passed. The generated frontend built
twice with networking disabled on Alpine ARM64 and matched the macOS
manifest, JavaScript and CSS byte for byte. All four Windows x64 GNU/LLVM
compile checks passed, including all targets and features with strict Clippy.

The `23bb22dfcc09` manifest covered 1,758 files with SHA-256
`0d2ab566b5363b653bfae4a40495e981e264aa41ac66149efd260a6ae5e30afc`.
The ARM64 guest verified each input and passed 4,438 executable tests,
1,054 doctests and a separate run of all nine Forge generator tests. The
optimized ARM64 reference and starter APIs passed with SQLite and PostgreSQL.
The PostgreSQL recovery case and all 26 HTTP contracts passed too.
On macOS, 90 additional backend tests previously ignored in the workspace
run passed on private services. The x64 Windows LLVM-MinGW target passed workspace checks and Clippy with
all features and targets. On Linux ARM64 the reference Compose project
recovered from a database outage and restored its database and uploads
into separate locations. The SQLite and PostgreSQL starter projects also
passed in Compose after the AWS SDK became optional.

On emulated Debian 13 x86-64, one of 182 tests failed because the reader
closed a pipe on the test harness banner before the child had written its
first payload byte. The corrected test waits for application output. With
only that fixture changed, 182 tests in 48 groups and all four reference
and generated API journeys passed across SQLite and PostgreSQL. The single
case also passed 30 repetitions on Linux and 100 on macOS.

The `c28485945682` runs used 1,750 files. The host passed all twelve steps
of `cargo production-check` and 89 separately enabled backend tests. Their manifest SHA-256 was
`196a20993fd5856b0b58c37edfcd4fbafa37174e506c13b123460d863f2828b4`.
The ARM64 guest verified all inputs, then ran 4,424 executable tests and
1,054 doctests. Both ARM64 systems separately passed all nine Forge CLI
tests including the relocated JSON:API example. An emulated Debian 13
x86-64 guest passed 175 tests in 45 groups and both application journeys
with SQLite and PostgreSQL 17.12. Windows x64 GNU/LLVM cross-checks passed
with every feature and target, including Clippy with warnings denied.
The native Windows requirement below remains open.

The default-feature run reported a test-only unused import. It was moved
into the database feature module. A separate PostgreSQL queue test lost
its current receipt under load. The concurrent test now gives only the
winning generation enough time to finish while expiring the stale one
explicitly. The aborted-worker test still checks real clock expiry. A
generated Compose build was interrupted during AWS SDK compilation when
the engine stopped responding. Cleanup left no containers, volumes or
networks under the test project label.

The 1,733-file manifest for the `51780233af3d` runs had SHA-256
`3b85d5f09dbd815dfb0e7cb6bf72f6ef98426701ece46a88ba0538dc43fcb257`.
The ARM64 guest verified 1,730 inputs and omitted an example Kubernetes
Secret template and two generated caches. Rebuilding damaged test artifacts
after a guest interruption restored a clean compile. The Linux run included
4,370 executable tests and 1,051 doctests. PostgreSQL migration and Redis
scheduler checks ran separately. Both the optimized reference service and
the optimized generated starter passed HTTP, restart and shutdown checks
on macOS and Linux ARM64 with SQLite and PostgreSQL. The starter made five
HTTP starts per backend. The host passed all twelve production-check steps.
Two broken documentation links in rf-auth were corrected after that run.

On the same dependency set a Debian 13 x86-64 guest passed 120 selected
tests in 35 groups, including SQLite, PostgreSQL 17 and Redis 8 integration.
It also passed both reference and generated starter journeys on both SQL
backends. The guest used CPU emulation. No capacity claim follows from it.

The Windows x64 LLVM-MinGW cross-check passed with all targets and features.
A Wine 10 run exposed a test fixture using an unescaped SQLite path with
spaces, Unicode and a literal percent sign. All three original migration
tests failed in that directory. Opening the filename directly through SQLx
fixed all three. The corrected run passed 36 tests across ten Windows
executables. A separate release starter check covered SQLite migrations,
JWT restrictions, restart and a one-shot worker. The unmodified E2E driver
timed out waiting for Ctrl+Break. An independent Python child sharing the
console also failed to receive that event under Wine. Native Windows MSVC
and the full graceful-shutdown scenario remain required.

The `be395f12ce68` runs shared a source snapshot of 1,638 files. Targeted
tests on later revisions cover additional features. Repeat both the full
suite and the live backend checks on the release commit.

The ARM64 guest ran the Linux binaries with loopback enabled and no external
network interface. The Linux x86-64 tests used a separate emulated Debian 13
guest. The x86-64 guest ran the reference app with SQLite and PostgreSQL
17, Redis TLS with trusted and rejected certificates, and the HTTP tests for
authentication, providers and Sanctum. On `be395f12ce68`, 57 selected Linux
x86-64 tests included persistent flags, billing, Passport, image processing,
SQL facade operations and Redis scheduling. Both reference service restart
and shutdown scenarios passed. The optimized macOS binaries from
`5032efb72101` also passed SQLite and PostgreSQL HTTP restart and shutdown.
An earlier Linux ARM64 release image passed the SQLite and PostgreSQL
reference service checks, including restart and restoration into new storage.
Build and repeat these checks on the image selected for rollout.

On `5032efb72101`, the Windows x64 LLVM-MinGW cross-check of the entire
workspace with every test target and feature completed. Win64 executables were
linked. Selected Wine runs passed four provider tests, the SQLite profile
and 2FA cases, 17 Breeze tests, 40 Sanctum tests and the targeted process
group and child timeout cases. Both Wine runs also had timeouts. These are
partial results. A forced application restart only
checks persistence. It cannot validate Windows console signal handling.

On `be395f12ce68`, the all-feature, all-target x64 Windows LLVM-MinGW
cross-check passed. Windows programs run under Wine passed the SQLite ORM
and flag tests, four upload tests, nine HTTP client tests, 23 scheduler
tests and nine process tests. One individual process rerun exposed an
assumption about child startup time. After replacing the fixed sleep with a
handshake, three individual repetitions and the nine-test process suite
passed under Wine and on macOS. The production timeout stayed unchanged.

The [native MSVC workflow](../.github/workflows/windows.yml) must pass against
the final revision before Windows sign-off.

## Focused checks outside the default suite

These checks cover changes made over several revisions.
Repeat them on the release artifact after every change to their inputs.

- The [queue suite](../scripts/required-backend-tests.json) passed 136
  tests with 53 named backend requirements. It used disposable Redis,
  PostgreSQL, SQLite and ElasticMQ. It covered event ordering, failed
  acknowledgements, delayed retries, reservation recovery, queue counts, shutdown during an acknowledgement and atomic
  database delivery. The [reference API](../scripts/reference-app-e2e.py)
  rejected a failed SQLite job insert and rolled back the account creation.
  A replacement process delivered a pending message. A blocked PostgreSQL
  recipient lookup failed after five seconds and succeeded once the schema
  lock was released. Async SMTP released the socket when the handler was
  cancelled before submission. Both mail facades passed TLS and STARTTLS
  with a local relay and rejected the wrong issuer and host name.
- The combined HTTP suite passed 26 named tests including request, deferred
  job and worker retry cache isolation. It exposed a response
  buffering timeout when gzip was negotiated. The standard router now
  preserves progressive delivery and continues to compress buffered text.
  Three separate compression tests also passed.
- The [AI suite](../extensions/rf-ai/README.md) passed 57 tests and Clippy
  with warnings denied. A legacy SQLite database sometimes failed to open
  during a concurrent change to WAL mode. After a bounded retry was added,
  90 focused repetitions and 10 complete conversation test runs passed.
- The [recovery check](../scripts/reference-app-recovery.py) used a private
  PostgreSQL 16 cluster and three concurrent accounts. Liveness returned 200
  and readiness returned 503 during the outage. The same application accepted
  writes again after database recovery. A subsequent application restart
  preserved posts, upload contents and access tokens. This was a functional test.
- [Named database routing](../crates/rf-orm/tests/named_connections.rs)
  passed seven tests with SQLite. Two independent files simulated replica
  lag. Live PostgreSQL and MySQL tests also exercised two pools pointing
  at a single server and checked rollback. Attribute lookups with two
  accounts sharing an email selected the right tenant on all three drivers.
  Four simultaneous creators returned one ID and one winning value per
  identity on all three drivers. Savepoint tests covered nested errors,
  cancellation, panics and failed cleanup. MySQL rejected the original
  prepared savepoint command. The corrected driver uses the text protocol
  for framework-generated transaction control and still binds user values.
  A later [MySQL transaction test](../crates/rf/tests/mysql_transactional_jobs.rs)
  used two separate connections to verify job visibility, nested savepoints,
  rollback, delayed execution and acknowledgement on MySQL 8.4.8.
- A generated [Breeze browser application](../extensions/rf-breeze/tests/generated_browser.rs)
  passed a headless Chrome registration, login, profile and logout journey.
  With the optional Vite frontend, the project built twice with identical
  manifests, then served CSS and JavaScript after removing `node_modules`.
  Chrome verified both assets on the dashboard and profile. A corrupted
  manifest stopped the next startup. See [the frontend setup](../extensions/rf-breeze/README.md#optional-production-assets).
  The optional [JSON:API resource](../crates/forge-cli/tests/fixtures/starter_json_api.rs.in)
  compiled after relocation and returned projected responses over HTTP.

- The [Forge generator](../crates/forge-cli/tests/new_project.rs) created a
  standalone app, moved it to a new directory, applied migrations and rolled
  them back. The separate README test compiled the actual snippets and
  exercised both a validation error and a successful insert over HTTP.
- The [Breeze starter](../extensions/rf-breeze/tests/generated_starter.rs)
  compiled in a directory containing spaces and non-ASCII characters. The
  generated app exercised SQLite, PostgreSQL and disabled-route behavior.
- Separate SQLite and PostgreSQL checks covered login, cookie rotation,
  password reset, one-time links, TOTP enrollment and recovery, profile
  changes, revocation and queued notification retries. An isolated PostgreSQL
  [Sanctum test](../crates/rf-sanctum/tests/spa_session_http.rs) covered
  cookie and bearer authentication, CSRF, abilities and token revocation.
- Backend exercises included PostgreSQL transactions and relationships,
  pgvector, Redis, Memcached, WebSockets, delivery retries, crash recovery,
  a local SMTP receiver, an S3-compatible test endpoint and an SQS-compatible
  test queue. The [MySQL 8.4 setup test](../scripts/test-database-setup-mysql.sh)
  created and validated a disposable database. A headless Chrome test
  submitted a real form and captured a screenshot.
- The [database facade](../crates/rf-orm/tests/facade_sql.rs) ran against
  SQLite, PostgreSQL 16 and MySQL 8.4.8. Tests included dropped transactions,
  rollback, duplicate-key updates, a failed batch and ordered predicates.
  Server-specific checks included exact decimals and typed timestamps.
- Separate HTTP tests exercised [Passport](../extensions/rf-passport/tests/oauth_http.rs)
  on PostgreSQL, [flag persistence](../extensions/rf-feature-flags/tests/persistent_flags_http.rs)
  on SQLite and PostgreSQL and [signed billing events](../extensions/rf-cashier/src/webhook/tests.rs)
  with a local provider fixture. Four [Redis scheduler tests](../extensions/rf-scheduler/src/redis_tests.rs)
  covered worker election, lease ownership, renewal, and abrupt cancellation.
- [Socialite](../extensions/rf-socialite/tests/oauth_loopback.rs) used a
  loopback provider and a private PostgreSQL 16 database. A restart between
  redirect and callback preserved the flow. Two independent worker pools
  raced the callback and account ownership checks.
- [Queue lifecycle tests](../crates/rf-queue/tests/worker_lifecycle.rs)
  cover graceful shutdown, a failed acknowledgement, cancellation of a
  pool and an invalid worker count. An all-feature run with PostgreSQL,
  Redis and ElasticMQ enabled passed 85 queue tests with zero ignored.
- No paid cloud account, live card, customer mailbox or production database
  is part of these results. Use the target provider's test account for
  provider-specific contract and retry behavior.

## Reproduce the checks

Use Rust 1.96.0 with rustfmt and Clippy. The production command also needs
`cargo-audit` and `cargo-deny`. Use disposable databases and an isolated
test environment. Keep live provider credentials out of the environment.
Run at the workspace root.

```sh
cargo fetch --locked
cargo ci-check --list
cargo production-check --list
cargo production-check
cargo e2e-check --list --postgres --smtp --compose
cargo e2e-check
```

The [E2E command](../scripts/release-e2e.py) needs Python 3.8 or later.
It builds locked, optimized executables and creates a fresh project outside
the checkout. The default uses SQLite. For PostgreSQL, run as an unprivileged
user with `pg_ctl`, `initdb` and `createdb` in the same directory. Put it on
`PATH` and use `cargo e2e-check --postgres`, or pass
`--postgres-bin /path/to/bin`. Each PostgreSQL run creates its own temporary
data directory and credentials. The tests use loopback ports and stop the
private server before cleanup. The recovery case deliberately stops its own
database while the application is running.

Add `--smtp` with the OpenSSL command installed to test the signup, queue
and mail worker with temporary certificates and a local authenticated SMTP
server. The checks cover implicit TLS, required STARTTLS, wrong server
names, an unknown root, unavailable STARTTLS and invalid settings. They
never require credentials for a real account.

Add `--compose` to exercise the reference deployment and both generated
starters with Linux containers. This requires Bash, Docker Compose, access
to the base images and build dependencies, and space for the build cache.
The Compose deployment checks include a separate restore of the database
and uploaded files. Select `--postgres --smtp --compose` to run all journeys.

The production command runs the workspace checks and tests, strict Clippy,
format checks, release checks, optimized Forge and reference builds, and
dependency checks. The [Linux workflow](../.github/workflows/ci.yml) runs
additional jobs for generators, live backends, MySQL and the two native
Linux architectures. On a host with Docker, use a fresh Compose project for
the [reference service](../examples/reference-app/README.md).

```sh
bash scripts/check-tiers.sh
bash scripts/reference-app-smoke.sh
SMOKE_CONTAINER=1 bash scripts/reference-app-smoke.sh
docker pull mysql:8.4.8
bash scripts/test-database-setup-mysql.sh
bash scripts/test-mysql-orm.sh
bash scripts/run-required-test.sh -p forge-cli --test new_project -- --ignored --exact readme_quickstart_serves_validated_posts
bash scripts/run-required-test.sh -p forge-cli --test new_project -- --ignored --exact relocated_api_runs_tests_migrations_and_http
bash scripts/run-required-test.sh -p forge-cli --test new_project -- --ignored --exact relocated_json_api_resource_serves_sparse_fields_and_includes
cargo test --locked -p rf-orm --test after_commit --test attribute_race --test savepoints --test named_connections
cargo test --locked -p rf-storage -p rf-storage-facade --no-default-features --features rf-storage/plugins
```

For browser authentication, provision an empty UTF-8 PostgreSQL database on
loopback. Set `RF_BROWSER_AUTH_TEST_PG_URL`, `RF_BREEZE_TEST_POSTGRES_URL`,
`RF_SANCTUM_TEST_POSTGRES_URL`, `RF_CASHIER_TEST_POSTGRES_URL`,
`RF_PASSPORT_TEST_PG_URL`, `RF_SOCIALITE_TEST_POSTGRES_URL`,
`RF_FEATURE_FLAGS_TEST_POSTGRES_URL` and
`RF_ORM_TEST_PG_URL` to test URLs with `127.0.0.1` and an explicit port. The test role needs schema creation privileges. Use fresh databases
when repeating tests. The application tests write accounts and change data.

```sh
cargo test --locked -p rf-auth-scaffolding --all-features --lib -- --include-ignored
cargo test --locked -p rf-authorization --features axum --test axum_loopback
bash scripts/run-required-test.sh -p rf-socialite --features postgres --test oauth_loopback -- --ignored --exact postgres_tests::postgres_oauth_survives_worker_replacement_and_preserves_atomic_ownership
bash scripts/run-required-test.sh -p rf-orm --test facade_sql -- --ignored --exact postgres_facade_roundtrip
bash scripts/run-required-test.sh -p rf-passport --test oauth_http -- --ignored --exact postgresql_oauth_http_workflow
cargo test --locked -p rf-feature-flags --all-features --test persistent_flags_http -- --include-ignored
bash scripts/run-required-test.sh -p rf-sanctum --features spa-session --test spa_session_http -- --ignored --exact postgres_sanctum_session_and_bearer_http
bash scripts/run-required-test.sh -p rf-breeze --test generated_starter -- --ignored --exact generated_starter_works_over_http
bash scripts/run-required-test.sh -p rf-cashier --lib -- --ignored --exact webhook::tests::postgres_signed_webhook_refreshes_once_and_reconciles_out_of_order_delivery
```

On a Windows x64 host with the MSVC build tools, OpenSSL and Python installed,
use the [workflow](../.github/workflows/windows.yml) for the full service
setup. The following subset exercises the Windows binaries and process tree.

```powershell
cargo check --locked --workspace --all-targets --all-features
cargo test --locked -p rf-core --features process --test process --test concurrency
cargo e2e-check --list --postgres
cargo e2e-check
cargo e2e-check --postgres
```

The last command requires the PostgreSQL tools on `PATH`. The runner must
be able to deliver `CTRL_BREAK_EVENT` in a shared Windows console.

## Dependency review

The integration audit checked 1,234 locked packages against 1,695 RustSec
advisories at `a2b2d22`. It reported zero known vulnerabilities and four
maintenance warnings. Cargo-deny passed its advisory, license, ban and
source checks. [The audit configuration](../.cargo/audit.toml) ignores nothing.

The [reference application check](../scripts/check-reference-dependencies.py)
also matched the five driver selections on Linux x86-64, Linux ARM64 and
Windows MSVC x64. PostgreSQL-only builds excluded SQLite. All fifteen
dependency graphs excluded Chrono and MySQL. This is a dependency check.
The corresponding binaries still require native execution before release.

| Package | Disposition |
| --- | --- |
| `chrono 0.4.46` | Present in optional transitive lockfile entries. The application, CLI, views and test utilities now use Jiff and time. Review [RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543.html). |
| `paste 1.0.15` | Transitive dependency of the AVIF encoder. Recheck the encoder for [RUSTSEC-2024-0436](https://rustsec.org/advisories/RUSTSEC-2024-0436.html). |
| `async-std 1.13.2` and `pin-utils 0.1.0` | Retained by the optional dependency graph in the lockfile. Recheck the selected release features with `cargo tree --locked -i` for each package. |

The [deny configuration](../deny.toml) documents two maintenance exceptions.
Review the [SQLite advisory](https://rustsec.org/advisories/RUSTSEC-2026-0459.html)
for direct Cargo builds separately from the [container build](../Dockerfile),
which pins the SQLite source archive and verifies the runtime source ID.

## Before opening traffic

1. Freeze the commit and artifact. Run all required platform and backend jobs
   on that revision. Record test counts, failures and intentionally excluded
   features. Remove any unverified driver from the rollout plan.
2. Read the [migration notes](../CHANGELOG.md) and back up the database and
   uploaded objects together. Restore both into isolated destinations and
   rehearse rollback using the previous artifact and a compatible schema.
3. Configure TLS, trusted proxies, origins, application keys, separate signing
   and TOTP keys, storage permissions, queue workers and notification retries.
   Test readiness during a database outage, then recovery. Check the actual
   logs and metrics for credentials and sensitive request data.
4. Exercise the configured email, storage, payment and queue providers in
   staging. Confirm user isolation, token revocation, worker recovery,
   idempotent retries and subscription cancellation. Establish capacity and
   alert thresholds with representative load and retain a rollback operator.
