# RustForge

[![CI](https://github.com/Chregu12/RustForge/actions/workflows/ci.yml/badge.svg)](https://github.com/Chregu12/RustForge/actions/workflows/ci.yml)
[![Windows](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml/badge.svg)](https://github.com/Chregu12/RustForge/actions/workflows/windows.yml)
[![Rust 1.96](https://img.shields.io/badge/Rust-1.96.0-934a25)](rust-toolchain.toml)

RustForge is a Rust web framework with Laravel-style facades, built on Axum
and Tokio. Use `rf` for routing, validation and database models. Add
authentication, queues, mail and storage as needed.

**1.0.0-rc.3** · [Release checks](docs/RELEASE_VERIFICATION.md) · [Laravel 13 coverage](docs/LARAVEL_13_PARITY.md) · [Changelog](CHANGELOG.md)

## Try it

The [SQLite blog API](examples/blog-slice/src/main.rs) connects three handlers
to a `Post` model.

```rust
use rf::prelude::*;

Model!(Post: title, body);

fn build_app() -> Application {
    post("/posts", create_post);
    get("/posts", list_posts);
    get("/posts/{id}", show_post);
    Application::from_routes(rf::global_router())
}
```

Install [Rust](https://rustup.rs/). On Linux x86-64, install `clang` and `lld`.
On Windows, use the MSVC toolchain with the C++ Build Tools.

Clone the repository or unpack a [release](https://github.com/Chregu12/RustForge/releases)
as `RustForge` and skip the clone step.

```sh
git clone --depth 1 https://github.com/Chregu12/RustForge.git
cd RustForge
cargo run --locked -p blog-slice
```

If port 3000 is busy, run `cargo run --locked -p blog-slice -- --port 3100`
and use 3100 in the URLs below.

In a second terminal, create a post and read it back with curl.

```sh
curl -H "Content-Type: application/json" -d '{"title":"Hello","body":"From RustForge"}' http://127.0.0.1:3000/posts
curl http://127.0.0.1:3000/posts
```

In PowerShell, use `Invoke-RestMethod` to send JSON.

```powershell
$posts = 'http://127.0.0.1:3000/posts'
Invoke-RestMethod $posts -Method Post -ContentType 'application/json' -Body '{"title":"Hello","body":"From RustForge"}'
Invoke-RestMethod $posts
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

[MIT](https://spdx.org/licenses/MIT.html) OR [Apache-2.0](LICENSE).
