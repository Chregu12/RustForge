# rf-metrics

rf metrics for RustForge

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
rf-metrics = { path = "../rf-metrics" }
```

## Usage

```rust
use rf-metrics::*;

// Example usage here
```

## Dependency health checks

Register a probe that uses the same connection pool or client as the
application. This example uses an application-provided SQLx pool and HTTP
client:

```rust
use rf_metrics::health::{health_router, DatabaseHealthChecker, HealthRegistry, SearchHealthChecker};
use std::{sync::Arc, time::Duration};

let checks = HealthRegistry::new(env!("CARGO_PKG_VERSION"));
checks.register("database", Arc::new(DatabaseHealthChecker::new("database").with_check(move || {
    let pool = pool.clone();
    async move { sqlx::query("SELECT 1").execute(&pool).await.map(|_| ()) }
})));
checks.register("search", Arc::new(SearchHealthChecker::new().with_check(move || {
    let request = search_client.get(search_readiness_url.clone());
    async move { request.send().await?.error_for_status().map(|_| ()) }
})));

let refresh = checks.clone();
let refresh_task = tokio::spawn(async move {
    refresh.refresh_periodically(tokio::time::interval(Duration::from_secs(10))).await;
});
let health_routes = health_router(checks);
// Merge health_routes into the application router and abort refresh_task at shutdown.
```

Supply the real database pool and a search endpoint whose success status means
the service is ready. Use asynchronous probes that yield while waiting for
network I/O. The built-in checkers report unhealthy until configured and
report generic failures without serializing the backend error.

`check_all()` runs the checks and refreshes the shared cache. The default timeout
is 2 seconds per check and the default freshness window is 30 seconds after
completion. Set the registry limits with `with_check_timeout` and
`with_cache_ttl` before sharing it. `cached_health()` includes the last check
timestamps and identifies expired results. The registry reports unhealthy
when it has no checkers or any result is missing, expired, failed, or timed out.

The endpoints only return the overall status and use `Cache-Control: no-store`.
`/health/ready` requires a healthy cache. `/health` also returns 200 for degraded
health, and `/health/live` reports process liveness. Start periodic refreshes
with a period short enough for the results to remain fresh, or call
`check_all()` from an existing supervised background task.

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-metrics --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.
