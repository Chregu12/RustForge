# rf-telescope

Telescope records application diagnostics and serves an operator dashboard.
Pulse summarizes retained application events over a selected time window.
Enable `distributed-pulse` for sampled aggregates and server metrics shared
between application instances.

## Mount an authorized dashboard

Open a SQLite database in an application-owned directory. Mount the request
watcher on application routes and the dashboard separately. The authorization
callback should check an identity established by your authentication layer.

```rust,no_run
use axum::{routing::get, Router};
use rf_telescope::{telescope_layer, Dashboard, Telescope};

#[derive(Clone)]
struct OperationsRole;

async fn router() -> anyhow::Result<Router> {
    let telescope = Telescope::new()
        .watch_requests()
        .retention_hours(24)
        .enabled_in_production(true)
        .with_sqlite("private/telescope.sqlite").await?;
    let dashboard = Dashboard::new(telescope.clone())
        .authorized(|request| request.extensions().get::<OperationsRole>().is_some());
    let application = Router::new()
        .route("/orders/{id}", get(|| async { "Order" }))
        .layer(telescope_layer(telescope));
    // Apply authenticated identity middleware to this merged router.
    Ok(application.nest("/operations", dashboard))
}
```

Production collection requires opt-in. The standalone `serve` helper binds
to loopback for local debugging. Mounting `Dashboard::authorized` places the
application's authorization check on the UI, script, and API endpoints.

The request watcher records route templates, status codes and latency.
Use the explicit query, exception, cache, job and mail watchers to record
events from an application service. Record tags as stable, non-sensitive labels.
The storage layer removes common credential keys, payloads, bodies and headers
recursively and replaces SQL binding values. Use sanitized inputs for free-form
SQL, message text and tags. Limit file and WAL access to the application account.

## History, filters and retention

Under the protected mount, the dashboard supports type and exact tag filtering,
pagination and entry details. The API uses the same rules:

| Route | Behavior |
| --- | --- |
| `GET /api/entries?tag=checkout&page=0&per_page=20` | List retained entries with an optional exact tag |
| `GET /api/requests` | List one type, also available for queries, exceptions, cache, jobs or mail |
| `GET /api/entry/{id}` | Read one retained record |
| `GET /api/stats` | Retained counts and process-local write failures |
| `GET /api/pulse?hours=6` | Count, failed events, slow events, measured count and total latency per type |

Pulse accepts windows of 1, 6, 24 or 168 hours, limited by the configured
retention and storage capacity. Slow events last at least 1 second or have
the query watcher's slow flag. Failed events include exceptions, server-side
HTTP errors, and failed jobs. The displayed average divides measured latency
by the measured count.

SQLite retains up to 10,000 entries. Restart the app with the same file to
preserve history. Writes and startup prune expired entries. Run
`run_retention_until` in an application task to clean up quiet deployments.
The in-memory backend is available for testing. Use `Storage::try_store` and
`try_prune` when callers need to handle storage errors directly.

[Laravel 13 Telescope](https://laravel.com/docs/13.x/telescope) ·
[Laravel 13 Pulse](https://laravel.com/docs/13.x/pulse)

## Distributed Pulse

Enable the `distributed-pulse` feature and share a PostgreSQL telemetry database
among application instances. Configure a stable node name for each server and
use the same retention across all instances. The application role needs to
create and migrate the Pulse tables at initialization and read, write and prune
their contents.

```rust,no_run
use rf_telescope::{pulse::{Pulse, Recorder}, Telescope};
use sqlx::PgPool;

async fn monitoring(pool: PgPool, node: String) -> anyhow::Result<(Telescope, Pulse)> {
    let pulse = Pulse::connect(pool, node).await?
        .sample_rate(Recorder::Requests, 0.1)?
        .ignore_route_prefixes(vec!["/health".to_owned()])
        .with_retention_hours(168)?;
    let telescope = Telescope::new()
        .enabled_in_production(true)
        .watch_requests()
        .with_distributed_pulse(pulse.clone());
    Ok((telescope, pulse))
}
```

Use `pulse.authorized_dashboard(check_operator)` to mount a separate Pulse
dashboard such as `/pulse`. The callback checks the application's authenticated
operator identity for the page, assets and metrics endpoint. The combined
Telescope dashboard can also display Pulse through its existing operator gate.

The dashboard shows per-route activity and slow requests, slow job types,
slow queries, exceptions, cache hit rates, queue lifecycle events, slow
outbound calls and server metrics. Cache hit rates use observed cache
lookups, excluding writes and other operations. Job pipeline columns count
observed events in the selected time window. CPU, memory and disk readings
are the latest observation for each reporting node and disk label.

With a sampling rate of 0.1, each accepted event contributes ten estimated
events. The API returns the observed count and an estimate flag. Set a rate
of zero to disable capture for that recorder. Configure slow thresholds
with `slow_threshold`, request-template overrides with
`slow_route_threshold`, and application-specific filters with `filter`.
The application middleware records requests by matched route template.
Telescope watchers record aggregate metrics by job type, queue, database
connection and cache driver. For a named query, call
`pulse.record(Recorder::Queries, query_name, measurement)` directly.

Wrap an outgoing call with `pulse.measure_outbound("warehouse", client_call)`
using a stable service name. Return an error from `client_call` for any HTTP
status you want counted as a failed call. The wrapper returns the
application's original result. Pulse labels should be bounded,
application-owned names. Full Telescope details stay in their own store.

Use `record_request_usage` or `record_job_usage` to opt in to actor-level usage
with application-assigned opaque UUIDs. Choose these IDs and decide when to
capture usage in application code. The dashboard displays the top ten
opaque IDs per usage metric directly.

Run `pulse.run_server_sampler(interval, shutdown)` from each measured node
and `telescope.run_retention_until(interval, shutdown)` on a scheduled
application instance. Configure `monitor_disk(label, absolute_path)` to measure
the volume containing a selected path. The dashboard exposes the supplied
label. Pulse keeps seven days by default and SQLite history retention is
configured separately. Use a dedicated telemetry pool and sampling for
high-throughput deployments.

[Laravel 13 Pulse storage, sampling and server metrics](https://laravel.com/docs/13.x/pulse)

### Redis stream ingestion

Enable `redis-pulse` to queue sampled events in a dedicated Redis 6.2+
connection. Give the producer and workers the same namespace and PostgreSQL
telemetry database. Grant the Redis identity access to those keys, the
consumer-group commands and the bounded ingestion scripts. The application should choose a separate connection
from its job queue. RustForge-created `rediss://` connections use verified
TLS 1.3 with pure ML-KEM-768. Cleartext remains available for loopback Redis.

```rust,no_run
use rf_telescope::pulse::{Pulse, RedisIngest, RedisIngestOptions};

async fn run_ingest(
    pulse: Pulse,
    redis_url: &str,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    let ingest = RedisIngest::connect(redis_url, "my-app", RedisIngestOptions::default()).await?;
    // In the application, attach ingest.clone() to Pulse with with_redis_ingest.
    // Start a worker with a Pulse handle connected to the same telemetry database.
    ingest.worker(pulse).run_until(shutdown, |error| eprintln!("Pulse ingestion: {error}")).await
}
```

The worker commits a receipt and its aggregate changes in the same PostgreSQL
transaction. It acknowledges and deletes Redis entries only after the commit.
`XAUTOCLAIM` recovers pending entries from stopped workers, including a stop
between SQL commit and Redis acknowledgement. Duplicate deliveries reuse the
same receipt. Configure Redis persistence to retain the buffer when Redis
itself restarts.

The Redis buffer has an explicit capacity. When full, `try_record` reports an
error and `record` increments its local error counter. Existing pending events
remain buffered. Workers discard expired entries, and PostgreSQL pruning
advances a shared watermark so a worker with an older configuration cannot
reinsert expired data. Treat the stream as application-owned storage and
leave trimming to the ingest worker. Retirement of an empty worker consumer
occurs on graceful shutdown.

Send `ingest.request_restart()` during deployment. Running workers in that
namespace exit after their current batch, and your process monitor starts
their replacements. `drain_once` is useful for scheduling and reports
commits, duplicates, expired events and malformed entries. The long-running
worker reports errors through a callback and retries recoverable failures.

[Laravel 13 Pulse Redis ingest and trimming](https://laravel.com/docs/13.x/pulse#redis-ingest)

## Verify

```sh
cargo test --locked -p rf-telescope
cargo test --locked -p rf-telescope --test operations_http
```

The HTTP integration suite binds a random loopback port and builds an isolated
temporary SQLite file. Both tests run on Windows and Linux without database
service variables or hosted services. The UI and API use the same operator gate.

To check the actual browser UI, set `RF_TELESCOPE_TEST_CHROME` to the local
Chrome executable. Run the opt-in browser test with a temporary browser
profile and loopback-only requests:

```sh
cargo test --locked -p rf-telescope --test operations_http chrome_loads -- --ignored
```

For the shared PostgreSQL workflow, set `RF_PULSE_TEST_POSTGRES_URL` to an empty
disposable database. In CI this can point to a PostgreSQL 16 service over
loopback. The test starts two applications and independent pools, checks
authorization across HTTP, observes real CPU and memory samples, reopens
the shared store, and verifies timed pruning.

```sh
cargo test --locked -p rf-telescope --features distributed-pulse
cargo test --locked -p rf-telescope --features distributed-pulse --test operations_http shared_pulse -- --ignored
```


For Redis delivery, set `RF_PULSE_TEST_REDIS_URL` and
`RF_PULSE_TEST_POSTGRES_URL` to native disposable loopback services. The
fixture marks entries pending under an abandoned consumer, forces a SQL
rollback, reclaims the batch, checks deduplication and replays an event
beyond the persisted retention watermark.

```sh
cargo test --locked -p rf-telescope --features redis-pulse --test pulse_redis -- --ignored
cargo test --locked -p rf-telescope --features distributed-pulse --test operations_http pulse_cards -- --ignored
```

### Observe application operations

Call `Telescope::observe(operation, future, classify)` at an outbound HTTP
client, authorization gate, process command, scheduled task or Redis boundary.
The wrapper preserves the future's result and records a bounded static label,
elapsed time, outcome and optional HTTP status. Pass a service alias,
permission, command name or task identifier from application code. The wrapper
does not capture credentials, URLs, request or response bodies, Redis
arguments, command output or policy errors.

The authorized dashboard includes `http-client`, `gates`, `commands`,
`schedules` and `redis` filters. The same names work under `/api/{kind}`.
An attached distributed Pulse also aggregates HTTP client entries by service
alias. Use a single instrumentation boundary per call when choosing between
`observe` and Pulse's `measure_outbound`.

```sh
cargo test --locked -p rf-telescope --all-features --test operations_http watched_outbound_operations_and_gates
```


### Runtime watchers and operator scopes

Enable `runtime-watchers` to observe RustForge events, Redis-backed job batches,
notifications, model transactions, tracing and rendered views.

- Use `Telescope::dispatch_event` and `Telescope::notify` at typed dispatch
  boundaries. The original event result and per-channel notification report
  remain available to the caller.
- Use `Telescope::{dispatch_batch,refresh_batch}` around your queue producer
  and worker acknowledgements. Batch samples read actual Redis status and
  counters. The application or worker supplies completion and failure
  acknowledgements to the batch.
- Run the `RuntimeWriter` returned by `Telescope::runtime_events` in an
  application task. Connect the accompanying `RuntimeSink` to the tracing
  subscriber, view renderer and ORM facade mutation code. The writer drains
  accepted events on normal shutdown. Inspect `RuntimeSink::dropped` to
  monitor buffer saturation and a closed writer.
- Pass only static application labels. A JSON dump records its top-level kind
  and size for arrays or objects. A log records an allowlisted callsite target
  and severity. A committed model mutation records its model label and
  operation. Notification telemetry records channel outcomes and view
  telemetry records the template label and elapsed time.

Use `Dashboard::authorized_types` for a read role that can see selected
watchers. Lists, counts, pagination and detail URLs apply the same category
scope. Use `Dashboard::authorized` for an operator role that can inspect all
watchers and Pulse aggregate data.

```sh
# RF_TELESCOPE_TEST_REDIS_URL points to a fresh disposable Redis instance.
cargo test --locked -p rf-telescope --all-features --test runtime_watchers -- --include-ignored
# RF_TELESCOPE_TEST_CHROME points to an existing Chrome executable.
cargo test --locked -p rf-telescope --all-features --test operations_http chrome_loads -- --ignored
```
