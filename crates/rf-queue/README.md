# rf-queue

Dispatch serializable Rust jobs using the `Jobs` facade or a specific
`Queue`. A `Worker` registers each concrete job type and executes it.
This is the queue API re-exported by `rf`. The separate [rf-jobs](../rf-jobs)
package has a different registry and payload format. Use the same package
in the producer and its consumers.

## Run a job

For an application next to a RustForge checkout, add these dependencies.

```toml
[dependencies]
rf-queue = { path = "../RustForge/crates/rf-queue" }
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

The following program routes a job and executes its handler in memory.
The dispatch call returns a job ID. The handler runs when the worker
reserves the job.

```rust
use rf_queue::{async_trait::async_trait, Job, Jobs, MemoryQueue, Queue, QueueResult, Worker};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, Deserialize)]
struct Receipt { order_id: u64 }

#[async_trait]
impl Job for Receipt {
    fn job_type(&self) -> &'static str { "receipt" }

    async fn handle(&self) -> QueueResult<()> {
        println!("Preparing a receipt for order {}", self.order_id);
        Ok(())
    }
}

#[tokio::main]
async fn main() -> QueueResult<()> {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::set_queue(queue.clone());
    Jobs::route::<Receipt>("billing")?;
    let id = Jobs::dispatch(Receipt { order_id: 42 })?;
    assert!(!id.is_empty());
    assert_eq!(queue.size("billing").await?, 1);

    let worker = Worker::new(queue.clone())
        .queues(vec!["billing".into()])
        .register::<Receipt>();
    assert!(worker.work_once().await?);
    assert!(!worker.work_once().await?);
    assert!(queue.failed().await?.is_empty());
    Ok(())
}
```

## Pick a destination

Configure the process-wide registry at startup. Without configuration
the default connection uses `MemoryQueue`. Jobs in memory disappear when
that process stops.

- `Jobs::route::<Receipt>("billing")` selects a queue on the default driver.
- `Jobs::register_connection` and `Jobs::route_to` select named drivers.
  Routes for concrete types take precedence over `Job::routing_groups`.
- `Jobs::forward` redirects new dispatches. Existing records stay in place.
- `Jobs::dispatch_on` and `Jobs::dispatch_later_on` override the route for a
  single job. `Jobs::dispatch_later` schedules a delay on the routed driver.
- `job.dispatch(&queue).await` sends a job directly to a driver, bypassing
  the routing table. For synchronous callers, use `dispatch`,
  `dispatch_later` or `QueueFacade`. Synchronous dispatch waits for the
  enqueue operation and blocks the calling thread.

The [routing tests](tests/class_routing.rs) exercise precedence.
The registered type is part of the serialized handler key. Drain or
migrate old payloads if you rename a Rust job type or move it to a new
module. Use `JobMetadata::new` to create metadata.

## Dispatch after a database commit

The `rf` facade enables this API. For a standalone `rf-queue` dependency
enable its `after-commit` feature and use `rf_orm::DB` in the producer.

```rust
# #[cfg(feature = "after-commit")]
# async fn example<J: rf_queue::Job>(receipt: J) -> Result<(), Box<dyn std::error::Error>> {
use rf_orm::DB;
use rf_queue::Jobs;

let dispatch = DB::transaction(|| async {
    DB::insert("INSERT INTO invoices (id) VALUES (?)", &[27.into()])?;
    Jobs::dispatch_after_commit(receipt).map_err(|e| e.to_string())
}).await?;

let queue_id = dispatch.into_result()?;
println!("Queued receipt {queue_id}");
# Ok(())
# }
```

`job.dispatch_after_commit()` is the equivalent method on a job. Both
serialize the payload and resolve the destination at registration time.
The driver push runs synchronously after the outer commit, or immediately
outside a transaction. `dispatch.id()` identifies the application job.
The queue driver can return its own identifier.

Consume the dispatch receipt after the outer transaction returns.
`CommitDispatchError::Pending` means the caller checked too early.
`Discarded` means the callback was dropped, for example on rollback.
`Failed` carries the queue error. The write has already committed when
a post-commit push fails. Retry delivery using an idempotency key so the
business write is performed once. For crash recovery, store the delivery
intent in an outbox in the same transaction as the business data. These
callbacks live in memory.

## Store jobs with business data

If the business data and queue share one database, use the `database` and
`after-commit` features or enable `rf/queue-database` on the framework.
Configure the [queue schema](#retry-timing-and-database-reservations) first.

```rust
# #[cfg(all(feature = "database", feature = "after-commit"))]
# async fn example<J: rf_queue::Job>(receipt: J) -> Result<String, String> {
use rf_orm::DB;
use rf_queue::Jobs;

DB::transaction(|| async {
    DB::insert("INSERT INTO invoices (id) VALUES (?)", &[27.into()])?;
    Jobs::dispatch_in_transaction(receipt).map_err(|e| e.to_string())
}).await
# }
```

The job row and the business write commit together. A failed queue insert
must propagate out of the transaction. Workers see the job after commit,
even when the producer exits immediately. This method requires an active
DB transaction. It writes to the current database and uses the job's queue
name directly, bypassing routes and forwarding. For a SeaORM transaction,
use `DatabaseQueue::push_in(&transaction, metadata).await`.

The [reference app](../../examples/reference-app/README.md#welcome-mail-and-restarts)
uses this pattern to send welcome messages. Handlers should be idempotent
because an interrupted acknowledgement can cause a later redelivery.

## Inspect a queue

Use `Jobs::pending_size("billing").await?`, `Jobs::delayed_size("billing").await?`
and `Jobs::reserved_size("billing").await?` to distinguish ready jobs from
scheduled work and deliveries held by workers. On a named driver use
`Jobs::connection("redis")?.pending_size("billing").await?`. Counts are
separate observations. Delivery or recovery can change them between calls.

`Jobs::creation_time_of_oldest_pending_job("billing").await?` returns the
original UTC timestamp, or `None` for an empty ready queue. For Redis this is
the job at the consumer end of the ready list. Delayed records stay in their
sorted set until the next promotion. SQS reports approximate counts for the
configured physical queue and returns an unsupported-operation error for
creation time. The failover driver aggregates both stores and propagates a
read failure. A custom driver that lacks a metric returns an explicit error.

## Intentionally discard jobs

Choose the null connection only for workflows where queued work should be
discarded. Both entries are explicit opt-ins.

```rust
# #[tokio::main(flavor = "current_thread")]
# async fn main() -> rf_queue::QueueResult<()> {
let queue = rf_queue::QueueConfig::discard_jobs().build().await?;
assert_eq!(queue.size("default").await?, 0);
// Select the backend by name when building from application configuration.
let queue = rf_queue::QueueConfigBuilder::new()
    .backend("null")
    .allow_discarding_jobs()
    .build()
    .await?;
assert_eq!(queue.size("default").await?, 0);
# Ok(())
# }
```

Pass the returned connection to `Worker::new`, or install it for dispatch
with `set_default_queue`. Immediate and delayed dispatches return their
generated IDs. Worker polling
finds no jobs, and ready, delayed, reserved, and failed counts remain empty.
`Queue::discarded_jobs()`, `QueueFacade::discarded_jobs()`, and
`Worker::discarded_jobs()` report the total accepted and discarded by the
same backend instance. That counter is process-local. The backend rejects
attempts to acknowledge or retry nonexistent jobs. Failover connections
reject this backend so an outage cannot silently discard scheduled work.
[Laravel 13 queue connections](https://laravel.com/docs/13.x/queues)

## Work after an HTTP response

Inside an `rf::Application` handler, call
`Jobs::dispatch_after_response(Receipt { order_id: 42 })?` for short
best-effort work. The returned ID identifies the local execution. The job
runs in this process after the server completes the response body, or
immediately after completing a response with no body. This gives no guarantee
that a remote client received the bytes. Failures (HTTP 400 and above),
handler cancellation and incomplete bodies discard pending work.

Each request accepts up to 32 jobs. The application limits the total queued
and running callbacks to 1,024. A full queue or call outside the handler
returns an error. Jobs run in registration order with their own timeouts and
the original trace ID. They receive no request session or authentication
scope. A failed callback does not prevent later callbacks. `Application::serve`
allows up to 30 seconds to drain them on graceful shutdown. Embedding
`into_router()` leaves runtime shutdown to the host. These callbacks have no
persistence, automatic retries or queue worker. Use `Jobs::enqueue` with a
durable driver for invoices and other work that must survive a restart.

## Retry timing and database reservations

Async callers can await `Jobs::enqueue(job, None, Duration::ZERO)`. Passing
`Some("billing")` selects a queue explicitly. The registry still determines
the connection and forwarding rules.

Return a sequence of seconds from `Job::backoff` or use
`#[job(backoff = [1, 5, 10])]` on a derived job. The first failure waits one
second, the next waits five and subsequent retries wait ten. A scalar such as
`backoff = 5` sets a fixed delay. This setting takes effect when a worker
schedules a retry. It does not postpone the initial dispatch or extend the
attempt limit. Older payloads without `backoff_secs` keep their driver's
default. Check the [worker tests](tests/retry_backoff.rs) and the
[facade macro example](../rf/tests/facade_macros.rs).

Configure every producer and worker for the same database schema. Apply the SQL
from `get_migration_sql("postgres")` or `get_migration_sql("sqlite")` once.
Before enabling `DatabaseQueue::with_reservation_timeout`, drain outstanding
work and apply the additive `get_reservation_migration_sql()` once to the
existing queue tables. Both helpers live in `rf_queue::drivers::database`.
These [tests](tests/database_reservations.rs) check recovery and stale receipts.
Choose a lease long enough for the handler and acknowledgement.

SQS Standard uses a replacement message before acknowledging the previous
delivery. Its delays must fit the [900-second per-message limit](https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_SendMessage.html).
For a FIFO queue URL ending in `.fifo`, use `Job::message_group`,
`#[job(message_group = "billing")]`, or `JobMetadata::on_group`.
The queue name is the default group. Provide a provider deduplication ID with
`Job::deduplication_id` or `JobMetadata::with_deduplicator`. The logical job
ID is the default. The queue continues to enforce its provider deduplication
window, so business writes should be idempotent.

FIFO retries change the visibility of the original SQS receipt. The next
delivery obtains a fresh receipt and increments the receive count while
later messages in that group stay behind it. Other groups can proceed.
Visibility backoff uses the time remaining in SQS's 12-hour visibility window.
FIFO accepts queue-wide initial delays. With a FIFO dead-letter destination,
terminal deliveries retain their source group when provided. The original FIFO
payload remains immutable between deliveries, including its prior error data.

### Attempt and exception budgets

Use `#[job(delay = 2, retry_for = 180, max_exceptions = 3)]` to delay
dispatch and set an exception limit inside a three-minute retry window.
An explicit dispatch delay overrides `delay`. The deadline is established at
dispatch and takes precedence over the job's attempt budget. A worker may
still apply its own safety ceiling. A handler can return
`QueueError::Released(Duration::from_secs(5))` to spend one attempt and
reschedule without spending an exception. Handled deadlines and panics are
counted when they yield an unhandled job error.

The process-local store is shared by workers in one process and has bounded
capacity. Use `Worker::with_exception_store(Arc::new(RedisExceptionStore::new(
redis_url, "app")?))` for shared counters across processes. Enable
`redis-backend` and give every worker the same store and prefix. Set its TTL
longer than the maximum time between attempts. The default is one day.

Use `#[job(count_crashes_as_exceptions = true)]` when the queue supports
reservation recovery and a failed process should spend an exception. A
subsequent attempt can detect the previous worker's unfinished start marker.
A producer or worker without an exception limit need not contact the store.
A worker that cannot record an enabled limit returns an error and the backend's
reservation recovery policy determines redelivery.

```sh
cargo test --locked -p rf-queue --test exception_budget
RF_QUEUE_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test --locked -p rf-queue \
  --features redis-backend --test exception_budget -- --include-ignored
```

## Operate a worker

`work_once` returns `Ok(false)` when no configured queue has a ready job.
`Ok(true)` means the worker processed a reservation, including a recorded
retry or permanent failure. Check the driver's failure store to distinguish
those outcomes. A backend failure during reservation or acknowledgement
returns an error. The side effect may already have happened. Use a durable
application key such as the order ID to make side effects idempotent.

`start` runs a pool. `start_until` accepts a shutdown future. After the
signal or a worker error the pool stops polling for new jobs and finishes
in-flight reservations. Configure timeouts on the driver and the handler.
Allow enough shutdown time for both. Dropping the pool future aborts its
tasks and can leave claims outstanding.

```rust
use rf_queue::{MemoryQueue, QueueResult, Worker};
use std::sync::Arc;
use tokio::sync::oneshot;

#[tokio::main]
async fn main() -> QueueResult<()> {
    let (stop, signal) = oneshot::channel();
    let worker = Worker::new(Arc::new(MemoryQueue::new())).concurrency(2);
    let pool = tokio::spawn(worker.start_until(async { let _ = signal.await; }));
    stop.send(()).unwrap();
    pool.await.unwrap()
}
```

The [lifecycle tests](tests/worker_lifecycle.rs) cover draining, cancelled
pools and acknowledgement errors. A panic during handler creation or
execution goes through the job failure path with unwind builds. Malformed
job bodies skip retries. A missing handler is a permanent failure.
`MemoryQueue` returns failed bodies through `Queue::failed` and selects the
highest priority ready job first, with FIFO ordering at equal priority.
Driver retry counters and delay policies differ. Exercise the chosen driver
with a deliberately failing job before setting retry budgets.

Jobs dispatched within the RustForge HTTP request scope carry an optional
UUID in `JobMetadata::trace_id`. The worker restores this ID for the duration
of each handler and retry. Use `rf::current_trace_id()` to correlate logs.
Older payloads work without the field. Authentication, cookies and
authorization remain the application's responsibility.

## Control running workers

Use `Worker::start_controlled_until` to check a shared `WorkerControl`
before each reservation. The control can admit a new reservation, pause
claiming jobs, or stop the worker. A stop or control-store error drains
attempts that already hold a receipt. The ordinary `Worker::start_until`
remains available for applications driven by a local shutdown signal.

With the Redis backend enabled, `RedisControl` stores pause state and
worker generations in a deployment namespace. The generated Forge
application checks this state before reservations when configured with
a shared Redis control URL. It also dispatches a `QueueBusy` event when
configured monitoring reports depth above a threshold.

## Observe worker attempts

Attach a listener with `Worker::on_event`. Each event carries the job ID, logical
queue, job type, optional trace ID, and one-based attempt number from the
reservation. The execution ID identifies one pass through the worker even when
a backend delivers the same job and attempt number again.

```rust
use rf_queue::{MemoryQueue, Worker, WorkerEventKind};
use std::sync::Arc;

let worker = Worker::new(Arc::new(MemoryQueue::new())).on_event(|event| {
    if let WorkerEventKind::JobAttempted { disposition, acknowledgement, .. } = event.kind {
        tracing::info!(
            job = %event.job.job_id,
            attempt = event.job.attempt,
            ?disposition,
            ?acknowledgement,
            "Worker attempt finished"
        );
    }
});
# drop(worker);
```

Within each reservation the events follow this order.

1. `JobProcessing` before calling a registered handler, including decoding.
   The worker skips this event when it cannot route the job or the worker's
   attempt limit rejects the reservation.
2. `JobProcessed` if the backend acknowledges completion, or `JobFailed`
   if it acknowledges a terminal failure. An acknowledged retry emits neither.
3. `JobExceptionOccurred` if the handler returned an error, panicked, or
   timed out, or the worker rejected the reservation before calling it.
4. `JobAttempted` after the acknowledgement returns. The event reports the
   requested disposition and a separate acknowledgement result. It carries an
   optional typed exception and a duration if the worker invoked the handler.

An acknowledgement error remains the error returned by the worker. A failed
acknowledgement never produces a completion or terminal-failure event. Event
data excludes the job payload, receipt, original error messages, and backend
connection settings. Use application labels for job types and queues.

The callback is optional, synchronous, and can be invoked concurrently for
different jobs. Keep it short, especially before the handler starts on a leased
reservation. An unwinding callback panic is caught at each invocation. Rust's
configured panic hook still runs. If the worker future is dropped mid-attempt,
listeners may see an incomplete event sequence.

This follows the [Laravel 13 queue event lifecycle](https://laravel.com/docs/13.x/queues#job-events)
and the [optional exception on `JobAttempted`](https://laravel.com/docs/13.x/upgrade#jobattempted-event-exception-payload).

## Redis delivery and restart recovery

Enable `redis-backend` for a Redis driver or `redis-tls` for verified TLS.
Pass a `rediss://` URL with a trusted server certificate for TLS. Queue
connections and responses have a five-second timeout. Use a dedicated
prefix for each environment. Configure Redis persistence and eviction
separately.

```rust,no_run
#[cfg(feature = "redis-tls")]
async fn billing_worker<J: rf_queue::Job + 'static>(
    url: &str,
) -> rf_queue::QueueResult<rf_queue::Worker> {
    use rf_queue::{Jobs, RedisQueue, Worker};
    use std::{sync::Arc, time::Duration};

    let driver = RedisQueue::new(url, "orders-production").await?
        .with_reservation_timeout(Duration::from_secs(90))?;
    Jobs::register_connection("orders", Arc::new(driver))?;
    Jobs::route_to::<J>("billing", "orders")?;
    Ok(Worker::new(Jobs::connection("orders")?)
        .queues(vec!["billing".into()])
        .register::<J>())
}
```

Recovery is opt-in. Redis keeps each reservation for the greater of the
configured duration and the job's handler timeout plus one second. A worker
polling after lease expiry puts the job back in the ready queue. The job
retains its ID and retry count. Each execution uses a distinct receipt.
An old worker cannot acknowledge or retry the replacement worker's attempt.

`Worker` uses receipts automatically. Manual consumers call
`Queue::reserve_job` and `Queue::finish_job` with the matching receipt and
a `JobOutcome`. Drain old reservations before switching every worker for
the same prefix to recovery. Legacy processing lists have no expiry time.

The `database` and `sqs` features enable additional drivers. Check the
[backend guide](../../docs/PRODUCTION_BACKENDS.md) for setup, migrations,
expiry and recovery limitations.

## Verify

Run from the repository root. Point the live test at a disposable Redis
instance using `RF_QUEUE_TEST_REDIS_URL`.

```sh
cargo test --locked -p rf-queue
cargo test --locked -p rf-queue --all-features
cargo test --locked -p rf-queue --features redis-tls --test redis_class_routing -- --ignored --exact named_route_pushes_to_a_redis_worker
```

## Test dispatch with a scoped fake

Create a recorder with `Jobs::fake()`, then activate it around the code under
test. The fake records the same serialized metadata and final connection and
queue as a real facade dispatch. It returns the generated job ID without
pushing to the driver or running a handler.

```rust
use rf_queue::{async_trait::async_trait, Job, Jobs, MemoryQueue, Queue, QueueResult};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, Deserialize)]
struct SendReceipt { order_id: u64 }

#[async_trait]
impl Job for SendReceipt {
    fn job_type(&self) -> &'static str { "send-receipt" }
    async fn handle(&self) -> QueueResult<()> {
        panic!("a captured job must not run");
    }
}

#[tokio::main]
async fn main() -> QueueResult<()> {
    let queue = Arc::new(MemoryQueue::new());
    Jobs::register_connection("orders", queue.clone())?;
    let fake = Jobs::fake();
    fake.scope(async {
        Jobs::dispatch_on(SendReceipt { order_id: 42 }, "orders", "mail")
    }).await?;

    fake.assert_pushed_on::<SendReceipt>("orders", "mail");
    fake.assert_pushed_where::<SendReceipt>(|pushed| {
        pushed.job::<SendReceipt>().is_ok_and(|job| job.order_id == 42)
    });
    assert_eq!(queue.size("mail").await?, 0);
    Jobs::dispatch_on(SendReceipt { order_id: 43 }, "orders", "mail")?;
    assert_eq!(queue.size("mail").await?, 1);
    fake.assert_pushed_count::<SendReceipt>(1);
    Ok(())
}
```

Use `scope_sync(|| ...)` for synchronous code. A synchronous facade call inside
an async scope is also recorded. Scope completion keeps the recordings
available for assertions. Nested scopes select their own recorder and
restore the parent when they exit. A separately spawned task needs its own
scope. Clone the recorder if that task should record to the same handle.
`recorded()` and `pushed::<J>()` return snapshots; their typed selectors use the
concrete Rust job type. `delay()` records the requested duration for delayed
calls. Assertion messages and the recorder's entry debug output omit payloads.
Only inspect raw metadata or decoded job data in tests that need it.

The fake covers `Jobs::dispatch`, `Job::dispatch_now`, async `Jobs::enqueue`,
delayed dispatch, and explicit named dispatch. The configured routes and named
drivers still need to exist. `Jobs::set_queue`, `register_connection`, route
registration, and forwarding remain process configuration. `Jobs::queue()`
and `Jobs::connection()` return real driver handles. Direct driver pushes,
`Job::dispatch(&queue)`, `QueueFacade`, and `dispatch_after_response` retain
their existing behavior.

With `after-commit`, a scheduled dispatch captures the active recorder at
registration. It is recorded only if its commit callback runs, even if the
fake's scope ended before commit. A rollback discards the recording and the
receipt reports `Discarded`. `Jobs::dispatch_in_transaction` still inserts a
real row in the active SQL transaction. Use a private database to test those
inserts and their rollback semantics.

See [Laravel 13's queue testing documentation](https://laravel.com/docs/13.x/queues#testing)
for the corresponding fixture and assertion pattern.

## Passing diagnostic context to a worker

Within an HTTP request, a worker or an explicit `rf_core::Context::scope`, attach
a value with `Context::add("batch", "nightly")?`. Call `Context::share("batch")?`
before dispatch to include that field in job metadata. Only explicitly shared
values cross this boundary. Updating a value requires sharing it again.
The worker resumes the snapshot in a fresh scope for each attempt. Older payloads
without context continue to decode. The trace ID is handled separately.

Snapshots allow 16 non-sensitive scalar fields, each with an ASCII key of 1–64 bytes.
Strings allow up to 256 bytes and exclude control characters. Hidden values,
arrays, objects and credentials are excluded. Independently verify identity and
permissions when a job executes. Diagnostic metadata is untrusted and can persist
in queue, failed-job and backup storage.

The [HTTP-to-worker tests](../rf/tests/job_trace_http.rs) exercise memory and Redis.

### Declarative dispatch and timeout behavior

`#[job(connection = "billing", queue = "emails", tries = 3, timeout = 30,
fail_on_timeout = true)]` selects a registered connection, gives the job three
total attempts, and treats a worker timeout as a terminal failure. Use the
existing `retries` option for legacy queue behavior. `tries = 0`
uses the maximum supported retry budget. The connection participates in
synchronous, asynchronous, delayed and post-commit facade dispatch. An explicit
`dispatch_on` destination wins. Passing a driver directly to `Job::dispatch`
uses that driver.

Set up a Redis-backed failover queue with `RedisQueue::connect_lazy` so process
startup can succeed even when Redis is unreachable. Each worker acknowledges a
delivery on the driver that reserved it. The live check in `tests/redis_failover.rs`
runs a fallback delivery and a primary delivery before and after recovery.

The SQS tests run against loopback ElasticMQ, using synthetic credentials and
disposable queues. See the [live queue workflow](../../.github/workflows/ci.yml)
for the emulator setup and test selection.

Run the SQS Standard and FIFO live tests after starting a disposable loopback
ElasticMQ instance. These values use synthetic credentials.

```sh
AWS_ENDPOINT_URL_SQS=http://127.0.0.1:9324 \
TEST_SQS_QUEUE_URL=http://127.0.0.1:9324/000000000000/rustforge \
AWS_REGION=us-east-1 AWS_ACCESS_KEY_ID=fixture AWS_SECRET_ACCESS_KEY=fixture \
AWS_EC2_METADATA_DISABLED=true cargo test --locked -p rf-queue --features sqs \
  --lib drivers::sqs::tests -- --include-ignored
```

### Unique and debounced enqueue

Memory and Redis enforce job enqueue ownership within the queue and concrete
job type. On a derived job, `#[job(unique_for = 60)]` returns the ID of the previously accepted job on a duplicate dispatch
within its ownership period.
Completion or permanent failure releases the current owner's slot. Add
`unique_until_processing = true` to release it before handling starts.
A correlation key from `Job::unique_id` or
`#[job(unique_id = self.account_id)]` distinguishes jobs of that type. These settings use the selected queue's consistency. Use a
durable Redis instance with eviction disabled for a shared ownership store.

Use `#[job(debounce_for = 2)]` to hold delivery during a two-second quiet
period and supersede earlier work of the same type and `Job::debounce_id` or the derive option `debounce_id`.
An explicit dispatch delay takes precedence. Already running handlers can
complete and a superseded delivery's retry will be discarded. Unique and
debounce policies are mutually exclusive. Database, SQS, and failover queues
return a configuration error for these native enqueue policies. SQS FIFO
uses `message_group` and `deduplication_id` at the provider.

```sh
cargo test --locked -p rf-queue --test enqueue_policy
RF_QUEUE_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test --locked -p rf-queue \\
  --features redis-backend --test enqueue_policy -- --include-ignored
```

### Model references in queued jobs

Enable `eloquent` and store `rf_queue::models::ModelReferences` in the job
instead of a row snapshot. At execution, restore the identifiers using an
authorized Eloquent query and allowlisted relation paths. The handler can
return the restoration error using `?`. A missing or out-of-scope row
normally fails the job. Set `#[job(delete_when_missing_models = true)]`
to acknowledge that delivery without retrying. A database error retains the
normal retry policy.

For a derived `Clone + Serialize` job, use
`#[job(without_relations = [invoices, customers])]` to strip eager relation
paths from the listed reference fields during enqueue. This preserves the
original payload object's fields and its Serde naming rules. Alternatively,
call `ModelReferences::without_relations` when constructing the job.

```sh
cargo test --locked -p rf-queue --features eloquent,database --test model_jobs
```


## TLS transport

Redis network TLS and SQS HTTPS require TLS 1.3 with pure ML-KEM768.
Redis uses the platform CA store (or `SSL_CERT_FILE`). SQS uses WebPKI roots
or a private CA through `SqsQueue::with_private_roots`. The same AWS transport
handles service calls and AWS SDK credential-provider HTTP requests.
Explicit literal loopback HTTP queue endpoints remain available for local
emulators.

For the HTTPS SQS fixture, use an `https://127.0.0.1:<port>` endpoint and
add `RF_SQS_TEST_CA_PEM=/path/to/ca.pem` to the ElasticMQ test environment.
The second worker uses the same CA to verify the endpoint independently.

### Large SQS jobs

Configure `SqsQueue::with_payload_cache(cache, namespace, inline_limit, retention)`
when jobs can exceed the queue's maximum message size. The limit is measured in
bytes for the serialized payload. Jobs above the limit are stored before the
queue receives a compact versioned pointer. Producers, workers, and any
application-managed dead-letter consumers need the same shared cache and
namespace. Prefer a durable, non-evicting backend. Allow the cache TTL to exceed
both the queue's retention period and the intended dead-letter replay window.
Entries expire by TTL after acknowledgement to keep late duplicates readable.
If a payload is missing, the receive fails without acknowledging its SQS message.
The driver supports up to 32 MiB per offloaded serialized payload, subject to
the selected cache's own item limit.

The local SQS fixture tests the wire pointer, retry, and dead-letter delivery
between independent SQS clients over pure ML-KEM. The portable runner starts
both the S3 and SQS fixtures using supplied local executables or a preloaded
ElasticMQ image.

```sh
python3 scripts/test-service-transports.py --suite cloud --elasticmq-jar /path/to/elasticmq-server.jar
```

### Beanstalkd

Enable `beanstalkd` and use `BeanstalkdQueue` with the worker's
receipt-based interface. The driver maps RustForge queue names to tubes,
uses native delayed insertion and release, and obtains the delivery count
from Beanstalkd. Its time-to-run includes the worker timeout and a margin for
acknowledgement. Dropping the last receipt closes the worker's reserved
connection. Expired receipts cannot acknowledge a new delivery.

Use `with_dead_letter_tube` to forward terminal jobs with their error to a
separate tube. Without that configuration, terminal jobs are buried on their
original tube for operator inspection. Forwarding and deleting the original
are two protocol operations, so a dropped connection can produce duplicates.
Logical job IDs remain available to deduplicate them. Native release keeps the
original job body, and retry history comes from the reserve count. There is no
atomic tube purge. Job frames are bounded to 65,535 bytes.

Connect to an explicit loopback IP or a Unix socket for local deployments.
Use `BeanstalkdQueue::tls` with a verified TLS terminator for other connections.
The terminator accepts TLS 1.3 with only pure ML-KEM and relays on the queue
host to the local daemon. The runner uses a separately supplied executable
and does not install a server.

```sh
python3 scripts/test-service-transports.py --suite beanstalkd --beanstalkd /path/to/beanstalkd
```

The native fixture used the [Beanstalkd 1.13 source archive](https://github.com/beanstalkd/beanstalkd/archive/refs/tags/v1.13.tar.gz)
with SHA-256 `26292dcdc0a7011d2f8ad968612f2cd8b2ef07687224876015399ae85e9e5263`.
