# Choosing cache, queue and storage backends

The [reference application](../examples/reference-app/README.md#running-several-instances)
uses the same SQL database for application writes and its welcome queue.
The post list uses a local cache by default. Set `RF_POSTS_REDIS_URL` to share
the list in Redis. Both modes check the current version in SQL. The framework
defaults for a new project are still the in-process cache and memory queue.

| Need | Application API | What persists |
| --- | --- | --- |
| Cache within one process | `Cache::put` and `Cache::get` | Values disappear when the process stops. |
| Cache shared by replicas | `Cache::redis(url, prefix)` | Redis controls expiry, eviction and persistence. |
| Background work in a single process | `Jobs::dispatch` and `Worker` | The default memory queue loses pending jobs on a crash. |
| Enqueue within a facade transaction | `TransactionalQueue::enqueue` | The row commits with your data in SQLite or PostgreSQL. Polling recovers expired work. |
| Jobs in a separate SeaORM queue | `Jobs::set_queue` with `DatabaseQueue` | Pending jobs and failed jobs reside in database tables. |
| Jobs on Amazon SQS | `Jobs::configure_sqs` with `sqs-queue` | One standard SQS queue per driver. Terminal failures are logged and deleted. |
| Separate directories for application files | `Storage::configure_local_disk` and `Storage::disk` | Files reside on the configured volumes. |
| Objects shared by replicas | `Storage::configure_s3_disk` and `Storage::disk` | Each replica uses the same private bucket. |

## Configuration

Enable the drivers you use. The path below assumes your application lives
next to the RustForge checkout. Adjust it to the location of the local crate.

```toml
[dependencies]
rf = { path = "../RustForge/crates/rf", features = ["redis-cache", "database-queue"] }
```

SQLite and PostgreSQL are the default database drivers. Enable `mysql` for
SeaORM applications that need its MySQL connector. The synchronous `DB`
facade and transactional queue use SQLite or PostgreSQL. Review the
[dependency findings](PRODUCTION_READINESS.md#dependency-review) for your
selected features.

For PostgreSQL and local files only, use this dependency instead.

```toml
[dependencies]
rf = { path = "../RustForge/crates/rf", default-features = false }
```

Call `DB::connection(&url)?` with a PostgreSQL URL before issuing queries.
Without `sqlite`, there is no in-memory fallback. Add `features = ["s3"]`
if you need the SDK. The `sqlite`, `s3` and `views` features are independent
and enabled by default in `rf`. The reference JSON API omits `views` in
all four builds. Enable it for the Tera-backed `View` facade and
`Head::register_tera`. The built-in `view(...)` renderer and `@head` work
without Tera. The separate `database-queue` driver uses SQLite.
For a queue in the same PostgreSQL transaction, use
[`TransactionalQueue`](#transactional-queue).

Cargo combines features requested by dependencies in one build. Check the
actual graph with `cargo tree --locked -e normal,build` in the consuming app.
For the [reference profiles](../examples/reference-app/README.md#build-profiles),
run `python3 scripts/check-reference-dependencies.py` with `cargo-audit` installed.

Create clients once during startup. Read credentials from your deployment's
secret store. Use separate namespaces for each environment, application and
purpose. Give workers and web processes the same namespace for shared data.

## Cache migration

Pass the Redis handle through application state. Only operations on that
handle use Redis. `Cache::get`, `Cache::put` and `cache!` continue to use the
in-process store. Change reads, writes **and invalidation** together.

```rust
use rf::prelude::*;

#[auto_await]
async fn connect_cache(url: &str) -> Result<RedisCache, CacheError> {
    Cache::redis(url, "blog-production")
}

#[auto_await]
async fn check_cache(cache: &RedisCache) -> Result<Option<String>, CacheError> {
    cache.set("probe", &"ready", Duration::from_secs(60))?;
    let value = cache.get::<String>("probe").await?;
    cache.delete("probe")?;
    Ok(value)
}
```

Use a TTL of at least one whole second. `Ok(None)` means the key was
absent. A backend or decoding failure propagates as an error. Decide how
each caller handles unavailable data. For example, a posts list can fall
back to the database. Load-test that fallback before adding replicas.

The [two-process test](../crates/rf-cache/tests/redis_shared_process.rs)
requires a local `redis-server` executable on Unix. It starts a temporary
server on a private Unix socket with persistence disabled.

```sh
cargo test --locked -p rf-cache --features redis-backend --test redis_shared_process -- --ignored
```

## Queue migration

### Transactional queue

Use [`TransactionalQueue`](../crates/rf/src/transactional_queue.rs) for jobs
that depend on changes made through `DB`. Select the database at startup and
install the schema before you accept traffic. The driver uses the existing
`rf` dependency and the `rf_queue_jobs` table. It supports SQLite with
`RETURNING` and PostgreSQL 13 or later. Use a persistent database when jobs
must survive a restart.

This example assumes a `posts` table with an integer `id`, `title` and `body`.
The worker processes a single job. See [running a worker](wiki/Laravel-Syntax.md#queue-and-background-jobs)
for continuous operation.

```rust
use rf::prelude::*;
use std::sync::Arc;

#[derive(serde::Serialize, serde::Deserialize, QueueJob)]
#[serde(crate = "serde")]
struct ProcessPost(u64);

#[rf_queue::async_trait::async_trait]
impl JobHandler for ProcessPost {
    async fn handle(&self) -> Result<(), QueueError> {
        println!("Processing post {}", self.0);
        Ok(())
    }
}

fn boot(database_url: &str) -> Result<(), String> {
    DB::connection(database_url)?;
    TransactionalQueue::migrate()?;
    Jobs::set_queue(Arc::new(TransactionalQueue));
    Ok(())
}

fn publish(title: &str, body: &str) -> Result<u64, String> {
    DB::transaction(|| {
        let id = DB::insert(
            "INSERT INTO posts (title, body) VALUES (?, ?)",
            &[title.into(), body.into()],
        )?;
        TransactionalQueue::enqueue(ProcessPost(id))?;
        Ok(id)
    })
}

async fn process_one() -> Result<bool, QueueError> {
    Worker::new(Jobs::queue()).register::<ProcessPost>().work_once().await
}
```

Keep the synchronous transaction on one thread. For a busy async server,
run the whole closure in `spawn_blocking` as in the [registration handler](../examples/reference-app/src/main.rs).
Propagate insert and enqueue failures with `?`. A rollback removes both writes.
Outside a transaction use `Jobs::dispatch` or `Jobs::dispatch_later`. Their
async queue operations run on another thread and cannot join a transaction
opened on the caller's thread.

Each reservation consumes one attempt. The worker has the job timeout plus
30 seconds to acknowledge it. The next poll can reclaim an expired reservation.
The driver rejects acknowledgements from a superseded worker. Failed attempts
back off for 1, 2, 4, 8, 16, 32 and then 64 seconds. The job's attempt limit
applies to crashes too. The default limit is three attempts in total.

Use `Jobs::queue().failed().await?` to inspect failed jobs. After investigating
the cause and checking that a repeat is safe, call
`TransactionalQueue::retry_failed(&id)?` with the original job ID to reset
its attempt count. A second request returns `false` if the job is already
pending. For a custom consumer, acknowledge using the reservation receipt in
the `id` returned by `reserve`. It differs from the permanent ID returned by
`enqueue`. Keep the job type path and payload compatible across releases
until old work has drained. Include the table in your retention plan since
it stores serialized job data and error descriptions.

The [same integration test](../crates/rf/tests/transactional_queue.rs) runs
on a private SQLite file by default or on a disposable PostgreSQL database
selected via `RF_PG_QUEUE_TEST_URL`. It creates tables in the latter.

```sh
cargo test --locked -p rf --test transactional_queue
```

### Database queue

The following setup uses file-backed SQLite. Apply the schema once before
starting producers or workers. Use a database file that outlives the process.
For an existing installation, compare the schema with the
[driver definitions](../crates/rf-queue/src/drivers/database.rs) first.
`CREATE TABLE IF NOT EXISTS` does not upgrade existing columns.

```rust
use rf::prelude::*;
use rf::data::sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use rf_queue::drivers::database::get_migration_sql;
use std::sync::Arc;

async fn install_sqlite_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_unprepared(get_migration_sql("sqlite")).await?;
    Ok(())
}

fn configure_queue(db: DatabaseConnection) -> Arc<DatabaseQueue> {
    let driver = Arc::new(DatabaseQueue::new(db, "default".into()));
    Jobs::set_queue(driver.clone());
    driver
}
```

Call `configure_queue` in each process. Register the same job types and
queue names on workers as the producers send. The [job example](wiki/Laravel-Syntax.md#queue-and-background-jobs)
shows how to implement a job, submit it through `Jobs::dispatch` and run
a worker. The returned ID confirms enqueueing. Check the worker result and
the downstream effect to verify delivery.

For continuous processing call `worker.run_until(shutdown).await?`. On
shutdown the worker stops making new reservations and finishes those
already in progress. Apply timeouts appropriate for the backend and your
shutdown window. Backend errors reach the caller, including failures to
acknowledge, retry or move a job into the failed table.

### Recovery after a worker crash

1. Stop all workers consuming the affected queue. Confirm that no running
   worker owns the reservations you plan to release.
2. Inspect the reserved jobs and any external side effects. A payment,
   message or file write may have completed before acknowledgement.
3. Use the configured handle to release reservations older than the chosen
   threshold. For example,
   `driver.recover_abandoned_reservations("default", Duration::from_secs(300)).await?`
   returns the number of released rows. Five minutes is an example.
4. Restart workers and check job IDs, attempts, pending count and failed
   rows. Use idempotent handlers to make a repeated delivery safe.

`retry_failed_jobs` transfers individual entries back to the queue in
transactions. Inspect the error if a malformed entry remains. Other entries
can have succeeded. `prune(hours)` removes old failed records. Decide the
retention window before invoking it.

Run the [SQLite integration tests](../crates/rf-queue/tests/database_retry.rs)
and the driver's unit tests together.

```sh
cargo test --locked -p rf-queue --features database --lib --tests
```

### Redis queue

For a Redis-backed `rf-queue` driver, add a direct dependency on
`crates/rf-queue` with its `redis-backend` feature enabled. Use
`rf_queue::RedisQueue::new(url, "blog-jobs").await?` and install the returned
driver via `Jobs::set_queue(std::sync::Arc::new(driver))`. Verify delayed jobs,
retry and recovery with the Redis policy you intend to deploy.
The Redis queue uses a Lua script to promote due jobs. Its Redis account
needs permission to run the script and its commands. With
`RF_QUEUE_TEST_REDIS_URL` set to a disposable Redis instance, run
`cargo test --locked -p rf-queue --features redis-backend --lib -- --ignored`.
The database recovery methods above are specific to the database driver.
The [scheduler](../crates/rf-jobs/src/scheduler.rs) in `rf-jobs` uses a
different queue manager.

### Amazon SQS

Enable `features = ["sqs-queue"]` on `rf`. Supply the full URL of a standard
queue and configure the AWS SDK's region and credentials in each process.
Initialize the driver before starting the HTTP server or worker.

```rust
use rf::prelude::*;

#[auto_await]
fn configure(url: String) -> AppResult<()> {
    Jobs::configure_sqs(url)?;
    Ok(())
}

#[auto_await]
fn enqueue<J: QueueJob>(job: J) -> AppResult<String> {
    Jobs::dispatch(job)
}
```

In plain async Rust use `Jobs::configure_sqs(url).await?` and
`Jobs::dispatch(job).await?`. Use `Jobs::set_queue` with
`SqsQueue::from_client` to provide an existing AWS client. All queue names
use the configured URL. Use separate drivers for separate queues.

The [driver](../crates/rf-queue/src/drivers/sqs.rs) returns the SQS message
ID on dispatch. Each reservation gets its own acknowledgement ID. Handlers
must be idempotent because delivery can repeat. Include a stable business
key in your job. The worker counts deliveries using
[`ApproximateReceiveCount`](https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_ReceiveMessage.html).
A retry [changes message visibility](https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_ChangeMessageVisibility.html)
for 60 seconds. It keeps the original payload. The maximum dispatch delay
is [900 seconds](https://docs.aws.amazon.com/AWSSimpleQueueService/latest/APIReference/API_SendMessage.html).
The driver rejects job timeouts above 43,140 seconds to reserve time for
acknowledgement and network latency.

Grant the worker permission to receive, change visibility and delete messages.
An exhausted or non-retryable job is logged and acknowledged. It will no
longer be available via SQS redrive or `Queue::failed`. Configure redrive
for messages a worker cannot deserialize or acknowledge. Choose the
[transactional queue](#transactional-queue) if failed jobs must remain
available for inspection or enqueueing must commit with database changes.

Run `cargo test --locked -p rf-queue --features sqs --lib` for local
protocol tests. The ignored live test requires credentials and a dedicated,
empty queue in `TEST_SQS_QUEUE_URL`.

## Mail delivery

The default file transport writes to `MAIL_MAILBOX`. To deliver over
implicit TLS, configure the SMTP facade once on the worker at startup.
Pass the sender approved for that relay to `Mail::from`. A custom
[`Mailable`](wiki/Laravel-Syntax.md#mail-facade) can use `Mail::default_from()`.

```rust
use rf::prelude::Mail;
use rf::services::mail::{MailResult, SmtpConfig};

fn configure_mail(host: String, username: String, password: String,
                  sender: String, root_der: Option<&[u8]>) -> MailResult<()> {
    let config = SmtpConfig {
        host, port: 465, username, password,
        from_address: sender.clone(), from_name: None,
    };
    match root_der {
        Some(root) => Mail::smtp_with_root_certificate(config, root)?,
        None => Mail::smtp(config)?,
    }
    Mail::from(sender);
    Ok(())
}
```

Pass both credentials or leave both strings empty. The optional DER root
applies only to the relay client. The connection opens on the first send.
See [SMTP delivery](../examples/reference-app/README.md#smtp-delivery) for
the reference app's environment variables and loopback test.

For a file mailbox, `Mail::send_with_key(letter, key)?` publishes one
`.eml` per key while that file stays in the directory. The key must be
unique to the message and stable across retries. SMTP does not deduplicate
by this key. In the [worker crash test](../scripts/reference-app-smtp.py),
the relay receives the same message twice because the worker dies between
transmitting the body and acknowledging the job.

## Storage

Configure the [named disk](wiki/Laravel-Syntax.md#storage-facade) once per
process. For local files use `Storage::configure_local_disk("uploads", root)?`.
Give replicas access to the same persistent directory and restrict write access
to that root. For S3, pass a configuration built from deployment settings.
Registration validates the configuration locally. The explicit bucket check
also verifies connectivity and credentials.

```rust
use rf::prelude::*;

#[auto_await]
async fn configure(config: S3Config) -> Result<(), String> {
    Storage::configure_s3_disk("uploads", config)?;
    Storage::disk("uploads").check_async()?;
    Ok(())
}

#[auto_await]
fn store(key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let disk = Storage::disk("uploads");
    disk.put(key, bytes)?;
    disk.get_bounded_async(key, 2 * 1024 * 1024).await
}
```

Set `bucket`, `region`, `access_key` and `secret_key` on `S3Config`.
For AWS use `endpoint: None` and `path_style: false`. For a compatible
service supply the base URL and select the addressing style it supports.
This configuration takes a static key pair. The default build uses regional
SigV4 signing and the SDK's current HTTPS client. Enable the `s3-sigv4a`
feature on `rf` or `rf-storage` to include the optional multi-region signer.
The loopback tests cover only regional signing. See the [reference app](../examples/reference-app/README.md#private-uploads)
for the environment variables, readiness checks and upgrade procedure.

Use object keys relative to the disk, such as `reports/2026/summary.csv`.
`files_in("reports")` lists S3 keys under `reports/` across result pages.
`get` reads the entire object into memory. Use `get_bounded_async` when a
size limit matters. `temporary_url(key, Duration::from_secs(60))` returns
`Some(url)` for a signed S3 download or `None` for a local disk on success.
Anyone with the signed URL can use it until expiry. Keep it out of logs.
Append, prepend, copy, move and directory operations require a local disk.

### Test a private bucket

The [two-instance test](../scripts/reference-app-storage.py) starts SeaweedFS
on loopback and checks private downloads, restarts and a storage outage.
Pass `--test-facade` to exercise both await styles, synchronous callers,
listing, signed downloads and deletion in the same disposable bucket.
See [the commands](../examples/reference-app/README.md#private-uploads).

### Test the underlying driver

The [CI override](../docker-compose.ci.yml) uses a pinned
[SeaweedFS](https://github.com/seaweedfs/seaweedfs) image with an ephemeral
`test-bucket`. The [S3 driver tests](../crates/rf-storage/src/s3.rs) write and
delete `test.txt` in that bucket. Use a free local port 9000 and a separate
Compose project. Do not point these tests at an existing bucket.

```sh
docker compose -p rf-storage-ci -f docker-compose.test.yml -f docker-compose.ci.yml up -d s3
```

Wait for an HTTP response on `http://127.0.0.1:9000/`. An anonymous request
can return 403. Run both tests and make sure neither printed a skip message.
Remove the temporary test service when finished.

```sh
cargo test --locked -p rf-storage --lib -- test_signed_url test_s3_operations --nocapture
docker compose -p rf-storage-ci -f docker-compose.test.yml -f docker-compose.ci.yml down
```

## Local integration services

For isolated driver tests, run the following as an ordinary user with
PostgreSQL server tools, Redis and the optional Memcached binary installed.

```sh
python3 scripts/check-service-tests.py --postgres-bin "$(pg_config --bindir)" \
  --memcached-bin "$(command -v memcached)"
python3 scripts/check-service-tests.py --postgres-bin "$(pg_config --bindir)" --postgres-only
```

Omit `--memcached-bin` to skip the two Memcached tests. The runner creates
a fresh PostgreSQL cluster, uses private Unix sockets for Redis and Memcached,
and stops its services on exit. It checks database migrations, transactions,
full-text search, broadcasting, cache operations, scheduled jobs and queues.
The second command tests PostgreSQL without the default drivers. Add
`--rounds 3` to repeat with three fresh sets of services.


To run the storage and mail tests together, start the [test environment](../scripts/test-env-up.sh)
from the repository root. It also starts PostgreSQL and Redis. Use a dedicated
Docker environment with free loopback ports 5432, 6379, 8025, 9000 and 21025.
The example selects port 21025 for SMTP in case another program uses 1025.

```sh
export COMPOSE_PROJECT_NAME=rf-ci-e2e RF_TEST_SMTP_PORT=21025
export RF_SMTP_TEST_ADDR=127.0.0.1:21025
./scripts/test-env-up.sh
cargo test --locked -p rf-mail --lib test_smtp_send_via_mailhog -- --nocapture
cargo test --locked -p rf-storage --lib -- test_signed_url test_s3_operations --nocapture
./scripts/test-env-down.sh
```

Check for one message in [MailHog](http://127.0.0.1:8025) before stopping the
services. Look for a skip message in either test log. Both test suites can
return success when a service is absent. The live CI job rejects these skips.
Stopping the services discards the test bucket and mailbox and preserves
the PostgreSQL and Redis volumes.

## Deployment checklist

- Run the [reference app checks](../examples/reference-app/README.md#test-the-running-api)
  against a disposable database. Include failed readiness and recovery.
- Verify cache invalidation from another process. Monitor latency, memory
  and evictions. Keep queue data out of an evictable cache database.
- Monitor queue depth with `Jobs::queue().size("default").await?`, worker
  exits, retry counts and failed jobs. Measure the age of the oldest job.
- Perform a graceful shutdown and a forced restart in staging. Check for
  missing and duplicated effects. Test restoring database and file backups.
- To roll back a driver change, stop new submissions first. Drain or migrate
  the pending work, restore the previous configuration, start compatible
  workers and verify reads before resuming traffic. Retain the old data
  until reconciliation finishes.
