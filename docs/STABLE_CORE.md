# RustForge v1 Stable Core — API Contract

> **Cross-references:** [docs/TIERS.md](TIERS.md) — tier definitions and the full crate roster;
> [docs/RELEASING.md](RELEASING.md) — SemVer policy and the canonical stable surface list.
>
> **Cycle-24 change (1.0.0-rc.3):** `crates/rf` is now CORE ONLY — zero deps on
> `extensions/` crates. Extension surfaces (Blade, Inertia, SSE, API resources,
> Cashier, MCP, Nightwatch, Passport, Nova, Horizon, Gate/Policy) are available
> via `extensions/rf-full`. Swap your `rf` dep for `rf-full` to restore the old
> full surface. See [docs/EXTENSIONS_EXTRACTION_PLAN.md](EXTENSIONS_EXTRACTION_PLAN.md)
> Phase 3 for full details.

This document defines the **precise v1 API contract** for the RustForge stable core.
Every entry point listed here is grep-verified to exist in the source tree at the
time of writing. Adding items to this document (or to the `rf::prelude`) is an
additive, backward-compatible change. Removing or renaming items requires a MAJOR
version bump.

---

## Quick-start: the single import

```rust
use rf::prelude::*;
```

`rf::prelude` imports the most common handler APIs. The tables also identify
APIs available through explicit module or crate imports. Start with the
[complete blog application](../README.md#the-complete-application) and the
[installation instructions](wiki/Installation.md).

---

## Capabilities

### 1. Routing

**Crate:** `rf-routing` (**stable** tier — this is the routing facade the
`rf::prelude` exposes: `get/post/put/delete/patch`, `resource`, `Route`,
`global_router`)

**Prelude entry points** (grep-verified in `crates/rf-routing/src/`):

| Item | Location | Description |
|------|----------|-------------|
| `get(path, handler)` | `rf_routing::get` | Register GET handler on the global router |
| `post(path, handler)` | `rf_routing::post` | Register POST handler |
| `put(path, handler)` | `rf_routing::put` | Register PUT handler |
| `patch(path, handler)` | `rf_routing::patch` | Register PATCH handler |
| `delete(path, handler)` | `rf_routing::delete` | Register DELETE handler |
| `resource!(path, Controller { … })` | `rf_routing::resource` | Register RESTful handlers |
| `Route` (alias `RouteFacade`) | `rf_routing::RouteFacade` | HTTP verbs, `any` and `match_methods` accept functions with optional `.name(...)` and `.middleware(guard)`. String labels only create descriptors. |
| `routes!` | `rf_macros::routes` | [Nested groups](wiki/Laravel-Syntax.md#protecting-routes) with callable handlers, prefixes and ordered middleware |
| `rf::global_router()` | `rf_routing::global_router` | Returns the global `GlobalRouter` |
| `GlobalRouter` | `rf_routing::GlobalRouter` | Holds registered routes, builds `axum::Router` |
| `rf::app()` | `rf::app` | Build the registered routes as an axum router with request capture |
| `rf::run(address)` | `rf::run` | Own a Tokio runtime and serve the registered routes |
| `rf::serve(listener, router).await` | `rf::serve` | Serve a router on the existing Tokio runtime and drain active requests on shutdown |

**Build the axum app:**
```rust
let app = rf::app();
```

**Example:** `examples/blog-slice/` · `examples/rest-crud-resource/` · `examples/laravel-syntax-simple/`

---

### 2. Request / Response

**Crates:** `rf-request` (stable) · `rf-response` (stable)

#### Request globals (task-local, requires `capture_request` middleware)

Grep-verified in `crates/rf-request/src/context.rs`:

| Function | Signature | Description |
|----------|-----------|-------------|
| `input(key)` | `fn input<T: DeserializeOwned>(key: &str) -> Option<T>` | Read a matched path parameter, body field or query parameter, in that order |
| `has(key)` | `fn has(key: &str) -> bool` | Check field presence |
| `file(name)` | `fn file(name: &str) -> Option<UploadedFile>` | Access an uploaded file |
| `all()` | `fn all() -> HashMap<String, Value>` | All input fields as a map |
| `capture_request` | `async fn capture_request(req, next) -> Response` | Populate the request task-local. Installed by `rf::app()` and `rf::run()`. |

JSON and URL-encoded forms are replayed for downstream extractors. Multipart is
consumed into fields and uploads. Other body streams pass through to the handler.
Parsed bodies use a 10 MiB limit. Exceeding it returns HTTP 413, and malformed
or unreadable parsed bodies return HTTP 400. Request globals require a request
scope and panic when called outside it.

#### Response helpers

Grep-verified in `crates/rf-response/src/`:

| Item | Description |
|------|-------------|
| `json(data)` | Build an `application/json` response from any `Serialize` value |
| `view(name, data)` | Render `resources/views/<name>.blade.html`, return `text/html` |
| `Head::title("News")` | Set [request metadata](HEAD.md) for `@head` in a built-in view or `Head::render()` in a custom layout |
| `back()` | Redirect to the Referer / `/` |
| `download(path)` | Serve file bytes with `Content-Disposition` |
| `Response` | Response factory. Methods such as `Response::json` return a builder implementing `IntoResponse`. |

**Example:** `examples/blog-slice/` · `examples/validated-signup/`

---

### 3. Validation

**Crates:** `rf-validation` (stable) · `rf-validation-derive` (stable)

| Item | Crate | Description |
|------|-------|-------------|
| `validate! { field: rule.modifier, … }` | `rf_macros::validate` | Typed validation DSL; returns `Result<ValidatedData, ValidationErrors>` |
| `#[derive(Validate)]` | `rf_validation_derive::Validate` | [Struct rules](GETTING_STARTED.md#validate-a-typed-request), including conditional presence, dates, numbers, nested objects and lists |
| `Precognition::json(rules)` | `rf::Precognition` | [JSON preview and submit middleware](PRECOGNITION.md). The rules factory returns `ValidationRules`. |
| `ValidatedData` | `rf_validation::ValidatedData` | Handler argument for checked fields. Missing middleware returns 500. |
| `ValidatedJson<T>` | `rf_validation::ValidatedJson` | axum extractor that validates JSON body against `T: Validate` |
| `ValidationErrors` | `rf_validation::ValidationErrors` | Structured per-field error map |
| `FieldError` | `rf_validation::FieldError` | Per-field error detail |
| `Validator::make(data, rules)` | `rf_validation::Validator` | [Manual validation](wiki/Laravel-Syntax.md#manual-validation) with optional await inside supported macros |

`ValidatedData` contains submitted fields that have validation rules. It omits
missing optional fields. `bool` and `boolean` accept JSON booleans, integers
`0` and `1`, and the strings `"0"` and `"1"`. The value keeps its original
representation. Returning validation errors through `AppResult` produces HTTP
422 with per-field errors.

**Built-in rule types (48+):** `string`, `integer`, `float`, `boolean`, `email`,
`url`, `uuid`, `date`, `min`, `max`, `between`, `required`, `nullable`, `unique`,
`confirmed`, `in`, `not_in`, `regex`, `alpha`, `alpha_num`, `numeric`, `json`,
`image`, `mimes`, `max_file_size` (+ `kb(n)` / `mb(n)` helpers), and more.

**Example:** `examples/validated-signup/` · `examples/laravel-syntax-complete/`

---

### 4. ORM

**Crate:** `rf-orm` (stable), with Eloquent sugar in `rf-eloquent` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Model!(T: fields)` / `Model!(T { … })` | `rf_macros::Model` | Declare a model + table mapping + DTO types |
| `create!(Model, field = val, …)` | `rf_macros::create` | Insert and return `Result<serde_json::Value, String>` |
| `find!(Model, id)` | `rf_macros::find` | Select by primary key and return `Result<Option<serde_json::Value>, String>` |
| `Post::findOrFail(id)` | `rf_orm::facade::Model` | Required row. `LookupError` maps absence to 404 and failed queries to 500 in `AppResult` |
| `migration!` | `rf_macros::migration` | Return a reversible create-table migration for `Migrator::add_migration` |
| `update!(Model, id, field = val, …)` | `rf_macros::update` | UPDATE by primary key |
| `delete!(Model, id)` | `rf_macros::delete` | DELETE by primary key |
| `DB` | `rf_orm::DB` | Facade. For example, `DB::table("users").r#where("id", 1).first().await`. |
| `DatabaseManager` | `rf_orm::DatabaseManager` | Manages connection pool; used in `AppState` |
| `QueryBuilder` | `rf_orm::QueryBuilder` | Fluent query builder returned by `DB::table` |
| `Model` (facade trait) | `rf_db_facade::Model` | Trait generated by `Model!` for facade queries |
| `Transaction` / `TransactionExt` | `rf_orm::Transaction` | Async transaction blocks |
| `SoftDelete` | `rf_orm::SoftDelete` | Soft-delete mixin |
| `migration! { … }` | `rf_macros::migration` | Schema migration DSL |

`#[controller]`, `#[auto_await]` and `#[await_calls(custom_name)]` are in
`rf::prelude`. They resolve recognized method calls and preserve explicit
`.await`. Laravel-style query filters use `r#where` or `filter` in regular Rust.

> **Database support (SQLite + Postgres):** the `Model!` / `create!` / `find!` /
> `update!` / `delete!` DX macros and the `DB` facade run on **SQLite** (rusqlite,
> the default/in-memory) **or Postgres** (sqlx `PgPool`, bridged to the sync facade
> via `AsyncBridge`). Call `DB::connection(&target)?` before running migrations.
> Connection targets with a `postgres://` or `postgresql://` prefix select
> PostgreSQL; SQLite targets include file paths and `:memory:`. The reference
> application reads `DATABASE_URL` and connects explicitly. **Caveats on the
> Postgres path:** (1) the primary key column must be named
> `id` (the framework convention; `RETURNING id`); (2) `NUMERIC`/`DECIMAL` columns
> are not decoded to JSON yet — cast to `TEXT` in the query (`col::TEXT`) or use
> `FLOAT8`. Postgres transactions **are** ACID-atomic: `begin`/`commit`/`rollback`
> hold a single dedicated pool connection for the transaction's lifetime. Keep
> facade transactions on one OS thread until commit or rollback. Use the explicit
> asynchronous database API for transactions that span suspension points.

The default `rf` features are `sqlite`, `s3` and `views`. Without `sqlite`, initialize
`DB` explicitly with a PostgreSQL URL. Local storage remains available. The
`mysql` feature enables SeaORM's connector only. See the
[driver configuration](PRODUCTION_BACKENDS.md#configuration).

**Example:** `examples/blog-slice/` · `examples/phase12-blog/` · `examples/rest-crud-resource/`

---

### 5. Authentication

**Crate:** `rf-auth` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Auth` | `rf_auth::Auth` | Facade: `Auth::user()`, `Auth::check()`, `Auth::login(user)`, `Auth::logout()` |
| `require_auth` | `rf_auth::require_auth` | axum middleware; validates the `Authorization: Bearer <jwt>` token via `JwtManager`, sets the per-request `Auth` scope, rejects with JSON 401 on missing/invalid/expired token |
| `require_auth_with` | `rf_auth::require_auth_with` | Accepts an `Arc<JwtManager>` for `.middleware(require_auth_with(jwt))` |
| `JwtManager` | `rf_auth::JwtManager` | Issue and verify JWT tokens |
| `Claims` | `rf_auth::Claims` | JWT claims struct |
| `PasswordHasher` | `rf_auth::PasswordHasher` | bcrypt/argon2 password hashing (wraps `rf-global-helpers::Hash`) |
| `Guard` | `rf_auth::Guard` | Auth guard trait for custom auth strategies |
| `AuthError` / `AuthResult` | `rf_auth::AuthError` | Auth-specific error/result types |

**Usage:**
```rust
// Protect a route — add as a route layer so auth runs before body extraction
Router::new()
    .route("/api/me", get(me_handler))
    .route_layer(axum::middleware::from_fn(require_auth))
```

**Example:** `examples/auth-paginated-search/` · `examples/auth-demo/`

---

### 6. Configuration

**Crate:** `rf-config` (**stable** tier — `Config` / `AppConfig::from_env` are
re-exported in the prelude and covered by the 1.0 stable surface)

| Item | Location | Description |
|------|----------|-------------|
| `Config` | `rf_config::Config` | Facade: `Config::get("app.name")`, `Config::set(key, val)` |
| `AppConfig` | `rf_config::AppConfig` | Typed config struct loaded from `config/*.toml` + env vars |

---

### 7. Cache

**Crate:** `rf-cache` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Cache` (alias `CacheFacade`) | `rf_cache::CacheFacade` | Facade: `Cache::get(key)`, `Cache::put(key, val, ttl)`, `Cache::forget(key)`, `Cache::remember(key, ttl, \|\| val)` |
| `Cache` (trait) | `rf_cache::Cache` | The driver trait; implement for custom backends |
| `MemoryCache` | `rf_cache::MemoryCache` | In-process memory driver (default, zero-config) |
| `RedisCache` | `rf_cache::RedisCache` | Shared client from `Cache::redis(url, prefix).await?`. Enable `redis-cache` on `rf` or `redis-backend` on `rf-cache` |
| `CacheManager` | `rf_cache::CacheManager` | Manages multiple named cache stores |

**Example:** `examples/facades-demo/`

---

### 8. Queue / Background Jobs

**Crate:** `rf-queue` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Queue` (trait) | `rf_queue::Queue` | Driver methods include `push`, `reserve`, `complete`, `retry`, `fail` and `failed` |
| `Job` (alias `QueueJob` in prelude) | `rf_queue::Job` | Trait to implement on job structs; `handle(&self) -> Result<()>` |
| `MemoryQueue` | `rf_queue::MemoryQueue` | Zero-config in-process driver; panic-isolated, DLQ-capable |
| `Worker` | `rf_queue::Worker` | `work_once` processes one job. `run_until` finishes in-flight reservations on shutdown. Backend errors reach the caller. |
| `Jobs` | `rf::Jobs` | Async dispatch with optional await inside controllers. Configure the shared driver via `Jobs::set_queue`. |
| `TransactionalQueue` | `rf::TransactionalQueue` | Saves a job in a facade transaction on SQLite or PostgreSQL. Expired reservations are reclaimed on polling. [Setup and retry](PRODUCTION_BACKENDS.md#transactional-queue) |
| `DatabaseQueue` | `rf_queue::DatabaseQueue` | Enable `database-queue` on `rf`. The [SQLite tests](../crates/rf-queue/tests/database_retry.rs) cover retries and reopening. |

The lower-level `rf_queue::Jobs` offers synchronous dispatch for plain Rust
and `dispatch_async` for callers that need a typed queue error. The Redis
scheduler in `rf-jobs` uses its own manager. See the [queue guide](wiki/Laravel-Syntax.md#queue-and-background-jobs).

---

### 9. Mail

**Crate:** `rf-mail` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Mail` | `rf::Mail` | `Mail::to(addr).subject(s).text(b).send()?` |
| `Mail::send_with_key` | `rf::Mail` | Repeated attempts share one local file while it is retained. SMTP can deliver again. |
| `Mail::smtp` and `Mail::smtp_with_root_certificate` | `rf::Mail` | [Configure implicit TLS](PRODUCTION_BACKENDS.md#mail-delivery) with an optional private root. |
| `Mailable` | `rf_mail::Mailable` | Trait for typed mailable objects |
| `MailableAsync` | `rf_mail::MailableAsync` | Async variant of `Mailable` |
| `MessageBuilder` | `rf_mail::MessageBuilder` | Fluent message construction |
| `MailBuilder` | `rf_mail::MailBuilder` | Alternative builder API |
| `SmtpMailer` / `FileMailer` | `rf::services::mail` | SMTP and local mailbox transports |

---

### 10. Storage

**Crate:** `rf-storage` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Storage` (alias `StorageFacade`) | `rf_storage::StorageFacade` | Synchronous default local disk with `Storage::put(path, bytes)`, `Storage::get(path)`, `Storage::delete(path)` and `Storage::exists(path)`. |
| `Storage::disk(name)` | `rf_storage::StorageDisk` | Register with `Storage::configure_local_disk` or `Storage::configure_s3_disk`. [Named disk methods](wiki/Laravel-Syntax.md#storage-facade) accept optional await inside supported macros. Operations on unknown names return an error. |
| `Storage` (trait) | `rf_storage::Storage` | Driver trait for custom backends |
| `LocalStorage` | `rf_storage::LocalStorage` | Local-filesystem driver; path-traversal-safe |
| `MemoryStorage` | `rf_storage::MemoryStorage` | In-process driver for tests |
| `S3Storage` / `S3Config` | `rf_storage::S3Storage` | Requires the `s3` feature. Built-in [S3 driver](PRODUCTION_BACKENDS.md#storage) with bounded reads and signed downloads. |

---

### 11. Events

**Crate:** `rf-events` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `Event` (alias `EventFacade`) | `rf_events::EventFacade` | Facade: `Event::dispatch(name, data)`, `Event::listen(name, \|data\| …)` |
| `EventDispatcher` | `rf_events::EventDispatcher` | Type-keyed async dispatcher; listener panics isolated |
| `EventManager` | `rf_events::EventManager` | Sync global bus backing the `Event` facade |
| `EventListener` | `rf_events::EventListener` | Async listener trait |
| `EventListenerFor<E>` | `rf_events::EventListenerFor` | Typed listener trait for event `E` |

---

### 12. Facades (consolidated)

**Crate:** `rf-facades` (stable)

`use rf::facades::*` brings all facades into scope at once:
`Route`, `Auth`, `DB`, `Cache`, `Event`, `Storage`, `Log`, `Mail`, `Session`,
`Config`, `View` (with `views`), `Head`, `Precognition`, `Validator`.

Alternatively each facade is available through `use rf::prelude::*` (preferred).

---

### 13. Error Handling

**Crate:** `rf-core` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `AppError` | `rf_core::AppError` | Framework error; implements `axum::IntoResponse` (renders RFC 7807 JSON) |
| `AppResult<T>` | `rf_core::AppResult` | `Result<T, AppError>` — use as handler return type for `?`-ergonomics |
| `OrNotFound` (trait) | `rf_core::OrNotFound` | `.or_404()` on `Option<T>` and `Result<Option<T>, E>` |
| `RfResult` | prelude alias | `rf_errors::Result<T>` — one-parameter alias; named `RfResult` in prelude to avoid shadowing `std::result::Result` |
| `RustForgeError` | `rf_errors::RustForgeError` | Rich multi-variant error type with structured context |

**`?`-based handler pattern:**
```rust
async fn show_post(Path(id): Path<i64>) -> AppResult<impl IntoResponse> {
    let post = find!(Post, id).or_404()?;
    Ok(json(post))
}
```

---

### 14. Helpers

**Crates:** `rf-global-helpers` (stable) · `rf-helpers` (stable)

| Item | Location | Description |
|------|----------|-------------|
| `now()`, `today()`, `Date` | `rf::Date` | [UTC time, local conversion and scoped clocks](wiki/Laravel-Syntax.md#dates-and-time-zones) |
| `Hash::make(pw)` | `rf_global_helpers::Hash` | BCrypt/Argon2 password hashing |
| `Hash::check(pw, hash)` | `rf_global_helpers::Hash` | Verify a password against a hash |
| `redirect(path)` | `rf_global_helpers::redirect` | Carry messages, old input and field errors to the next request with [session middleware](SESSIONS.md) |
| `back()` | `rf_global_helpers::back` | Redirect to previous page |
| `csrf_token()` | `rf_global_helpers::csrf_token` | Generate a CSRF token string |
| `csrf_field()` | `rf_global_helpers::csrf_field` | HTML hidden-input for CSRF |
| `Collection<T>` | `rf_collections::Collection` | Laravel-style collection with `map`, `filter`, `pluck`, `first`, `paginate`, … |
| `collect(iter)` | `rf_collections::collect` | Convert any iterator into a `Collection` |

---

## Explicit imports and extensions

The prelude covers common handler APIs. Use explicit imports or the extension
umbrella for the following surfaces.

| Item | Reason |
|------|--------|
| `Pest` / `Cashier` / `Mcp` / `Nightwatch` | Optional extensions available through `rf-full` or their own crates |
| `rf-nova` / `rf-swagger` / `rf-telescope` | Experimental tier — no 1.x API guarantee |
| `rf-breeze` / `rf-vite` / `rf-livereload` | Experimental tier — dev/scaffold tooling |
| `rf-socialite` / `rf-ai` / `rf-vector` | Beta extensions |
| `ValidationErrors` | Import from `rf::data::validation`. The prelude exports `ValidatedJson`, `ValidatedData` and `ValidationRules`. |
| `global_router`, `app`, `run`, `serve` | Available at the `rf` crate root |
| `rf_errors::Result` (bare name) | Deliberately renamed to `RfResult` in prelude to prevent shadowing `std::result::Result` |

---

## Prelude completeness check

The following stable-tier items are re-exported through `use rf::prelude::*`:

- **Routing:** `get`, `post`, `put`, `patch`, `delete`, `resource!`, `Route`
- **Request:** `input`, `has`, `file`, `all`
- **Response:** `json`, `view`, `back`, `download`, `Response`
- **Validation:** `validate!`, `#[derive(Validate)]`
- **Handlers:** `#[controller]`, `#[auto_await]`, `#[await_calls]`, `controller_block!`, `IntoResponse`, `StatusCode`
- **ORM:** `Model!`, `create!`, `find!`, `update!`, `delete!`, `DB`, `QueryBuilder`
- **Auth:** `Auth`, `require_auth`
- **Cache:** `Cache` (facade)
- **Queue.** `Jobs`, `Queue`, `QueueJob`, `JobHandler`, `QueueError`, `MemoryQueue`, `TransactionalQueue`, `Worker`
- **Mail:** `Mail`
- **Storage:** `Storage`, `StorageDisk` and `S3Config` (with `s3`)
- **Events:** `Event`
- **Config:** `Config`
- **Helpers:** `Hash`, `redirect`, `csrf_token`, `csrf_field`, `Collection`, `collect`
- **Errors:** `AppError`, `AppResult`, `OrNotFound`, `RfResult`, `RustForgeError`
- **Session / View:** `Session`, `View` (with `views`)

Import these items with `use rf::prelude::*`. The prelude supplies Serde for
the derives generated by `Model!`. For the synchronous server entry point, `rf::run` owns the
Tokio runtime.

---

## NOT in contract: internal / infra crates

The following crates are used internally by the stable surface but are not
themselves part of the v1 API contract and may change without a MAJOR bump:

`rf-async-bridge`, `rf-db-facade`, `rf-auth-facade`, `rf-cache-facade`,
`rf-event-facade`, `rf-mail-facade`, `rf-route-facade`, `rf-storage-facade`,
`rf-model-macro`, `rf-macros` (macro expansion details only), `rf-global-helpers`
(exposed via the `rf::helpers` module but not a first-class stable surface),
`rf-collections` (exposed via `rf::data` and prelude; stable items: `Collection`,
`collect`, `LazyCollection`).
