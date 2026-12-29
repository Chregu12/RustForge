# Building an API with RustForge

This guide covers the Forge starter, a standalone SQLite application and tests for the public facades. Install Rust 1.96.0 and keep the complete [RustForge checkout](../README.md) available.

## Create an application

Use the complete checkout, including `vendor/`. For a source archive, rename
the unpacked directory to `RustForge` so the paths below resolve.
By default Forge uses the
checkout it was built from. Select another checkout with `RF_FRAMEWORK_PATH`
or an explicit `--framework-path`. The old Git tag is available only with
`--legacy` for compatibility tests.

From a parent directory, run `bash RustForge/install.sh my-app api` or
`.\RustForge\install.ps1 my-app api`. To run the same generator directly
from the checkout, use a POSIX shell or PowerShell as shown below.

```bash
cargo run --locked -p forge-cli -- new my-app --template api --framework-path "$PWD"
cd my-app
cargo test
cargo run -- --forge-migrate run
cargo run
```

In PowerShell, use the full path to the checkout.

```powershell
cargo run --locked -p forge-cli -- new my-app --template api --framework-path $PWD.Path
Set-Location my-app
cargo test
cargo run -- --forge-migrate run
cargo run
```

The starter listens on `http://127.0.0.1:3000`. Try `GET /health/ready` and
`GET /api/posts`. For local development without a signing key, the API permits
anonymous access on loopback. In production, including behind a local reverse
proxy, set `APP_ENV=production`, `DATABASE_URL` and a private `JWT_SECRET`
of 32 random bytes encoded as 64 hex characters. The posts API uses a shared
collection with an editor role for writes. See the [CLI guide](../crates/forge-cli/README.md)
for token requirements, SQLite and PostgreSQL migrations, workers and tests.
The [deployment guide](../extensions/rf-deploy/README.md) covers generated images,
Compose and Kubernetes.

For a project alongside the RustForge directory, include the database transport
patches at the Cargo workspace root. `forge new` writes these paths automatically.

```toml
[dependencies]
rf = { path = "../RustForge/crates/rf", default-features = false, features = ["providers", "sqlite"] }
axum = "0.8"
tokio = { version = "1", features = ["full"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"

[patch.crates-io]
sqlx-core = { path = "../RustForge/vendor/sqlx-core" }
sqlx-postgres = { path = "../RustForge/vendor/sqlx-postgres" }
sqlx-mysql = { path = "../RustForge/vendor/sqlx-mysql" }
mongodb = { path = "../RustForge/vendor/mongodb" }
tiberius = { path = "../RustForge/vendor/tiberius" }
```

For an existing project, use [Forge TLS installation](../crates/forge-cli/README.md#verify-an-existing-project)
at the Cargo workspace root. RustForge's verified TLS connections use TLS 1.3
with pure ML-KEM-768 by default. Clients with only classical or hybrid groups
cannot connect. Check the [transport policy](../crates/rf-tls/README.md)
before selecting third-party services. Local HTTP listeners can remain
unencrypted on loopback. See the [Linux staging guide](LINUX_STAGING.md)
for verified HTTPS, database TLS and authenticated STARTTLS.

The local starter and this example use file storage without the AWS SDK.
Add `"storage-s3"` to the `rf` features for S3-compatible storage. Existing
projects that use the default `rf` features already include S3.

## HTTP and SQLite

Run `cargo run --locked -p blog-slice` from the checkout. The
[blog example](../examples/blog-slice/src/main.rs) registers create, list and
detail routes on `127.0.0.1:3000`. A valid POST returns 201. A validation
error returns 422. The following smaller application uses the same handler
with a process-local SQLite database. It listens on port 3000 by default.

```rust
use axum::http::StatusCode;
use rf::prelude::*;

Model!(Post: title, body);

async fn create_post() -> impl axum::response::IntoResponse {
    if validate! { title: string.max(100), body: string }.is_err() {
        return json(serde_json::json!({"error": "validation failed"}))
            .status(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let title: String = input("title").unwrap_or_default();
    let body: String = input("body").unwrap_or_default();
    match create!(Post, title = title, body = body) {
        Ok(created) => json(created).status(StatusCode::CREATED),
        Err(_) => json(serde_json::json!({"error": "database error"}))
            .status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[tokio::main]
async fn main() {
    DB::statement(
        "CREATE TABLE IF NOT EXISTS posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)",
    )
    .expect("create table");
    post("/posts", create_post);
    let app = Application::from_routes(rf::global_router());
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "3000".into())
        .parse::<u16>()
        .expect("numeric port");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    println!("Listening on http://{}", listener.local_addr().unwrap());
    app.serve(listener).await.expect("serve");
}
```

## Service providers

With the `providers` feature, pass a provider application to
`Application::with_providers(...).await?` before serving. A handler can
resolve dependencies via `App::make::<T>().await` or extract `Service<T>`.
Application singletons survive across requests. Scoped instances are fresh
for each request. Start an explicit `App::scope` in a background job.
See the [HTTP test](../crates/rf/tests/providers_http.rs) and
[provider lifecycle tests](../extensions/rf-providers/tests/lifecycle.rs).

[Discover service providers](../extensions/rf-providers/README.md) with
`forge package:discover` and include them via
`rf::providers::discover_packages!`. Use `--check` before release builds
to catch stale registrations.

## Feature flags

Enable `rf/feature-flags` and pass a store to
`Application::with_feature_flags(store)`. In a handler, use
`Feature::for_user(verified_id).active("checkout").await?` for a boolean
decision or `.value("checkout").await?` for a JSON variant. Use a verified
identity from the server. The store is local to the request. Background
work can bind one explicitly with `Feature::with_store`. For shared data,
select `feature-flags-sqlite` or `feature-flags-postgres` and configure a
durable [store and namespace](../extensions/rf-feature-flags/README.md).

## Test the public facades

The [standalone consumer](../scripts/fixtures/public_facades.rs) uses one renamed
dependency. It exercises both model syntaxes against a temporary SQLite file,
including guarded writes, relations, scopes and pagination. It also checks
HTTP responses, authentication, storage, mail, events and caching.

```sh
cargo fetch --locked
python3 scripts/test-public-facades.py --offline rf
python3 scripts/test-public-facades.py --offline rf-full
```

Use [event](../crates/rf-events/README.md), [job](../crates/rf-queue/README.md)
and [storage](../crates/rf-storage/README.md) fakes inside `fake.scope(future).await`
or `fake.scope_sync(|| ...)`. Enter a separate scope in each spawned task.
For [mail](../crates/rf-mail/README.md) use `Mail::with_fake` in concurrent tests.
Enable `rf/mail-queue` and configure a worker for background delivery.

## Verify the checkout

```bash
cargo ci-check --list
cargo ci-check
cargo production-check --list
cargo e2e-check --list --postgres --smtp --compose
```

Run `cargo production-check` with Rustfmt, Clippy, `cargo-audit` and
`cargo-deny` installed to include strict lints, release builds and dependency
checks.

Run `cargo e2e-check` with Python 3 to test the optimized reference app and a
freshly generated API over HTTP. The default uses temporary SQLite files.
Use `cargo e2e-check --postgres` to add private PostgreSQL clusters and an
outage test. Add `--smtp` with an ML-KEM capable OpenSSL CLI for local authenticated
TLS and STARTTLS checks. Add `--compose` on a host with Bash and Docker Compose to test
deployment, backups and restore. These checks create their own data.

Backend tests that require live services have separate entry points.
The [release verification record](RELEASE_VERIFICATION.md) includes
commands, platform evidence and remaining launch decisions.

## Guides

- [Isolated Debian staging, verified upgrade and rollback](LINUX_VM_STAGING.md)
- [Local Linux staging, certificate rotation and backup restore](LINUX_STAGING.md)
- [Pure ML-KEM key exchange and interoperability](../crates/rf-tls/README.md)
- [Reference application, Docker Compose and recovery](../examples/reference-app/README.md)
- [Browser sessions, authenticator setup and account changes](../extensions/rf-auth-scaffolding/README.md)
- [Shared rate limits and trusted proxies](../crates/rf-ratelimit/README.md)
- [WebSocket authentication and Redis presence](../crates/rf-broadcast/README.md)
- [Jobs, transactional delivery and retry policies](../crates/rf-queue/README.md)
- [Queue routing and worker connections](../crates/rf-jobs/README.md)
- [Stable core](STABLE_CORE.md) and [Rust API design](API_PHILOSOPHY.md)
- [Release process](RELEASING.md), [security reporting](../SECURITY.md) and [change log](../CHANGELOG.md)
- [RustForge wiki](https://github.com/Chregu12/RustForge/wiki)
