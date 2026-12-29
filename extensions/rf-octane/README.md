# HTTP workers for RustForge

Enable `rf`'s `octane` feature to use `rf::Application::serve_workers`,
`rf::Octane` and `rf::octane`. This beta runtime implements the persistent
worker model described by [Laravel Octane](https://laravel.com/php/docs/13.x/octane)
with one native Rust process, Tokio, Axum and Hyper. It requires no external
PHP runtime. Each logical worker owns a separate application instance.
Slots can handle concurrent requests. An OS process failure affects all
slots, so use a process supervisor and multiple replicas for availability.

## A generated project

Use the current checkout for both the CLI and the generated dependency.
The older Git starter at `v1.0.0-rc.2` does not implement this entry point.

```sh
forge new demo --template api --framework-path /path/to/RustForge
cd demo
forge migrate
forge octane:install
forge octane:start --host 127.0.0.1 --port 8000 --workers 2 --task-workers 4 --max-requests 500
```

From a second terminal in `demo` run `forge octane:status --json`,
`forge octane:reload` or `forge octane:stop`. Colon and space spellings
work. The JSON result is `null` when stopped. Otherwise it includes
the bound address (also useful with `--port 0`), generation, PID,
unique instance ID, open connections, in-flight requests, recycling,
rejections, failures, timeouts and per-slot request counts. Ordinary
metrics update every half second. Control commands wait for their own
acknowledgement and accept `--timeout` in seconds.

The server reads `config/octane.json` on start. Install writes defaults
only when the file is absent. Fields are optional. Unknown fields and
invalid bounds stop the launch before compilation.

| Setting | Default | Behavior |
| --- | --- | --- |
| `workers` | available CPU count, up to 16 | Independent application factories, from 1 to 1024 |
| `max_requests` | 500 | Rebuild that slot before its next request, zero disables recycling |
| `max_in_flight` | 1024 | Hold admission until the response body finishes or is dropped. Return 503 when full |
| `max_connections` | 4096 | Maximum open TCP connections. Additional connections are closed |
| `header_timeout_ms` | 10000 | First header deadline, including protocol detection, and subsequent HTTP/1 header reads |
| `max_execution_ms` | 30000 | Covers acquisition, handler and streamed body. Zero disables this deadline |
| `task_workers` | 4 | Shared bound for concurrent background computations |
| `cache_entries` | 4096 | Process-local cache capacity |
| `drain_ms` | 30000 | Maximum HTTP drain time before canceling remaining connections |

CLI overrides include `--max-in-flight` and `--max-execution-time`
(seconds). `--release` selects the optimized application. In development,
`--watch` rebuilds after edits to `src`, `resources`, `config`, seeders,
build scripts or Cargo files. It compiles while the old server continues
serving. Invalid settings or a failed compile leave it running. A successful
build stops the old application before launching the replacement. This
briefly interrupts service and resets process-local state. Startup failures
in the new process propagate to the caller. Production rejects `--watch`.

## Embed in an application

```rust
use axum::{routing::get, Extension, Router};
use rf::{Application, octane::{Control, Options, Worker}};
use tokio::net::TcpListener;

async fn serve() -> rf::octane::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8000").await?;
    let options = Options { workers: 2, ..Options::default() };
    Application::serve_workers(listener, options, Some(Control::project(".")?), |_| async {
        let routes = Router::new().route("/worker", get(
            |Extension(w): Extension<Worker>| async move {
                format!("{}:{}", w.generation, w.slot)
            }
        ));
        Ok(Application::from_router(routes))
    }).await
}
```

Use `None` for the control argument with a read-only filesystem.
`Octane::boot` also accepts a factory returning `axum::Router` directly.
Call `pool.serve(listener)` or `pool.serve_managed(listener, control)`
and arrange for `pool.stop()` on shutdown when using the lower-level API.
The `Application` entry point handles SIGTERM/SIGINT on Unix and Ctrl+C
or Ctrl+Break on Windows. Deferred HTTP jobs get a separate bounded drain.

The dispatcher selects one slot per request, including requests sharing
a connection. A reload builds every replacement before swapping the pool.
Failure retains the prior generation. In-flight requests finish on their
original router. Reload reruns the factory. Replacing the executable,
changing the process environment or changing pool bounds requires restart.
Keep request identity, tenant, mutable request data and session state
out of persistent slots. Size database pools for both generations plus
the largest number of draining instances during recycling. Reuse an
external pool across factories when appropriate.

## Shared services

* `worker.shared.concurrently(futures, timeout)` returns results in input
  order under a shared semaphore. For CPU-bound or blocking work use an
  appropriate execution pool. For durable jobs use the queue.
* `shared.table::<T>("visits", capacity)` opens a typed table. A matching
  name must keep its type and capacity. Use `update` for atomic changes.
  New keys at capacity fail. Keep synchronous update closures short.
* `shared.cache()` exposes bounded memory storage. `cache_interval` refreshes
  a key immediately and periodically. Failed refreshes keep the previous
  value through its TTL. `tick` schedules non-overlapping periodic work.
  Keep the returned handle alive. Dropping it cancels the task.
* Tables and cache survive reloads inside a pool. Each replica and each
  restarted process starts with independent state.

Keep `storage/framework/octane` on a local filesystem private to the
service account. Project management uses OS locks and generation-specific
files. It exposes no public management route. Run behind a TLS proxy with
appropriate request limits. Configure an explicit database and JWT secret
for a production API, just as for the ordinary generated server.

## Checks

```sh
cargo test --locked -p rf-octane
cargo test --locked -p forge-cli --test new_project -- octane --include-ignored --test-threads=1
```

The second check needs a populated Cargo cache. It compiles a separate
API in a path containing spaces, uses SQLite over live HTTP, checks
recycling, reload, compile failure, successful code replacement, retained
data, production authentication settings and shutdown.
