# rf-logging

rf logging for RustForge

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
rf-logging = { path = "../rf-logging" }
```

## Usage

```rust
use rf-logging::*;

// Example usage here
```

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-logging --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Application log channels

`rf::Application::with_log_channels` selects an immutable registry for one application.
The first channel is the default. `default_stack` selects one or more destinations
and removes duplicate names. Each channel sets its own minimum severity. Single
and daily files contain one UTF-8 JSON record per line. An application can also
register an arbitrary writer or a fallible callback.

```rust,ignore
let channels = rf::LogChannels::new()
    .writer("stderr", rf::Severity::Warning, std::io::stderr())?
    .daily("requests", rf::Severity::Info, "storage/logs", "api", 7.try_into()?)?
    .default_stack(&["stderr", "requests"])?;
let app = rf::Application::from_router(router).with_log_channels(channels);
```

Inside a handler, `rf::Log::field("count", count).info("orders imported")?` emits structured
fields alongside visible request context and the trace ID. Select a specific sink with
`Log::channel("requests")` or a stack with `Log::stack(&["requests", "stderr"])`.
A failure at one eligible channel still allows later channels to run. Use the fallible
methods to observe write errors. `LogChannels::scope(future)` provides explicit
scoping for commands. A newly spawned Tokio task requires its own scope.

Reserve a dedicated, access-controlled directory for rotation. Retention applies to files
matching the configured prefix and suffix. Writes are synchronous. For slow destinations
use a bounded sender in a custom callback and handle overflow explicitly. Sensitive
field names are redacted recursively. Keep free text and unlabelled values free of secrets.
Raw `tracing` events and Rust panic hooks have independent sinks.

See the [concurrent file tests](tests/structured_logs.rs) and
[HTTP error, filtering and isolation tests](../rf/tests/exception_channels_http.rs).
