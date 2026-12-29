# rf-horizon

Run RustForge Redis queue workers and inspect their live status. The extension also contains dashboard and queue-management APIs.

## Run a Redis supervisor

Use `rf_queue::RedisQueue` in producers with the same queue names and Redis prefix. Implement `rf_queue::Job` for your handlers and register them when you start the supervisor.

```rust
use crate::{auth::HorizonOperator, jobs::BuildReport};
use rf_horizon::{Horizon, RedisSupervisor, RedisSupervisorOptions, Supervisor};
use std::time::Duration;

async fn run_reports() -> anyhow::Result<()> {
    let config = Supervisor::new("reports", "reports")
        .min_processes(2)
        .tries(3)
        .timeout(45);
    let options = RedisSupervisorOptions {
        reservation_timeout: Duration::from_secs(75),
        shutdown_timeout: Duration::from_secs(60),
        ..Default::default()
    };
    let url = std::env::var("QUEUE_REDIS_URL")?;
    let supervisor = RedisSupervisor::connect(config, &url, "myapp", options).await?;

    let horizon = Horizon::builder().redis_supervisor(supervisor.clone())?.build();
    let _status_router = horizon.runtime_routes(|request| {
        request.extensions().get::<HorizonOperator>().is_some()
    });

    supervisor.run_until(
        |worker| worker.register::<BuildReport>(),
        async { let _ = tokio::signal::ctrl_c().await; },
    ).await
}
```

Supply your own `BuildReport` job and authenticated `HorizonOperator` principal. Mount the status router behind application authentication that installs that verified principal. The gate checks every request to `GET /horizon/api/runtime/supervisors`. It returns HTTP 403 when access is denied. Status includes the lifecycle phase, real reserved job IDs and types, and outcomes recorded by the backend. Acknowledged retries count as failed attempts. Local operators can call `request_stop()` on the supervisor handle.

Use the application's shutdown signal in deployments and include SIGTERM. On shutdown, workers stop taking new reservations and finish their handlers and acknowledgements within `shutdown_timeout`. A deadline expiry aborts the remaining async tasks and records `timed_out`. Redis reclaims abandoned receipts when their leases expire. The Tokio executor must stay responsive for these deadlines. Use a separate process for handlers that can block the executor. Set the drain deadline above the worker timeout plus Redis acknowledgement time for normal deployments. Size Redis visibility for a complete handler execution and acknowledgement. Use idempotent handlers for jobs that can be redelivered. [Laravel 13 Horizon job timeout](https://laravel.com/docs/13.x/horizon#job-timeout)

Start `run_until` again after the previous run has returned, or let your process monitor restart the application. The default single-queue runtime starts with `min_processes` workers. Add a pool policy to manage multiple queues or recycle workers. Work and retries persist in Redis. Worker status and counters belong to the current or most recent local run. Enable `redis-tls` for `rediss://`. [Laravel 13 Horizon deployment](https://laravel.com/docs/13.x/horizon#deploying-horizon)

Mount the operator routes to authorize status reads and worker commands. Each runtime controls the workers owned by that application replica. [Laravel 13 Horizon dashboard authorization](https://laravel.com/docs/13.x/horizon#dashboard-authorization)

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
rf-horizon = "0.1"
```

## Quick Start

### Legacy dashboard

Mount the legacy router in an application that authenticates its operators:

```rust
use rf_horizon::{routes_with_gate, AppState, Horizon, LegacyGate};
use rf_jobs::QueueManager;

#[derive(Clone)]
struct HorizonOperator;

async fn legacy_dashboard(queues: QueueManager) -> anyhow::Result<axum::Router> {
    let gate = LegacyGate::new(|request| {
        request.extensions().get::<HorizonOperator>().is_some()
    })
    .with_browser_origin("https://operations.example.com")?;
    Ok(routes_with_gate(AppState::new(Horizon::new(), queues), gate))
}
```

Authentication middleware should install the verified operator before the gate runs.
The same gate checks the dashboard pages, JSON endpoints, and WebSocket upgrade.
If the request carries an `Origin` header, it must match the configured public
origin exactly. Browser clients must use that origin. Write operations also
require `X-RustForge-Horizon-Intent: write`. Server clients without an Origin
header still need the operator gate and write intent. Keep the dashboard on a
trusted origin and retain your application's authorization policy for destructive
operations.

Use `Dashboard::router_with_gate` for the separate read-only view of state
explicitly recorded in a `Horizon` instance. For standalone operation, use
`serve_with_gate` or `serve_with_queue_manager_and_gate`. The ungated router
constructors and direct legacy WebSocket handler deny access. The ungated serve
methods return an error before binding a listener.

### Job Batching

Execute multiple related jobs and track their progress:

```rust
use rf_horizon::Batch;
use std::sync::Arc;

let batch = Batch::new("import-users")
    .jobs(vec![
        Arc::new(ImportUserJob::new(chunk1)),
        Arc::new(ImportUserJob::new(chunk2)),
        Arc::new(ImportUserJob::new(chunk3)),
    ])
    .then(|batch| {
        log::info!("All jobs completed!");
    })
    .catch(|batch, failed_job| {
        log::error!("Job failed: {:?}", failed_job);
    })
    .dispatch().await?;

// Check batch progress
let progress = batch.progress().await?; // => 0.66 (66%)
```

### Job Chaining

Execute jobs in sequence:

```rust
use rf_horizon::Chain;

Chain::new()
    .job(Arc::new(ProcessPaymentJob::new(payment_id)))
    .then(Arc::new(SendReceiptJob::new(user_id)))
    .then(Arc::new(UpdateAnalyticsJob::new()))
    .dispatch().await?;
```

### Failed Job Management

```rust
use rf_horizon::FailedJobHandler;

let handler = FailedJobHandler::new()
    .with_retry_strategy(RetryStrategy::Exponential {
        base_delay_seconds: 60
    })
    .with_max_retries(3);

// Retry specific failed job
handler.retry(job_id).await?;

// Retry all failed jobs for a queue
handler.retry_all("emails").await?;

// Delete old failed jobs
handler.prune(older_than_days = 30).await?;
```

### Queue metrics and scheduled snapshots

Mount `Horizon::runtime_operator_routes` or `routes_with_gate` to publish
the supervisor's live metrics and durable snapshots. In the legacy
dashboard, select **Metrics** on a Redis supervisor and filter its samples
by queue or job type. Queue metrics report the ready backlog from Redis and
in-flight work in that supervisor's local pool. A fixed-priority worker
contributes to the queue it actually reserved. Job metrics group active work,
completions, retries, terminal failures and average acknowledgement duration
by the recorded job type.

`RedisSupervisor::queue_metrics` reports counts and average successful
runtime from the last 500 acknowledged attempts in the preceding 24 hours.
Throughput counts successes recorded within the preceding minute of that
retained history. Retrying attempts stay in job history. The wait average
uses first attempts, measured from the scheduled eligibility time or dispatch
time to reservation. Legacy history without wait measurements is omitted
from that average. Multiple supervisors can report the same Redis backlog.
Worker counts and attempt history are scoped to each supervisor.

Schedule `capture_queue_snapshot` and `capture_job_snapshot` in one
designated process per supervisor at the interval you want to visualize.
Each has an independent nonzero retention limit of up to 10,000 samples.

```rust,no_run
use rf_horizon::RedisSupervisor;
use std::num::NonZeroUsize;

async fn capture_five_minute_sample(supervisor: &RedisSupervisor) -> anyhow::Result<()> {
    let retain = NonZeroUsize::new(24).unwrap();
    supervisor.capture_queue_snapshot(retain).await?;
    supervisor.capture_job_snapshot(retain).await?;
    Ok(())
}
```

For example, schedule the function every five minutes to retain the most
recent two hours with a limit of 24. Use the same Redis database, prefix
and supervisor name after restarting. `queue_snapshots` and `job_snapshots`
return newest publications first. `clear_queue_snapshots` and
`clear_job_snapshots` remove their respective series. Individual attempt
history has its own retention and remains available.
[Laravel 13 Horizon metrics](https://laravel.com/docs/13.x/horizon#metrics)

In synchronous integrations, attach one source with
`HorizonFacade::use_redis_supervisor` or `HorizonFacade::use_metrics_collector`.
`try_queue_metrics` reports Redis failures and returns `None` for unknown queues
or an unconfigured facade. `capture_metrics_snapshot` samples the same source
into the facade's bounded, process-local `SnapshotStore`. In Tokio
applications, prefer the asynchronous supervisor methods.

## Legacy queue endpoints

- `GET /horizon/api/jobs` and `GET /horizon/api/jobs/pending` return Ready-list
  metadata for one monitored queue. Use `queue` to select it or omit it for the
  first configured queue. Ready-list entries are in dequeue order. The lists
  describe the base ready queue, excluding reserved, delayed and priority queues.
- `GET /horizon/api/failed` lists failures in storage order on the selected
  queue-manager connection. `GET /horizon/api/failed/{id}` returns one failed
  record. Failed operations apply to that connection's failed-job list.
  Responses exclude job data and failure details.
- Both lists use one-based `page` (default 1). Set `per_page` to a value
  from 1 to 100 (default 20). Responses include `jobs`, `total`,
  `page`, `per_page`, and `total_pages`. A valid page past the end has no jobs.
  Queue and page validation precede reads from Redis.
- `GET /horizon/api/stats`, `GET /horizon/api/workload`,
  `GET /horizon/api/metrics/{queue}`, and the WebSocket report current ready
  depths. Backend errors return an error status instead of zero.
- `POST /horizon/api/failed/{id}/retry` and its `/api/jobs/{id}/retry` alias
  retry a failed job. Redis 7 or newer is required for atomic retry.
  `DELETE /horizon/api/failed/{id}` forgets a failed job.
  `DELETE /horizon/api/failed` clears the failed-job list.
- `POST /horizon/api/failed/batch-retry` and
  `DELETE /horizon/api/failed/batch-delete` accept 1 to 100 IDs. The response reports
  completed operations and failures. A batch with any failure returns a non-2xx
  status, and each successful ID stays applied.

### Recorded telemetry

Configure a collector with `Horizon::builder().queue_manager(manager)`, then
start the collector and report job lifecycle and worker events from the
application. `GET /horizon/api/metrics` returns recorded success/failure
counts, the number of workers currently processing a job, observed
completion throughput and the average successful job runtime. `/horizon/api/jobs/recent` and
`/horizon/api/jobs/completed` show up to 100 matching records from the
collector's last 1,000 job starts. `GET /horizon/api/jobs/{id}` returns the
newest retained record for that ID. These endpoints return 503 when a collector
is absent. The detail endpoint returns 404 when the retained history has no
matching monitored job. Collector state belongs to the current process.

The legacy `/horizon/api/workers` and `/horizon/api/monitoring` endpoints use
recorded workers and attached Redis supervisors for monitored queues. They
return 503 if neither source is configured. The legacy
`/horizon/api/supervisors` and `/horizon/api/supervisors/{name}` endpoints
report the attached, monitored Redis supervisors. These worker views label
their sources and omit unmeasured process metrics. The independently gated
`runtime_routes` remains available for supervisor status.

Tag search, arbitrary job deletion, retry-all, and legacy master-process
discovery return 501.

## Testing

```bash
cargo test -p rf-horizon
```

The runtime integration tests require a disposable Redis instance. Set `RF_HORIZON_TEST_REDIS_URL` to its URL and run:

```bash
cargo test --locked -p rf-horizon --lib --tests -- --include-ignored
```

Redis tests cover authorized HTTP and WebSocket access, graceful stop and restart, retry limits and forced shutdown with lease recovery.

## License

MIT OR Apache-2.0

## Operate a Redis supervisor

Register a `RedisSupervisor` with `Horizon::builder().redis_supervisor(...)` and
launch `run_until` with the application's handler registration function.
`routes_with_gate` mounts the runtime controls in the dashboard. To mount
only the runtime API, use `Horizon::runtime_operator_routes`.

The Redis Supervisors panel shows the live state, configured attempt limit,
and recent execution history. Pause stops new reservations, while in-flight
jobs and reservations continue through acknowledgement. Resume reopens polling.
Terminate drains the active run up to the configured shutdown deadline. Start
another run from the application's process manager or supervision task.

Under `/horizon/api/runtime`, authenticated operators can use:

| Request | Purpose |
| --- | --- |
| `GET /supervisors` | Read status, live workers, limits and history health |
| `POST /supervisors/{name}/pause` | Stop accepting new reservations |
| `POST /supervisors/{name}/resume` | Reopen reservations |
| `POST /supervisors/{name}/maintenance-on` | Suspend reservations for pools that respect maintenance |
| `POST /supervisors/{name}/maintenance-off` | Reopen reservations unless the supervisor is paused |
| `POST /supervisors/{name}/rebalance` | Request an automatic allocation update, subject to cooldown |
| `POST /supervisors/{name}/terminate` | Request a graceful stop |
| `GET /history/{name}` | Read attempts using optional `outcome` and `limit` filters |
| `GET /history/{name}/{id}` | Read retained attempt details for one job |
| `GET /metrics/{name}` | Read outcome counts and average attempt duration |
| `GET /queue-metrics/{name}` | Read live queue backlog, in-flight work, throughput and wait/runtime averages |
| `GET /queue-snapshots/{name}` | Read retained snapshots newest first. `limit` defaults to 24 and accepts 1 to 200 |
| `GET /job-metrics/{name}` | Read live in-flight work and acknowledged attempts grouped by job type |
| `GET /job-snapshots/{name}` | Read retained job-type snapshots with the same `limit` behavior |

Writes require `X-RustForge-Horizon-Intent: write`. Configure the exact public
browser origin with `LegacyGate::with_browser_origin` for dashboard actions.
The worker's configured max attempts and job timeout apply even when a
handler's job metadata allows higher limits. Retried jobs retain their queue
driver backoff configuration.

### Allocate workers across queues

```rust,no_run
use rf_horizon::{BalanceStrategy, RedisSupervisor, RedisSupervisorOptions, Supervisor, WorkerPoolPolicy};
use std::time::Duration;

async fn workers(url: &str) -> anyhow::Result<RedisSupervisor> {
    let mut config = Supervisor::new("orders", "priority")
        .balance_strategy(BalanceStrategy::Auto)
        .min_processes(1)
        .max_processes(6)
        .balance_cooldown(3);
    config.balance_max_shift = 1;
    RedisSupervisor::connect(config, url, "orders", RedisSupervisorOptions::default())
        .await?
        .with_pool_policy(WorkerPoolPolicy {
            queues: vec!["priority".into(), "batch".into()],
            scale_by_runtime: true,
            max_jobs: Some(1_000),
            max_runtime: Some(Duration::from_secs(3_600)),
            ..Default::default()
        })
}
```

`Auto` reserves the configured minimum per queue and can add workers for Redis
backlog within the pool-wide maximum. By default it weights by queued jobs.
With `scale_by_runtime` it multiplies backlog by observed average attempt
duration. Scaling honors the maximum movement and cooldown. Retirement
lets active handlers acknowledge their attempts before stopping the worker.
`Simple` distributes an explicitly configured multi-queue pool evenly.
`Fixed` polls queues in configured order in each worker. Set
`max_processes` to zero to disable a pool.

Use `set_maintenance` from your deployment controller. Set
`force_during_maintenance` for a pool that must keep reserving. The separate
operator pause still stops that pool. `max_jobs` and `max_runtime` recycle
workers at the next safe boundary.

For a job that needs OS process isolation, register an application-controlled
absolute executable with `ProcessJob::new(path, timeout, max_input_bytes)`.
Pass `|worker| process_job.clone().register::<BuildReport>(worker)` to
`run_until`. The process receives typed JSON through stdin, starts with a
cleared environment and has a bounded deadline. Its exit status controls
normal acknowledgement and retry. Cancellation terminates the Unix process
group or Windows Job Object. Configure memory and CPU quotas and scheduling
priority in the deployment's OS supervisor for resource isolation.

[Laravel 13 Horizon worker balancing and scaling](https://laravel.com/docs/13.x/horizon#balancing-strategies)

The history retains up to 500 attempts for 24 hours in Redis for each
supervisor and queue prefix. It includes metadata and outcome classes.
The worker records it after acknowledgement and surfaces telemetry write
errors in `history_error`, so telemetry storage failure does not result in
re-executing an acknowledged job. Reuse the same prefix and supervisor name
across app restarts. Redis should retain its own data if its process restarts.

[Laravel 13 Horizon](https://laravel.com/docs/13.x/horizon)

### Run isolated service tests in CI

Set `RF_HORIZON_TEST_REDIS_URL` to a disposable Redis instance reachable by the
test process. The test assigns unique Redis key prefixes and binds its HTTP
server to a random loopback port.

```sh
cargo test --locked -p rf-horizon
cargo test --locked -p rf-horizon --test redis_supervisor -- --ignored
```

The runtime TCP tests check authorization, write intent, pause, resume,
maintenance, automatic rebalancing, worker recycling, child-process deadlines,
drain, retry limits, facade metrics, independent Redis queue and job snapshot
retention, and replay after reopening the supervisor. The same fixture variables apply on Windows and Linux.

The full legacy integration suite also needs `RF_HORIZON_TEST_LEGACY_REDIS_URL`
pointing to a separate empty disposable loopback Redis database. With both URLs
set, run `cargo test --locked -p rf-horizon --lib --tests -- --include-ignored`.

## Redis TLS

The queue backend and durable attempt history use verified TLS 1.3 with
pure ML-KEM768 for `rediss://`. Use the platform trust store or
`SSL_CERT_FILE` for a private CA. Plain Redis URLs accept loopback services.

### Queue wait alerts and fleet operations

Schedule `RedisSupervisor::poll_wait_alert("orders", None, cooldown)` in an
application monitor. The default threshold is 60 seconds. Pass a queue-specific
`Duration` or zero to disable it. The ready queue's oldest job supplies the age.
A Redis cooldown keyed by queue prefix and queue name gives one eligible
observation across replicas. Route the returned metadata through the
application's notification system. Keep receiver delivery retries separate from
the observation cooldown.

Run `SupervisorFleet::serve_until(replica_name, supervisor, shutdown)`
alongside each supervisor and use the same fleet namespace in the operator
process. Each registration identifies one process incarnation. Redis expires
its liveness after ten seconds if heartbeats stop. Commands are targeted and
there is one pending slot per replica. Acknowledgements are available for a
minute. Graceful termination acknowledges acceptance before the worker drain
finishes. A restart requires a fresh registration and old commands expire.

Mount `SupervisorFleet::operator_routes(gate)` behind application
authentication. The gate expects verified operator identity and requires
`X-RustForge-Horizon-Intent: write` for POST. The API exposes:

| Endpoint | Operation |
| --- | --- |
| `GET /horizon/api/fleet/replicas` | List live replica names, supervisor names, phases and incarnation IDs |
| `POST /horizon/api/fleet/replicas/{id}/commands` | Send a JSON string command such as `"pause"` and receive a receipt ID |
| `GET /horizon/api/fleet/commands/{id}` | Read `true` for accepted, `false` for rejected, or `null` while unobserved or expired |

Commands are `pause`, `resume`, `rebalance`, `terminate`,
`enter_maintenance` and `exit_maintenance`. Configure Redis persistence
and ACLs for application and operator connections. `rediss://` requires a
verified pure ML-KEM-768 TLS peer. Fleet commands act on the registered Rust
supervisor and the deployment controls OS resources and process restart.

```sh
# Set RF_HORIZON_TEST_REDIS_URL to an isolated Redis instance.
cargo test --locked -p rf-horizon --test redis_supervisor -- --include-ignored
```
