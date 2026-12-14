# rf-queue

The [`rf::Jobs` facade](../rf/src/jobs.rs) uses this crate for dispatch
and worker queues. The default memory queue is process-local. For durable
work, see [queue drivers and recovery](../../docs/PRODUCTION_BACKENDS.md#queue-migration).
Use [`TransactionalQueue`](../../docs/PRODUCTION_BACKENDS.md#transactional-queue)
to commit jobs and application data together.

The separate [rf-jobs](../rf-jobs/README.md) crate provides a Redis-backed
scheduler, batches and chains. It uses a different job trait.

## Run a worker locally

From the workspace root, run the [offline example](../../examples/jobs-offline/src/main.rs).
It submits two uploads and runs the handlers on a memory queue.

```sh
cargo run --locked -p jobs-offline
```

For applications depending on `rf`, start with the
[complete job definition](../../docs/wiki/Laravel-Syntax.md#queue-and-background-jobs).
Given the `Count` job in that example, a controller and a worker can share
the same process-wide driver.

```rust
use rf::prelude::*;

#[auto_await]
async fn submit() -> AppResult<String> {
    Jobs::dispatch(Count(1))
}

async fn run_once() -> Result<bool, QueueError> {
    let worker = Worker::new(Jobs::queue()).register::<Count>();
    worker.work_once().await
}
```

Submission returns a job ID. It takes a worker to execute the handler.
A call to `work_once` returns `Ok(false)` when no job is ready. A processed
job can be retried or recorded as failed, so `Ok(true)` alone cannot
confirm delivery. Propagate backend errors to the supervisor.

### Choosing the API

| Import | Usage |
| --- | --- |
| `rf::prelude::Jobs` | Use `Jobs::dispatch(job)?` in an RF controller or `Jobs::dispatch(job).await?` in plain async Rust. Errors use `AppResult`. |
| `rf_queue::Jobs` | Use `dispatch_async(job).await?` for a typed `QueueError`. The synchronous `dispatch(job)` waits for submission. |
| `rf_queue::Worker` | Register every job type handled by this worker. Set queue names with `queues` and the task count with `concurrency`. |

At startup call `Jobs::set_queue` before creating the worker. Configure
both producers and consumers if they run in separate processes. For
graceful shutdown, await `worker.run_until(shutdown)` where the shutdown
future resolves to `()`. The [worker](src/worker.rs) finishes current
reservations and propagates errors from the queue.

### Drivers

| Driver | Feature | Operating notes |
| --- | --- | --- |
| `MemoryQueue` | Default | For local execution and tests. Pending jobs disappear on exit. |
| [DatabaseQueue](../../docs/PRODUCTION_BACKENDS.md#database-queue) | `rf/database-queue` or `rf-queue/database` | Separate job tables. Rehearse reservation recovery before running workers. |
| [RedisQueue](../../docs/PRODUCTION_BACKENDS.md#redis-queue) | `rf-queue/redis-backend` | Configure Redis persistence and allow the delayed job promotion script. |
| [SqsQueue](../../docs/PRODUCTION_BACKENDS.md#amazon-sqs) | `rf/sqs-queue` or `rf-queue/sqs` | Configure the same standard queue URL on both sides. Review terminal failure handling. |

Store a durable business identifier with each job and make handlers safe to
run more than once. For example, a worker can deliver a message and exit
before acknowledging the job. The [recovery tests](../../docs/PRODUCTION_READINESS.md#local-verification)
cover that sequence for the reference application's SQL queue.

## Tests

```sh
cargo test --locked -p rf-queue --lib --test worker_depth
cargo test --locked -p rf-queue --features database --test database_retry
cargo test --locked -p rf --test facade_jobs --test transactional_queue
```

Run [service tests](../../docs/PRODUCTION_BACKENDS.md#local-integration-services)
with a temporary Redis instance for delayed jobs and reconnection.
