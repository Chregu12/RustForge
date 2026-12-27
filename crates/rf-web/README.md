# rf-web

rf web for RustForge

## Overview

This crate is part of the RustForge framework, providing essential functionality for building modern web applications in Rust.

## Features

- Type-safe and performant
- Async/await support with Tokio
- Seamless integration with other RustForge components
- Production-ready implementations

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
rf-web = { path = "../rf-web" }
```

## Usage

```rust
use rf-web::*;

// Example usage here
```

## HTML forms using PUT, PATCH or DELETE

Wrap the configured Axum router immediately before passing it to `axum::serve`.
Keep the session layer outside the CSRF layer on the application router.
Routing, CSRF and authorization then use the effective request method.

```rust
use axum::{routing::patch, Router};
use rf_web::{MethodOverride, method_field};
use axum::http::Method;

let app = Router::new().route("/profile", patch(update_profile));
// Add session, CSRF and authorization layers here before wrapping.
let app = MethodOverride::default().wrap(app);
let hidden = method_field(&Method::PATCH).unwrap();
```

Use `hidden` (or Blade's `@method('PATCH')`) in a POST form alongside its
CSRF token. The layer accepts URL-encoded and multipart forms up to 2 MiB by
default. `MethodOverride::new(bytes)` sets an application-specific limit.
It rejects invalid or duplicate override fields, compressed forms and more
than 256 form fields. The original body remains available to both middleware
and extractors. For rewritten requests, `OriginalMethod` in the request
extensions identifies the transport method. Headers and query parameters
cannot override the method.

## Persistent HTTP sessions

Enable `session-sqlite` or `session-postgres` on `rf-web`, or enable the same
feature on `rf` to use the configuration and middleware under
`rf::web::sessions`. All workers for one application use the same database
and namespace. Separate applications sharing a database schema use distinct
namespaces. Preserve the SQLite database file across process restarts.

```rust,no_run
use axum::{middleware::from_fn_with_state, routing::get, Router};
use rf_web::{session_scope_with, SessionConfig, SessionFacade, SessionMiddleware};
use sqlx::SqlitePool;
use std::time::Duration;

async fn router(pool: SqlitePool) -> Result<Router, Box<dyn std::error::Error>> {
    let sessions = SessionMiddleware::sqlite(
        pool,
        "customer-portal",
        SessionConfig::new()
            .cookie_name("__Host-portal")
            .secure(true)
            .session_cookie(),
        Duration::from_secs(3600),
    )
    .await?;

    Ok(Router::new()
        .route("/session-user", get(|| async { axum::Json(SessionFacade::get("user")) }))
        .layer(from_fn_with_state(sessions, session_scope_with)))
}
```

For PostgreSQL replicas, pass a `sqlx::PgPool` to
`SessionMiddleware::postgres` with the same namespace, cookie options, and
idle duration. Configure each pool with the same schema search path. The
constructor initializes the table and index with a transaction-scoped advisory
lock so replicas can start concurrently. The first initialization requires
permission to create the table and index in that schema.

To share sessions through Redis, enable `session-redis` and call
`SessionMiddleware::redis(client, namespace, cookie, idle_lifetime).await`.
Every replica uses the same Redis logical database, namespace and cookie
options. Each session key carries its own server-side TTL. Redis atomically
checks the revision, writes data and replaces the session identifier on
rotation, so an in-flight write cannot restore a replaced identifier or CSRF
token. Redis expires keys automatically, and `prune_expired` returns zero.
The connection manager targets a single Redis endpoint with reconnection.
Use the persistent HTTP constructors for shared session storage. The
standalone `RedisSessionDriver::new` compatibility adapter is process-local.

For routes that require serialized access, use
`PostgresSessionBlocking::layer` in place of `session_scope_with`. It holds a
PostgreSQL transaction lock for the cookie across load, handler and save.
Use the same lock namespace and database on every replica. Configure a
dedicated lock pool so waiting requests leave connections available to
handlers and session writes. A request that exceeds the lock wait budget
receives HTTP 409 before the handler starts. Mount the blocking layer on
every route that must participate in ordering for that session.

Browser cookie lifetime follows `SessionConfig`. The server-side idle deadline
advances when middleware commits a request. Persistent stores use the database
clock for expiry checks. Call `SessionMiddleware::prune_expired` on a schedule
to reclaim expired rows.

Set the authenticated identity in the session and call
`SessionFacade::regenerate()` after successful login. Call
`SessionFacade::invalidate()` on logout to revoke the previous ID and clear
session values. With session-bound CSRF enabled, layer `session_scope_with`
outside the CSRF layer so both middleware and handlers use the same snapshot.

The middleware saves session changes before issuing cookies. Concurrent writes
to the same session, or attempts to finish against an expired or revoked ID,
can receive HTTP 409. Session storage errors receive HTTP 503. Handlers may have
already performed application operations when either status is returned.
Use `session_scope` for the original process-local HTTP API, or pass
`SessionMiddleware::memory` for configurable process-local storage.

The integration suite opens loopback HTTP listeners and runs the same
lifecycle checks on both backends. SQLite tests use a temporary database file.
Set the PostgreSQL test URL to a disposable local database. The test account
requires permission to create a test schema.

```bash
cargo test -p rf-web --features session-sqlite --test persistent_session
RF_WEB_SESSION_TEST_POSTGRES_URL=postgres://localhost/rf_session_test \
  cargo test -p rf-web --features session-postgres --test persistent_session postgres_ -- --ignored
```

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-web --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.
