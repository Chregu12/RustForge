# rf-scheduler

RustForge's Tokio task scheduler supports UTC cron expressions and daily, weekly, and hourly shortcuts. A task implements `Task::run` and supplies a stable name with `Task::name`.

`Scheduler::new()` keeps overlap protection in the current scheduler instance. Tasks skip overlapping occurrences by default. Use `TaskBuilder::without_overlapping()` to opt a task in explicitly, or `allow_overlapping()` to opt it out. A builder's `name` overrides the task's name for overlap protection and observability.

## Register and run tasks

Register tasks with `schedule` or a builder during application boot. Registration validates configuration and stores the task. It does not call its handler or its conditions.

Call `scheduler.run_due().await?` to evaluate the current UTC time once and wait for its due occurrences. Results identify the task name, scheduled UTC time, and outcome. An occurrence can complete, fail, or be skipped due to conditions, an overlap, or a Redis claim unavailable on this worker. Each call returns an empty list when no task is due. Call `start_until` for continuous execution and a shutdown signal. It logs the same outcomes. Use `every_second()` or `every_seconds(n)` to schedule sub-minute tasks. The interval must divide 60 evenly.

A task that only runs at second zero is eligible throughout its matching UTC minute, including when the scheduler starts after second zero. A new scheduler does not replay earlier minutes. When a running scheduler misses several sub-minute slots, it considers only the most recent one within 60 seconds. Each occurrence gets one attempt per scheduler instance. A skip, failure, or backwards clock change does not rerun the same occurrence. Later occurrences remain eligible.

Use `when` for a condition that must be true and `skip` for a condition that rules out a due occurrence. Conditions run only for due tasks, before Redis coordination. All conditions must permit execution. A condition panic is reported as a task failure. The `between` modifier filters in UTC, accepts hours or `HH:MM`, and supports windows across midnight. It preserves the originally configured cron cadence.

Five-field schedules use weekday numbers 0 or 7 for Sunday and 1 through 6 for Monday through Saturday. Six-field schedules begin with seconds and use the underlying `cron` crate's weekday numbering, where 1 is Sunday. Weekday names work in both forms. When a schedule restricts both day of month and weekday, both conditions must match.

The registration, minute-based evaluation, conditions, and sub-minute intervals follow the corresponding Laravel scheduler concepts. `run_due` handles one evaluation. Use `start_until` to continue repeating tasks during the minute. [Laravel 13 task scheduling](https://laravel.com/docs/13.x/scheduling)

For a once-per-minute cron entry, call `run_minute_until(shutdown)`. An
invocation with eligible sub-minute tasks keeps evaluating until the current
UTC minute ends, then waits for already-running tasks. If the supplied shutdown
signal resolves first, the scheduler stops launching tasks, cancels active
async callbacks, and waits for scheduler leases to be released. Use `start_until` for
a continuous foreground scheduler and `run_due` for an immediate evaluation.

`TaskBuilder::before`, `after`, `on_success`, and `on_failure` accept async
callbacks that receive the occurrence's UTC timestamp. Before callbacks run in
registration order, followed by the task and its after callbacks. A failed
before callback skips the task body and still runs the after and failure stages.
The same overlap lease covers the task and callbacks. Skipped tasks run no
callbacks. Cancellation drops active work and skips callbacks that have not
started.

## Inspect the next run

`Scheduler::tasks()` lists registered tasks and their next cron occurrence.
Use `tasks_at(instant)` to predict from a supplied UTC clock. The timestamp
is strictly after the supplied instant and includes the task's local
offset. A skipped daylight-saving hour has no occurrence. In a repeated
hour, each offset has its own occurrence. A schedule whose allowed years
are exhausted has no next run.

The list describes cron times. Runtime conditions, Redis coordination,
and overlap checks are evaluated when a task becomes due. The generated
Forge application's `schedule:list` and `schedule:list --json` expose this
snapshot. [Laravel 13 scheduler list and time zones](https://laravel.com/docs/13.x/scheduling)

## Operator control and process trees

`start_controlled_until` and `run_minute_controlled_until` accept the
application's current pause state. A pause skips new occurrences, with an
exception for tasks registered with `TaskBuilder::even_when_paused()`.
Resolving the shutdown future cancels in-flight cooperative futures and
drains scheduler leases.

Enable `process-tasks` to use `process_task::ProcessTask` with a factory
that returns a fresh argument-safe `Process` at every run. Scheduled
executables run with Unix process group or Windows Job Object ownership.
An interrupt tears down the managed tree. Programs that detach themselves
use their own process supervisor.

## Coordinate multiple scheduler workers with Redis

Enable the optional `redis-locks` feature.

```toml
[dependencies]
rf-scheduler = { path = "extensions/rf-scheduler", features = ["redis-locks"] }
```

Use the same Redis server, logical database, namespace, and task names on all replicas. Supply the connection URL through your application's configuration. The client supports TLS with `rediss://`.

```rust
use rf_scheduler::{RedisLockConfig, Scheduler};

let scheduler = Scheduler::new()
    .with_redis_locking(&redis_url, RedisLockConfig::new("production:billing"))
    .await?;

scheduler
    .schedule_builder()
    .name("send-daily-invoices")
    .daily()
    .at("02:00")
    .on_one_server()
    .without_overlapping()
    .schedule(&scheduler, SendDailyInvoices)
    .await?;

scheduler.start_until(shutdown_signal()).await?;
```

- `on_one_server()` requires configured Redis. Redis admits at most one launch for a given task name and UTC occurrence. It remembers the claim for 24 hours and rejects occurrences more than 60 seconds behind or three seconds ahead of the Redis clock. Keep the workers' clocks synchronized. An occurrence stays claimed if its task fails or is skipped because an earlier run still holds the overlap lease.
- With Redis configured, `without_overlapping()` applies across workers. The owner renews the overlap lease every third of its duration. The default is 30 seconds. Set a longer duration with `RedisLockConfig::with_lease_ttl` if workers can pause for an extended period. Without `on_one_server()`, separate workers can still run the same occurrence one after another.
- If coordination fails, the scheduler skips the occurrence. If a task loses its lease, the scheduler drops its future and logs the error. `start_until` stops accepting new tasks, cancels in-flight futures, and waits for lock cleanup. If a worker exits before cleanup, Redis expires its lease. The scheduler can cancel cooperative async work. Give detached operations and external side effects their own idempotency or fencing.
- Every launch requires the shared Redis state to survive through its claim window. Use a Redis configuration that does not evict scheduler keys. Redis failover or state loss can allow another worker to claim the same occurrence. A crash after the claim can leave an occurrence without a successful execution. The coordination protocol targets one shared Redis primary.

## Verification

Provide a disposable Redis and set `RF_SCHEDULER_TEST_REDIS_URL` to its URL. Run the suite with `cargo test --locked -p rf-scheduler --all-features --lib -- --include-ignored`. The Redis tests require the URL and perform real backend operations.

This crate is licensed under MIT OR Apache-2.0.

Set `schedule_builder().timezone("Europe/Zurich")` or call `schedule_in`
to evaluate cron fields in an IANA timezone. The builder's `between` window
uses the same timezone. Outcomes and Redis occurrence keys stay in UTC.
Spring-forward times that do not occur are skipped. A repeated local time
can run in both UTC slots during fall-back. When the job must run only once
per local date, give the job a durable local-date guard.


## TLS transport

Redis scheduler locks use verified TLS 1.3 with pure ML-KEM768 for
`rediss://`. Use `SSL_CERT_FILE` for a private CA or load it in the platform
trust store. Plain TCP connections are available to loopback services.
