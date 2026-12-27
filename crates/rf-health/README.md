# rf-health

rf health for RustForge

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
rf-health = { path = "../rf-health" }
```

## Usage

```rust
use rf-health::*;

// Example usage here
```

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-health --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Redis readiness transport

`RedisCheck::from_url` uses verified TLS 1.3 with pure ML-KEM768 for
`rediss://`. A private CA can be provided through the platform trust store
or `SSL_CERT_FILE`. `RedisCheck::new` uses the transport of the caller's
pool. Plain Redis URLs accept loopback services.
