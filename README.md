# RustForge

[![CI](https://github.com/Chregu12/RustForge/actions/workflows/ci.yml/badge.svg)](https://github.com/Chregu12/RustForge/actions/workflows/ci.yml)
[![Windows](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml/badge.svg)](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml)
[![Rust 1.96](https://img.shields.io/badge/Rust-1.96.0-934a25)](rust-toolchain.toml)

Build web apps and JSON APIs in Rust with Laravel-style facades, Axum and Tokio.
Use `rf::prelude::*` for routes, validation, models and responses. Add queues,
mail, storage and authentication as your app grows.

**1.0.0-rc.3** · [Release checks](docs/RELEASE_VERIFICATION.md) · [Laravel 13 coverage](docs/LARAVEL_13_PARITY.md) · [Changelog](CHANGELOG.md)

## Try it

Install [Rust](https://rustup.rs/) and run the [SQLite blog API](examples/blog-slice/src/main.rs).

```sh
git clone https://github.com/Chregu12/RustForge.git
cd RustForge
cargo run --locked -p blog-slice
```

In a second terminal, create a post and read it back.

```sh
curl -H "Content-Type: application/json" -d '{"title":"Hello","body":"From RustForge"}' http://127.0.0.1:3000/posts
curl http://127.0.0.1:3000/posts
```

The example keeps data in memory. Stop it with Ctrl+C to free port 3000.

## Create an app

From the directory **containing** the RustForge checkout, run
`bash RustForge/install.sh my-app api` on Linux or macOS, or
`.\RustForge\install.ps1 my-app api` in PowerShell. Use `web` for an HTML starter.

```sh
cd my-app
cargo test
cargo run -- --forge-migrate run
cargo run
```

Open [the readiness endpoint](http://127.0.0.1:3000/health/ready). The starter
uses local path dependencies. Keep the checkout and its `vendor/` directory.

## Documentation

- [First API and facades](docs/BUILD_AN_API.md) · [Forge CLI](crates/forge-cli/README.md) · [Core API](docs/STABLE_CORE.md)
- [Deployment](extensions/rf-deploy/README.md) · [Linux staging](docs/LINUX_VM_STAGING.md) · [Docker Compose](docs/LINUX_STAGING.md)
- [Contributing](CONTRIBUTING.md) · [Report a security issue](SECURITY.md)

RustForge TLS defaults to TLS 1.3 with pure ML-KEM-768. Check [peer compatibility](crates/rf-tls/README.md) before exposing an HTTPS service.

## License

MIT OR Apache-2.0.
