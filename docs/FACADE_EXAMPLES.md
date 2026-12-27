# Application facade examples

Use these examples in projects with `rf` as their application dependency. See
the [API starter guide](BUILD_AN_API.md) for database connection settings and
Cargo transport overrides.

## Protect a route

Load the signing key at startup and attach the bearer-token guard to the route.
Inside the handler, `Auth::id()` reads the identity from that request. Check
permissions separately when returning account-specific resources.

```rust
use rf::prelude::*;
use std::sync::Arc;

async fn me() -> impl IntoResponse {
    json(Auth::id())
}

fn account_routes() -> Result<(), Box<dyn std::error::Error>> {
    let secret = std::env::var("JWT_SECRET")?;
    let jwt = Arc::new(JwtManager::new(&secret)?);
    Route::get("/me", me).middleware(require_auth_with(jwt)).name("me");
    Ok(())
}
```

## Save a file

Register a named local disk before serving requests. Use an application-owned
directory, relative keys, and enforce resource ownership before storing a file.

```rust
use rf::prelude::*;

fn configure_uploads() -> Result<(), String> {
    Storage::configure_local_disk("uploads", "./storage/uploads")
}

async fn save(key: &str, bytes: Vec<u8>) -> Result<u64, String> {
    let disk = Storage::disk("uploads");
    disk.put_async(key, bytes).await?;
    disk.size_async(key).await
}
```

## Database queue

Enable `queue-database` on `rf`. Apply the SQL from `get_migration_sql("postgres")`
in your migration process. During startup, pass the runtime database connection
to the queue shared by dispatchers and workers.

```rust
use rf::{background::queue::DatabaseQueue, data::sea_orm::DatabaseConnection, Jobs};
use std::sync::Arc;

fn configure_queue(db: DatabaseConnection) -> Arc<DatabaseQueue> {
    let driver = Arc::new(DatabaseQueue::new(db, "default".into()));
    Jobs::set_queue(driver.clone());
    driver
}
```

## Amazon SQS

Enable `queue-sqs` on `rf`. Configure the verified queue URL and AWS credentials
at startup. Keep the worker's queue name and job registration aligned with the
producer. See the [backend guide](PRODUCTION_BACKENDS.md#durable-job-delivery)
for rollout checks.

```rust
use rf::prelude::*;

async fn configure_sqs(url: String) -> AppResult<()> {
    Jobs::configure_sqs(url).await
}

async fn enqueue<J: QueueJob>(job: J) -> AppResult<String> {
    Jobs::dispatch(job).await
}
```
