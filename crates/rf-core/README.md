# rf-core

Core foundation for the RustForge framework.

## Features

- **RFC 7807 Problem Details**: Standard error responses for HTTP APIs
- **Request Context**: Trace IDs, path tracking, environment detection
- **Type-Safe Errors**: Compile-time checked error handling
- **Development/Production Modes**: Automatic error detail filtering

## Installation

```toml
[dependencies]
rf-core = "0.3"
```

## Usage

### Basic Error Handling

```rust
use rf_core::{AppError, AppResult, RequestContext};

fn get_user(id: i32) -> AppResult<User> {
    if id <= 0 {
        return Err(AppError::BadRequest {
            message: "ID must be positive".to_string(),
        });
    }

    User::find(id)
        .ok_or_else(|| AppError::NotFound {
            resource: format!("User {}", id),
        })
}
```

### Request Context

```rust
use rf_core::RequestContext;

fn handle_request() {
    let ctx = RequestContext::new("/api/users", "GET");

    println!("Trace ID: {}", ctx.trace_id());
    println!("Path: {}", ctx.path());

    if ctx.is_production() {
        // Hide sensitive error details
    }
}
```

### RFC 7807 Problem Details

```rust
use rf_core::{AppError, RequestContext};

let ctx = RequestContext::new("/api/users/123", "GET");
let error = AppError::NotFound {
    resource: "User 123".to_string(),
};

let problem = error.to_problem_details(&ctx);

// Serialize to JSON
let json = serde_json::to_string_pretty(&problem)?;
```

JSON output:
```json
{
  "type": "https://api.example.com/errors/not-found",
  "title": "Not Found",
  "status": 404,
  "detail": "User 123 not found",
  "instance": "/api/users/123",
  "trace_id": "550e8400-e29b-41d4-a716-446655440000"
}
```

### Error Types

| Error Variant | HTTP Status | Use Case |
|--------------|-------------|----------|
| `Validation` | 422 | Form validation failures |
| `NotFound` | 404 | Resource doesn't exist |
| `Unauthorized` | 401 | Authentication required |
| `Forbidden` | 403 | Insufficient permissions |
| `BadRequest` | 400 | Invalid input |
| `Conflict` | 409 | Resource conflict (e.g., duplicate email) |
| `RateLimitExceeded` | 429 | Too many requests |
| `Internal` | 500 | Unexpected errors |
| `ServiceUnavailable` | 503 | Service down (e.g., database) |

### Environment Detection

The framework automatically detects the environment from the `APP_ENV` variable:

```bash
# Development (default) - shows full error details
APP_ENV=development cargo run

# Production - hides sensitive information
APP_ENV=production cargo run

# Staging
APP_ENV=staging cargo run
```

### Integration with Axum (in rf-web)

```rust
use axum::{extract::Path, Json};
use rf_core::{AppError, AppResult, RequestContext};

async fn get_user(
    ctx: RequestContext,
    Path(id): Path<i32>,
) -> AppResult<Json<User>> {
    let user = User::find(id).await?
        .ok_or_else(|| AppError::NotFound {
            resource: format!("User {}", id),
        })?;

    Ok(Json(user))
}
```

## Features

### `validation`

Enables integration with the `validator` crate for automatic validation error handling.

```toml
[dependencies]
rf-core = { version = "0.3", features = ["validation"] }
```

```rust
use rf_core::{AppError, AppResult};
use validator::Validate;

#[derive(Validate)]
struct CreateUser {
    #[validate(email)]
    email: String,

    #[validate(length(min = 8))]
    password: String,
}

fn create_user(input: CreateUser) -> AppResult<User> {
    input.validate()?; // Automatically converts to AppError::Validation
    // ...
}
```

## Testing

Run tests:

```bash
cargo test -p rf-core
```

Run with all features:

```bash
cargo test -p rf-core --all-features
```

## Running tasks and local programs

Use `rf::Concurrency` for a bounded batch of asynchronous futures. Returned
entries correspond to the original input order and contain each task's value
or failure. The optional timeout applies once a task starts. Cancelling the
batch aborts the Tokio tasks it owns.

Use `rf::Process` with a trusted local executable path and a separate argument
for each value. Pass `current_dir` to set the working directory. Relative
executable paths are resolved from that directory when it is supplied.
The API captures up to 64 KiB per stream by default, marking longer streams
as truncated while still draining them. The default deadline is 60 seconds.
`env_clear()` starts the child with an empty environment. A nonzero exit code
is reported in the completed result.

```rust,no_run
use rf_core::{Concurrency, Process};
use std::{num::NonZeroUsize, path::Path, time::Duration};

async fn run_reports(executable: &Path, working_directory: &Path) {
    let reports = ["orders", "inventory"];
    let results = Concurrency::new(NonZeroUsize::new(2).unwrap())
        .run(reports.map(|report| {
            Process::new(executable)
                .args(["--report", report])
                .current_dir(working_directory)
                .env_clear()
                .env("REPORT_MODE", "local")
                .timeout(Duration::from_secs(10))
                .output_limit(16 * 1024)
                .run()
        }))
        .await;
    for result in results {
        if let Ok(Ok(output)) = result {
            println!("{:?}", output.exit_code());
        }
    }
}
```

The `process` feature enables local processes for direct `rf-core` users. Use
`Process::run_until` with a cancellation future when the caller needs to stop
an operation explicitly. Timeout and cancellation terminate the direct child
and wait up to five seconds for the OS to reap it. Dropping the future asks
Tokio to terminate and reap the direct child in the background. Use `managed_tree()`
when a program starts descendants. It creates a Unix process group or Windows
Job Object for that invocation. Timeout, cancellation and dropping the
future signal that group. A deliberately detached process needs separate
supervision. Without this option, descendants can keep output pipes open
after the direct child exits.

The process API accepts native executables. Executable validation checks magic
bytes on Unix and the `.exe` extension on Windows. Run trusted binaries from
application-controlled directories. The operating system loader and argument
handling of the selected executable still apply.

## Documentation

Build and open documentation:

```bash
cargo doc -p rf-core --open
```

## License

MIT

### Pipe local programs together

Enable the `process` feature when using `rf-core` directly.

```rust,no_run
use rf_core::Process;
use std::time::Duration;

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let result = Process::pipe([
    Process::new("/opt/application/export-records").arg("--active"),
    Process::new("/opt/application/filter-records").args(["--kind", "monthly"]),
])
.timeout(Duration::from_secs(20))
.run()
.await?;

for (index, stage) in result.stages.iter().enumerate() {
    println!("stage {index} exited with {:?}", stage.exit_code());
}
assert!(result.success());
let filtered = &result.stdout.bytes;
# let _ = filtered;
# Ok(())
# }
```

Provide a trusted executable for each stage. Each stage uses the same native
arguments, working directory, and environment as an individual `Process`.
The launcher passes arguments to the operating system and never builds a
shell command line. The executable validation and Unix loader caveats of
`Process` also apply to pipelines. Redirections, glob patterns and shell pipes
inside strings are ordinary argument content.

The operating system connects each stage's stdout to the next stage's stdin.
The first stdin accepts `Process::input(bytes)` and otherwise starts closed. The pipeline retains the last stage's stdout and
every stage's stderr, applying each stage's configured output limit. A limit
of zero discards the capture while continuing to drain the stream. An
intermediate stage's output limit does not cap the bytes passed downstream.
An early reader exit closes its pipe. Any resulting upstream failure or
signal appears in that stage's status.

Statuses appear in stage order. A nonzero exit code does not cancel the other
stages. Use `success()` to require that every stage succeeded and
`exit_code()` to inspect the final stage's code. A stage failure to spawn
or an I/O failure returns a `PipelineError::Stage` with a zero-based index.
The pipeline deadline defaults to 60 seconds. An explicitly configured
`Process::timeout` can impose a shorter deadline on an individual stage.
Timeouts cover waiting for output. Startup system calls may finish before
the launcher can act on a cancellation or timeout.

Use `run_until(shutdown)` for cancellation with cleanup. On a timeout,
cancellation, or startup error the pipeline requests termination of all
started children and waits up to five seconds to reap them. An incomplete
pipeline returns an error without partial output. Dropping an in-flight
pipeline requests background cleanup through Tokio. These guarantees cover
the directly launched children. A stage can opt into `managed_tree()`
to include descendants in its cancellation scope.

### Test process calls

Use `Process::with_fake` to scope expectations to the polled test future.
An expectation matches the executable path, arguments in order, working
directory, explicit environment settings and removals, timeout, and output
limit. A pipeline is a single expectation with ordered stage definitions.
Paths and settings match as specified. Real execution still does its own
path resolution and executable checks.

```rust,no_run
use rf_core::{FakeProcessOutput, Process, ProcessFake};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let command = || Process::new("local-report-tool").arg("--summary");
let fake = ProcessFake::new().expect(
    command(),
    Ok(FakeProcessOutput {
        stdout: b"three records".to_vec(),
        ..Default::default()
    }),
);

let output = Process::with_fake(fake, command().run()).await??;
assert_eq!(output.stdout.bytes, b"three records");
# Ok(())
# }
```

Expectations are consumed once in declaration order. An unexpected invocation
returns a fake-request error without starting a process and fails verification
even if the code under test handles that error. Scope verification also
reports expectations that were never exercised. An empty fake can assert
that the scoped future makes no process calls. Fakes return configured
responses immediately, apply the normal output limits, and can return a
configured error. They do not simulate elapsed time.

Nested fakes restore the enclosing fake when they finish or are cancelled.
Separately spawned Tokio tasks need their own `with_fake` scope. Calls in
those tasks use real execution unless a fake is explicitly installed there.

### Typed workers and inline execution

`Concurrency::run_inline` supports futures that borrow local data. It keeps
the caller's task-local values and applies the configured timeout per future.
`run` uses Tokio tasks. `processes` runs native programs in managed process
groups with the same concurrency limit and keeps result order.

For process isolation, compile a worker branch into a trusted application
binary. Dispatch typed JSON input on stdin and keep stdout for a single JSON
result. Diagnostics go to stderr. Example worker entry point and caller:

```rust
use rf_core::{Concurrency, Process, process::JsonWorker};
use std::num::NonZeroUsize;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        JsonWorker::serve(1024, |pair: [u64; 2]| pair[0] * pair[1]).unwrap();
        return;
    }
    rf_core::runtime::block_on(async {
        let jobs = [[2, 6], [3, 8]].map(|payload| {
            Process::new(std::env::current_exe().unwrap())
                .arg("--worker").json_input(&payload).unwrap()
        });
        let values = Concurrency::new(NonZeroUsize::new(2).unwrap())
            .json_processes::<u64>(jobs).await;
        assert_eq!(values[0].as_ref().unwrap(), &12);
    });
}
```

[The public application fixture](../../scripts/fixtures/public_facades.rs)
exercises this through the facade. Nonzero exits, truncated output, invalid
JSON, timeout and launch errors are returned per worker. Rust closures stay
compiled in the selected executable. This protocol supports both Unix and Windows.
