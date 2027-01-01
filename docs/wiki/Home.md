# RustForge

[![Crates.io](https://img.shields.io/badge/crates.io-rustforge-blue)](https://crates.io/crates/rustforge)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-green)](https://github.com/Chregu12/RustForge/blob/main/LICENSE)
**RustForge** is a Laravel-style application framework for Rust, built on axum
and Tokio. Use `Model!` for models, `validate!` for declarative validation,
and `#[controller]` for handlers with optional `.await` on recognized calls.
The [API philosophy](../API_PHILOSOPHY.md) describes how to combine these
helpers with explicit Rust handlers and extractors.

This checkout targets `1.0.0-rc.3`. The [installation guide](Installation.md)
shows how to use the pinned toolchain and a local checkout with the controller
and server entry points used here.

## Write a standalone script

The [script guide](Scripts.md) targets development revision `44b7502`.
Use `use rf::script::*;` for one-shot tasks. With a configured database,
`let users = DB::table("users").get();` returns the rows directly.
Start with the [runnable SQLite example](Scripts.md#run-your-first-script)
or [protect a release](Scripts.md#protect-a-release). Script calls block and
panic on wrapped errors. Use the application prelude for HTTP handlers.

## Start with the blog

From the root of the checkout, run:

```sh
cargo run --locked -p blog-slice
```

Follow the [Quick Start](Quick-Start.md) to create and read a post. The
[complete application](../../README.md#the-complete-application) uses
`rf::run` from a regular `fn main()`. Use `rf::app()` for an in-process test
or to add middleware to the axum router. Both enable request capture.
`validate!` gives the handler the submitted fields that were checked by rules,
and `AppResult` maps validation errors to HTTP 422.

The demo uses in-memory SQLite. The [reference application](../../examples/reference-app/README.md)
shows persistent SQLite and PostgreSQL configuration, authentication, migrations,
health checks and metrics.

## Package maturity

The [tier roster](../TIERS.md) lists 34 stable, 71 beta, 8 experimental and
9 compatibility-shim packages under `crates/` and `extensions/`.
See the [stable core reference](../STABLE_CORE.md) for the core API and the
[release history](../../CHANGELOG.md) for version changes.

## Wiki pages

| Page | What you'll find |
|------|-----------------|
| [Installation](Installation.md) | Pinned toolchain and local checkout setup |
| [Quick-Start](Quick-Start.md) | Step-by-step first app tutorial |
| [Laravel-Syntax](Laravel-Syntax.md) | DX-layer guide: Model!, validate!, facades, request globals |
| [Features](Features.md) | Full capability list with maturity tags (stable / beta / experimental) |
| [API-Documentation](API-Documentation.md) | Per-module API reference tables |
| [Examples](Examples.md) | Annotated example apps from `examples/` |
| [Migration-Guide](Migration-Guide.md) | Moving from axum, Actix-web, or Rocket |

---

## Key repo docs

| Doc | Purpose |
|-----|---------|
| [docs/STABLE_CORE.md](../STABLE_CORE.md) | Stable API reference |
| [docs/API_PHILOSOPHY.md](../API_PHILOSOPHY.md) | Two-layer framing and honest trade-offs |
| [docs/TIERS.md](../TIERS.md) | Complete crate maturity roster (34 stable / 71 beta / 8 experimental / 9 stub) |
| [docs/COOKBOOK.md](../COOKBOOK.md) | Task-oriented recipes with CI-tested snippets |
| [docs/RELEASING.md](../RELEASING.md) | SemVer policy, MSRV, deprecation policy |
| [SECURITY.md](../../SECURITY.md) | Security policy and responsible disclosure |
| [CHANGELOG.md](../../CHANGELOG.md) | Release history and known limitations |

---

## Example applications

The `examples/` directory contains runnable applications.

| App | Surfaces exercised |
|-----|--------------------|
| [Blog slice](../../examples/blog-slice/src/main.rs) | In-memory SQLite, controller handlers, validation and request capture |
| [Reference app](../../examples/reference-app/README.md) | Auth, CRUD, cache, storage, queue, mail, health and metrics |
| `examples/rest-crud-resource/` | Full CRUD lifecycle with `resource!` routing |
| `examples/taskflow/` | Relations, pagination, search, `require_auth` |
| `examples/validated-signup/` | `validate!` DSL and `ValidatedJson<T>` extractor |
| `examples/auth-demo/` | JWT login flow, `require_auth` middleware |
| `examples/realtime-chat/` | WebSocket broadcast, room isolation |
| `examples/jobs-offline/` | `MemoryQueue` + `Worker`, no Redis required |
| `examples/i18n-localized-api/` | `AcceptLanguage` extractor, plural rules |
| `examples/facades-demo/` | All facades wired together |

---

## System requirements

- **Rust** · Use the [pinned toolchain](../../rust-toolchain.toml) for this checkout
- **Database** · The blog uses bundled SQLite. The reference app supports persistent SQLite and PostgreSQL.
- **Cache and queue** · Redis is optional for applications that configure it.

---

## Community

- **Repository**: https://github.com/Chregu12/RustForge
- **Issues**: https://github.com/Chregu12/RustForge/issues
- **Security**: see [SECURITY.md](../../SECURITY.md)
- **License**: MIT OR Apache-2.0
