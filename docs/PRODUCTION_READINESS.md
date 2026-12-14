# Production readiness of the JSON API

**14 December 2026 · local release candidate based on `e9f81410`**

The tested application is the [reference API](../examples/reference-app/README.md).
It serves authenticated JSON requests with SQL persistence. The [blog](../examples/blog-slice/src/main.rs)
is a smaller syntax example with an in-memory database. The current checkout
includes unreleased changes. Do not deploy a published tag expecting the
same behavior.

**Release decision remains open.** All four reference profiles passed the
[dependency checks](#dependency-review) for known vulnerabilities, unsound
dependencies, yanked versions and unmaintained packages. The workspace
dependency policy also passed. A hosted CI run and verification on the
deployment's infrastructure are pending.

## Dependency review

The workspace audit went from 55 configured vulnerability matches to
**zero with no exclusions**. On 14 December 2026, `cargo audit` used the
RustSec database at
[`9af89d8`](https://github.com/RustSec/advisory-db/commit/9af89d8dc6de67777f9d58b78106c8add835ea2b).
The [audit configuration](../.cargo/audit.toml) has an empty ignore list.
The [profile check](../scripts/check-reference-dependencies.py) also runs
outside the checkout to avoid project settings. It compares the audit
with normal and build dependencies of each
[reference profile](../examples/reference-app/README.md#build-profiles).
It fails if a selected driver is missing, an unexpected driver is present
or any profile has a vulnerable, unsound, unmaintained or yanked dependency.

| Profile | macOS ARM64 packages | Linux packages per architecture | Vulnerabilities | Unsound | Yanked | Unmaintained |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| PostgreSQL and local files | 413 | 412 | 0 | 0 | 0 | 0 |
| SQLite enabled, local files | 425 | 424 | 0 | 0 | 0 | 0 |
| PostgreSQL with S3 enabled | 454 | 451 | 0 | 0 | 0 | 0 |
| Default with SQLite and S3 | 465 | 462 | 0 | 0 | 0 | 0 |

The Linux figures cover ARM64 and x86_64 Cargo dependency graphs.
All four profiles include PostgreSQL and local storage. Each omits the
`rf/views` feature. The dependency check rejects accidental reintroduction
of Tera or Chrono and checks for both time libraries. The SQLite
drivers share [`libsqlite3-sys` 0.40.0](https://rustsec.org/advisories/RUSTSEC-2026-0459).
SeaORM 2 and SQLx 0.9 also removed the previous MySQL dependency on
`rsa` 0.9. The updated S3 SDK selects
[`aws-smithy-json` 0.65.2](https://rustsec.org/advisories/RUSTSEC-2026-0661.html)
and `lru` 0.18.5.

**Maintenance review.** `cargo deny --locked check` passed its advisory,
license, source and bans checks. It reported duplicate crate versions
and an unused license allowance. The [existing policy](../deny.toml)
lists four exceptions for unmaintained packages. No new exception was
added and no vulnerability is excluded.

The full lockfile has seven maintenance notices, for `async-std`, `bincode`,
`chrono`, `number_prefix`, `paste`, `pin-utils` and `yaml-rust`. None matched
normal or build dependencies of the reference app. The full audit found
no unsoundness advisory. Check the lockfile and the packages compiled
for each profile separately. Cargo can resolve optional packages even
when a build does not compile them.

- RF uses [Jiff and time](wiki/Laravel-Syntax.md#migrating-timestamp-types)
  for application and database timestamps. The previous
  [Chrono](https://rustsec.org/advisories/RUSTSEC-2026-0543.html) dependency
  remains in the lockfile through optional dependency paths. The
  all-feature workspace graph on macOS has no active reverse dependencies
  on Chrono. The native migration manager does not require a separate
  SeaORM migration CLI. Run `cargo tree --locked --workspace --all-features -i chrono`
  to inspect the graph.
- The [RF template engines](../crates/rf-view/src/template_builtins.rs)
  register the Tera 1 date, clock, random, slug and file-size helpers
  explicitly. Jiff handles named zones. The lockfile no longer includes
  [chrono-tz](https://rustsec.org/advisories/RUSTSEC-2026-0555.html) or
  [chrono-tz-build](https://rustsec.org/advisories/RUSTSEC-2026-0559.html).
  The tests cover daylight saving transitions, optional includes, `concat`,
  `get_env` and the integer return type of `now(timestamp=true)`.
- The beta GraphQL extension uses the [RF DataLoader](guides/graphql.md#dataloader)
  with a request-local cache policy. This removes the upstream DataLoader's
  dependency on [lru 0.16.4](https://rustsec.org/advisories/RUSTSEC-2026-0253.html).
  Version 0.18.5 is the only remaining `lru` version.

Run each check with the current advisory database from the repository root.

```sh
cargo audit
cargo deny --locked check
python3 scripts/check-reference-dependencies.py --target aarch64-apple-darwin \
  --target aarch64-unknown-linux-gnu --target x86_64-unknown-linux-gnu
```

## Local verification

The full `cargo test --locked --workspace --no-fail-fast` run passed 5,247
tests and examples with zero failures. The table separates the regular
tests from the Rust documentation examples. The service, driver and
Linux container checks cover the updated dependencies. Repeat them on the exact revision intended for
release.

| Area | Evidence | Scope |
| --- | --- | --- |
| Toolchains | [MSRV check](RELEASING.md#tested-toolchains) and [CI commands](../.github/workflows/ci.yml) | The minimum for both driver sets is Rust 1.94.1. Rust 1.96.0 checked the workspace with default and all features and passed strict Clippy on the selected surface. |
| Database driver upgrade | [Version-to-version recovery test](../examples/reference-app/README.md#rehearse-a-driver-upgrade) | The old SQLx 0.8.6 and rusqlite 0.32.1 executable wrote the test data and backup. The SQLx 0.9.1 and rusqlite 0.43.0 candidate read both databases, accepted existing credentials and tokens, wrote new posts and restarted with each dataset intact. Both SQLite and PostgreSQL 16 passed. |
| Timestamp upgrade | [Same recovery drill](../scripts/reference-app-load.py) | The earlier local SQLx 0.9 build using Chrono wrote data and a backup on each database. With four clients and 80 measured requests per database, the new build read the previous credentials and tokens. Original and restored databases kept independent writes after restart. This drill covers the reference API schema. |
| Notification storage | [Entity and driver tests](../crates/rf-notifications/src/entities/notification.rs) | SQLite and PostgreSQL read back the original instants from the repeated hour in October. JSON preserves the offsets. PostgreSQL uses `timestamptz` and `jsonb`. Check existing schemas before upgrading. |
| Optional drivers | [SQS](../crates/rf-queue/src/drivers/sqs/tests.rs), [tracing](../extensions/rf-observability/tests/telemetry_pipeline.rs), [WebDriver](../extensions/rf-dusk/tests/webdriver.rs), [Cashier](../extensions/rf-cashier/src/webhook.rs) and [Spark](../extensions/rf-spark/src/stripe_client.rs) | Local SDK and protocol tests with controlled responses. OTLP used a gRPC collector on loopback. No AWS account, browser session or Stripe payment was used. |
| Workspace | `cargo test --locked --workspace --lib --tests --no-fail-fast` | 4,205 passed, 0 failed and 7 ignored on macOS ARM64. The service tests below cover those seven cases. |
| Live services | [Service runner](../scripts/check-service-tests.py) and [private bucket](../scripts/reference-app-storage.py) | Three fresh PostgreSQL, Redis and Memcached setups passed 26 tests each. These include the six ignored SQL and Redis cases, [notification timestamp and payload storage](../crates/rf-notifications/src/entities/notification.rs), PostgreSQL search, broadcasting and optional cache drivers. Three additional rounds without default features passed all five PostgreSQL tests each. The seventh ignored test passed against SeaweedFS 4.57 with `--test-facade`. |
| Public examples | [Guide check](../scripts/check-guide-examples.py) | A generated project imports only `rf`. The blog and 32 additional examples compiled outside the workspace. The generated blog accepted a post and returned the row by ID. Live HTTP checks exercised HTML metadata, JavaScript form previews using Node.js fetch and two separate Python cookie jars. The PostgreSQL starter retained its new post after a restart. |
| Rust documentation | `cargo test --locked --workspace --doc` | 1,042 passed, 0 failed, 464 ignored. These include compile-only examples. Ignored snippets are outside the verified set. |
| OpenAPI extension | [Router and documentation tests](../extensions/rf-swagger/src/lib.rs) | Axum 0.8 served the supplied OpenAPI document, Swagger UI, its stylesheet and ReDoc. Eleven tests and the crate example passed. |
| Browser login extension | [Socialite session flow](security/OAUTH_SETUP.md) and [callback tests](../extensions/rf-socialite/src/routes.rs) | Offline tests validate the provider, session, one-time state and PKCE verifier across concurrent attempts. Pending logins are process-local. No external sign-in was performed. |
| Routes and authentication | [HTTP tests](../crates/rf/tests/route_middleware.rs) | Missing and invalid credentials, request-local identity, method isolation, group order and role rejection. |
| Rejected uploads | [JWT guards](../crates/rf-auth/src/middleware.rs) and [HTTP smoke test](../scripts/reference-app-smoke.py) | An early 401 could leave an HTTP/1 client reusing a closed connection. A release test reproduced 135 failures in 1,000 rejected upload and liveness request pairs. After the guard announced the close, the same 1,000 pairs had zero failures. HTTP/2 responses omit that header. |
| Optional await | [Expression tests](../crates/rf/tests/auto_await_expressions.rs) and [storage tests](../crates/rf/tests/storage_await.rs) | Implicit and explicit awaits work in nested JSON values and on named disks created with `Storage::disk` or `storage!(disk: "uploads")`. |
| Dates | [Scope and zone tests](../crates/rf/tests/date.rs) | Zurich daylight saving transitions, invalid input, task-local clocks, cancellation and explicit or implicit awaits. The [migration guide](wiki/Laravel-Syntax.md#migrating-timestamp-types) covers public types and database columns. |
| Models and validation | [Blog tests](../examples/blog-slice/src/main.rs) | Implicit and explicit awaits, path precedence, input allowlisting, 400, 404, 422 and 500 responses. |
| Manual and typed validation | [Validator](../crates/rf/tests/validation_await.rs) and [typed JSON](../crates/rf/tests/typed_validation.rs) | Optional await, allowlisted fields, custom messages, nested errors and rejection status codes. |
| Live form previews | [Precognition](../crates/rf/tests/precognition.rs) | A valid preview returns 204 with no handler call. A normal submission checks every rule, even with a field selector. |
| Metadata and redirects | [Head](../crates/rf/tests/head.rs) and [session tests](../crates/rf/tests/session_redirect.rs) | Independent page metadata, escaped values and flash data scoped to the next request in one browser session. |
| HTTP metrics | [Scrape tests](../crates/rf-metrics/tests/http.rs) | Route templates, bounded unmatched labels, response codes and gauge cleanup on cancellation. |
| Driver selection | [PostgreSQL-only tests](../crates/rf-orm/tests/postgres_only.rs) | Database configuration errors without an implicit SQLite connection. The local-only storage build passed 45 unit tests with S3 disabled. |
| Project generation | [Forge tests](../crates/forge-cli/tests/minimal.rs) | The default project matches the README. The PostgreSQL starter uses the same controllers. Both use relative paths and require a new directory. The PostgreSQL starter preserved a post after a process restart and rejected an invalid database URL without printing the password. |
| Pagination | [SQLite and PostgreSQL](../crates/rf-orm/tests/facade_paging.rs) and [batch reads](../crates/rf/tests/batch_reads.rs) | Grouped and distinct result counts, page limits, stable ordering and explicit errors on interrupted reads. |
| SQL and migrations | [Schema tests](../crates/rf/tests/migrations.rs), [pool tests](../crates/rf-orm/tests/pooled_postgres.rs) and [factories](../extensions/rf-testing/tests/factory_sqlite.rs) | SQLite and PostgreSQL preserve existing rows across an add-columns upgrade and rollback. Factory persistence was checked on SQLite. |
| Deployment generator | [Forge CLI tests](../crates/forge-cli/tests/deploy.rs) | A standalone binary built from the generated Dockerfile ran without a writable root filesystem or network. Compose required a PostgreSQL password. The generated file maps only the application port to the host. |
| CLI | [Artisan dispatch](../extensions/rf-api/src/artisan.rs) and [isolated test command](../extensions/rf-application/src/commands/test.rs) | Verified a real command catalog, captured output, filtering and totals across Cargo test binaries in a disposable crate. |
| Simultaneous startup | [Replica checks](../scripts/reference-app-replicas.py) | Three processes starting together initially exposed two SQLite contention failures. After reserving the writer before migration and retrying busy WAL initialization, 60 fresh SQLite starts and five PostgreSQL starts with three processes each passed in the development build. |
| Concurrent migrations | [Independent pool tests](../crates/rf-orm/tests/migration_atomicity.rs) | Two simultaneous migration runners, failed schema operations, failed ledger updates and reset recovery. |
| Running server | [Smoke test](../scripts/reference-app-smoke.py) | Release binary with SQLite and PostgreSQL. Verified ownership, cache invalidation, uploads, local mail delivery and SIGTERM. |
| File visibility | [Upload handlers](../examples/reference-app/src/uploads.rs) and [HTTP tests](../scripts/reference-app-smoke.py) | Repeated filenames keep separate contents. Downloads require the owner. SQLite tests simulate a legacy upload and a failure between storing bytes and publishing the SQL row. Both stay inaccessible. |
| Storage failure | [Private bucket test](../scripts/reference-app-storage.py) | Two instances using SQLite or PostgreSQL exchanged binary and empty files. Storage failure returned 503 for readiness and uploads, while liveness stayed 200. Recovery restored downloads and uploads without an application restart. |
| Container | [Image smoke test](../scripts/reference-container-smoke.sh) | Both Linux ARM64 release images ran as a non-root user with a read-only root filesystem and a disposable data volume. They passed readiness, liveness, registration, duplicate rejection, upload rejection, private download, mail, post list and metrics checks. After SIGTERM, each replacement read the original file and mailbox on the same volume. |
| Concurrent clients and backups | [HTTP and recovery drill](../scripts/reference-app-load.py) | Each account has one signup and one welcome message. SQLite online backup and PostgreSQL dump/restore preserve the snapshot and allow independent writes. |
| Database outage | [Readiness implementation](../examples/reference-app/src/main.rs) | With a disposable PostgreSQL server stopped, readiness changed from 200 to 503 and liveness stayed 200. After restarting PostgreSQL, readiness returned to 200. |
| Local files and cache | [Disk test](../crates/rf/tests/storage_disks.rs) and [Redis test](../crates/rf-cache/tests/redis_shared_process.rs) | Independent local directories and Redis values across processes. |
| Service adapters | [S3 test](PRODUCTION_BACKENDS.md#storage) and [SMTP test](../crates/rf-mail/src/backends/smtp.rs) | The S3 driver wrote, read, measured and removed an object in a disposable SeaweedFS bucket. MailHog received one message. An independent local plaintext SMTP test verified the envelope, subject and body. |
| Transactional jobs | [Driver tests](../crates/rf/tests/transactional_queue.rs) | SQLite and PostgreSQL. Verified rollback, reopening, eight competing workers, expired leases, stale acknowledgements, retry limits and redelivery by original ID. |
| Three instances | [Replica test](../scripts/reference-app-replicas.py) | Each database passed with two Redis clients and a local cache. The second Redis client read the first client's result. Cross-process writes invalidated the list. Requests used SQL during a Redis outage and the cache refilled after Redis restarted. |
| Mail after a crash | [Replica test](../scripts/reference-app-replicas.py) | The publisher was killed after commit. A blocked mailbox forced a retry. A new worker finished the delivery after its predecessor was killed. Restoring and replaying the pending job produced a single file in the same mailbox. SMTP delivery can repeat. |
| SMTP replay | [TLS relay test](../scripts/reference-app-smtp.py) | The worker rejected an unknown certificate. After adding the test root it authenticated and transmitted the configured sender, recipient, subject and body. Killing the worker before the final reply and advancing the job lease caused a second delivery. The new worker acknowledged and removed the job. |
| Optional SQLite drivers | [Queue](../crates/rf-queue/tests/database_retry.rs) and [cache](../crates/rf-cache/src/drivers/database.rs) | With the `database` feature enabled, 32 queue unit tests, two database retry tests, 16 worker tests and 48 cache library tests passed in a separate build. |
| Work queues | [Database driver](../crates/rf-queue/src/drivers/database.rs), [restart tests](../crates/rf-queue/tests/database_retry.rs), [Redis driver](../crates/rf-queue/src/redis.rs) | SQLite reservation, retry, acknowledgement, failure and recovery. Separate live Redis tests cover dispatch, delayed promotion, retry and reconnection. |
| Parallel tests | [Route facade](../crates/rf-route-facade/src/registry.rs) and [Horizon](../extensions/rf-horizon/src/batching.rs) | Ten runs with eight test threads passed for all 41 legacy facade tests and nine targeted Horizon tests. |
| Scheduling | [Core scheduler](../crates/rf-jobs/src/scheduler.rs) and [task extension](../extensions/rf-scheduler/src/lib.rs) | Controlled-clock tests and a single Redis enqueue after a late poll. There is no distributed leader election. |

The counts for the full workspace and the focused tests overlap. A PostgreSQL migration
initially failed intermittently. Reusing a connection across `ALTER TABLE`
reproduced an obsolete result type in a cached query plan. Facade selects now
prepare each query without retaining the plan. All five original PostgreSQL and Redis tests passed
ten consecutive rounds on fresh databases after the change. Use the commands in
[Getting started](GETTING_STARTED.md#testing) and the [backend guide](PRODUCTION_BACKENDS.md)
to repeat the service checks in an isolated environment.

The first S3 restart test exposed a window in which the bucket answered
`HeadBucket` and served an existing file, but the next upload failed with
503. The app now writes, reads and deletes a small probe on startup and
after a storage failure. In normal operation it checks bucket or directory
access. The [local disk test](../scripts/reference-app-smoke.py) also
reproduces a readable directory with a blocked upload path.

The Linux checks used a disposable ARM64 VM with the reference Dockerfile.
The root Dockerfile now matches the tested file byte for byte. Both use the
same build context exclusions. The Compose port bindings were checked with
all profiles enabled using the rendered configuration.
The default build used SQLite without a network. The `postgres-local` build
used a PostgreSQL 16 container on a private internal network with no published
ports. No test volumes or containers remained when the VM was removed.
Both images were rebuilt after the database and timestamp changes,
removal of Tera from the JSON profiles and the update to `async-trait`
0.1.92. The Kubernetes
configuration was checked for consistent volume mounts and probes locally.
A rollout on a real cluster is still pending.

The full workspace tests used Rust 1.99.0. With this toolchain, Clippy
reported duplicate `must_use` attributes on six methods generated by
`async-trait` 0.1.89. Updating the lockfile to 0.1.92 resolved the
diagnostics. The database notification package passed
`cargo clippy --locked -p rf-notifications --features database --all-targets -- -D warnings`
in a separate copy of the source tree. The Rust 1.96.0 workspace
checks treated compiler warnings as errors with default and all features,
including libraries and test targets with all features. CI configuration
and shell syntax were checked locally. A hosted CI run remains part of
release verification.

## PostgreSQL with local files

Run `bash scripts/production_check.sh --postgres-local` with the
[required tools](../examples/reference-app/README.md#build-profiles).
This release build ran the HTTP checks, three-replica recovery drill and
800 measured requests against isolated databases. The backup restored
into a separate database. Stopping the database made readiness return 503,
while liveness remained 200. Readiness returned to 200 after recovery.
An initial run failed during parallel builds when readiness reported
80.8% host memory use. With those builds finished, the same executable
passed the full check at 4,535 requests/s with a p95 of 3.07 ms.
The 80% readiness threshold stayed in effect for both attempts.
The next table covers the default build with both database drivers.
The samples ran under different host loads and cannot establish which
build is faster.

## Local concurrency sample

The default release build served eight loopback clients for ten rounds
with ten HTTP requests per client per round. Each client edited a separate
post. The mix includes expected 401, 404 and 422 responses. Each completed
run measured 800 requests and then verified the backup and restart.
The six completed runs covered 4,800 requests with no unexpected responses
or data mismatches. The figures below show the range of per-run results.

| Database | Completed runs | Failed runs | Requests/s | p50 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SQLite file | 3 | 0 | 8,814–11,078 | 0.50–0.68 ms | 1.48–2.07 ms | 2.20–10.54 ms |
| PostgreSQL 16 | 3 | 4 | 3,393–4,998 | 0.70–1.17 ms | 2.59–4.66 ms | 26.17–31.86 ms |

**Failed runs.** Four PostgreSQL measurements on a shared macOS ARM64
host stopped when `GET /health/ready` returned 503. The database and
storage checks were healthy. Host memory usage was 80.6%, 80.2%, 80.3%
and 81.5%. These interruptions also occurred after the Rust builds ended.
The [memory check](../crates/rf-health/src/checks/checks_impl.rs) reports
degraded status at 80% host memory use. The harness retries readiness
only at startup and after restarting the database. A 503 in a measured
round fails the run. Only completed runs contribute throughput and
latency figures. Failed attempts have no complete timing distribution.

The last two PostgreSQL runs started after three consecutive host memory
observations below 77%, four seconds apart. Both passed with the original
80% threshold. The results show that tests on this machine depend on
available memory. Repeat them with a defined memory budget in staging.

Earlier local builds completed 9,600 measured requests over twelve runs.
Two other attempts failed without a recorded cause and one recorded high
memory use. Those earlier samples are separate from the table above.

The client and server shared a host with other workloads. The server used
the SQL queue and a process-local list cache with SQL version checks.
Redis was exercised in the separate replica test.

The sample excludes password hashing, uploads and external services. It cannot
establish a capacity limit or a production latency target. Use the
[reproduction commands](../examples/reference-app/README.md#concurrency-and-recovery)
to repeat both tests on a controlled machine.

## Before approving a deployment

- **Image and platform.** Rebuild and run the [image test](../scripts/reference-container-smoke.sh)
  from the exact revision intended for release. Verify the image digest
  and actual volume permissions in staging before routing traffic to it.
- **Readiness.** Verify how the target platform accounts for host and
  container memory. Reserve enough capacity to keep the service ready
  during peak traffic and rolling deployments. A memory warning shared
  across replicas on one host can remove all of them from rotation.
- **Scaling and recovery.** Use the [replica checklist](../examples/reference-app/README.md#running-several-instances).
  Test job handlers with repeated deliveries after a worker crash. Monitor
  failed jobs, expired reservations, database load from cache lookups and
  contention on the version row. Validate Redis failover separately.
- **Data.** Rehearse the complete upgrade on a copy of the deployment’s
  database. Include uploaded files in backups. Restoring database rows
  cannot recover the file contents. Reconcile [private uploads](../examples/reference-app/README.md#private-uploads)
  before switching disks. A create-table rollback drops the table
  and an add-columns rollback removes all values in those columns.
- **External services.** The running app used a file mailbox, an isolated
  TLS relay, local files and a private SeaweedFS 4.57 bucket on loopback.
  AWS and the deployment's own relay, credentials and access rules still
  require separate verification.
- **Operations.** Measure tail latency, resource use and saturation at
  the intended concurrency. Review the deployment's access rules, secrets
  and dependency advisories. Complete the [release checklist](RELEASING.md).

For work outside the JSON API, check [package maturity](TIERS.md) and the
[Laravel chapter comparison](LARAVEL_PARITY.md). Each tested chapter covers
a representative workflow.
