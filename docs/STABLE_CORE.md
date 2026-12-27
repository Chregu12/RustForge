# RustForge v1 Stable Core — API Contract

The [crate tiers](TIERS.md) and [release policy](RELEASING.md) define the
supported surface. The `rf` crate exports the default facade set, including
event streams via `rf-response`. Enable `rf/providers` for service providers
or `rf/http-client` for the outbound `Http` facade. The `rf/full` feature
enables these two options. Other integrations have their own feature flags
or extension crates. The separate `rf-full` package aggregates extensions.
See the [current coverage matrix](LARAVEL_13_PARITY.md) for tested behavior.

## Quick-start: the single import

```rust
use rf::prelude::*;
```

`rf::prelude` re-exports the entire stable surface listed below. One `use` statement
is sufficient for typical handler files. The `rf` crate (`crates/rf`) is the umbrella;
all items flow from the individual stable crates described in the Capabilities section.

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

`Application::from_routes(rf::global_router())` builds the registered Axum
routes and wires the request facade. It includes request IDs, traced route
patterns, security headers, request timeouts, and graceful shutdown on
SIGINT or SIGTERM. Use `Application::from_router(router)` for an existing
Axum app, or `into_router()` to exercise the middleware in a test.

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
| `download_async(path)` | Open and stream an authorized regular file asynchronously |
| `Response` | Construct a `ResponseBuilder` that implements `IntoResponse` |
| `Response::event_stream` | Send incremental updates followed by a completion event |
| `Response::stream_download` | Stream generated bytes as a file attachment |

For async outbound requests enable `rf/http-client`. The
[facade](../extensions/rf-http-client/README.md) provides scoped clients
and strict test doubles with `Http::with_fake`.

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
| `precognitive_json` | `rf_validation::precognitive_json` | Axum middleware to validate an opted-in JSON request before the write handler |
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
| `DB` | `rf_orm::DB` | Facade: `DB::table("users").where_eq("id", 1).first().await` |
| `DatabaseManager` | `rf_orm::DatabaseManager` | Manages connection pool; used in `AppState` |
| `QueryBuilder` | `rf_orm::QueryBuilderFacade` | Fluent query builder returned by `DB::table` |
| `Model` (trait) | `rf_orm::ModelFacade` | Model trait for the facade query builder |
| `Transaction` / `TransactionExt` | `rf_orm::Transaction` | Async transaction blocks |
| `SoftDelete` | `rf_orm::SoftDelete` | Soft-delete mixin |
| `migration! { … }` | `rf_macros::migration` | Schema migration DSL |

Call `DB::connection` at startup with a native SQLite file path,
`:memory:`, or a PostgreSQL or MySQL URL. Use `DB::register_connection`
and `DB::using` for independent pools. Configure read routing with
`DB::register_read_write`. The [database guide](../crates/rf-orm/README.md)
covers transaction scope, replica selection and SQL limitations.
PostgreSQL inserts returning an ID expect a column named `id`. The
[facade suite](../crates/rf-orm/tests/facade_sql.rs) checks exact decimal
values and rollbacks on real databases.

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
| `Queue` (trait) | `rf_queue::Queue` | Enqueue with `push`, use `reserve_job` and `finish_job` to preserve the receipt |
| `Job` (alias `QueueJob` in prelude) | `rf_queue::Job` | Trait to implement on job structs; `handle(&self) -> Result<()>` |
| `MemoryQueue` | `rf_queue::MemoryQueue` | Zero-config in-process driver; panic-isolated, DLQ-capable |
| `Worker` | `rf_queue::Worker` | `work_once`, `start` and `start_until` support bounded execution, a continuous pool and graceful shutdown |
| `dispatch(queue, job)` | `rf_queue::dispatch` | Dispatch onto a supplied driver |
| `Jobs` | `rf_queue::Jobs` | Global dispatch with routes by concrete job type and named drivers |

The [rf-queue guide](../crates/rf-queue/README.md) covers in-process
delivery, optional Redis drivers and lease recovery. The separate `rf-jobs`
worker has its own payload format and registry.

Configure the routes at application startup. For example,
`Jobs::route::<SendReceipt>("receipts")?` uses the default driver, and
`Jobs::route_to::<GenerateReport>("reports", "analytics")?` uses the named
driver installed by `Jobs::register_connection("analytics", driver)?`.
Configure a worker with `Jobs::connection("analytics")?` and the queue
name `reports`. `Jobs::dispatch_on(job, "default", "manual")?` supplies
the connection and queue for a single dispatch. Global delayed dispatch and
`Job::dispatch_now()` also use registered type routes. Set a non-default
`Job::queue()` to override the route's queue name.

Jobs can declare an ordered list of `Job::routing_groups()` for
`Jobs::route_group("billing", Some("receipts"), None)?`. A concrete type
route takes priority. Use
`Jobs::forward("receipts", Some("outbound"), Some("analytics"))?` to
send new dispatches for `receipts` to another queue and connection. An
explicit `dispatch_on` connection takes priority over the forwarding rule.

Use `Jobs::enqueue(job, None, Duration::ZERO).await` from async handlers.
`Jobs::dispatch_after_response` schedules best-effort in-process work.
The [queue contract](../crates/rf-queue/README.md) documents worker events,
queue inspection, persistent drivers, leases and recovery.

The prelude exports `Concurrency`, `Process` and `ProcessPipeline`. The
[process API](../crates/rf-core/README.md) accepts native commands, bounded
output, deadlines and task-local fakes.

**Example:** `examples/jobs-demo/`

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

### Request failures and diagnostic context

`rf::Application::with_exceptions` accepts an `rf::Exceptions` policy. For
`AppError`, reporting runs before rendering. `dont_report(status)` suppresses
reporting for a status, `render` can supply a custom response and `respond`
can attach headers. Keep debug disabled in production. The default problem
response identifies the route template and trace and suppresses internal errors.
A panic that unwinds during request handling enters this policy. Panics that abort
the process, errors in a background task, middleware returning a completed response
and streaming failures after headers are sent need their own handling.

`rf::Context` is scoped per request or worker attempt. Use `add` for public
diagnostic fields, `add_hidden` for local values, and `share` to copy an
approved scalar into a queued job. The [channel guide](../crates/rf-logging/README.md)
and [job context guide](../crates/rf-queue/README.md) cover scope, redaction and
retention. Explicitly pass state into child tasks that need it.

### 14. Helpers

`rf-global-helpers` is stable. `rf-collections`, `rf-helpers` and `rf-console` retain their beta tier.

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
| `once`, `once_async` | `rf` | Memoize by call site inside each application request |
| `method_field`, `MethodOverride` | `rf` | Enable HTML method overrides with `Application::with_method_override` |
| `Arr`, `Str`, `Stringable`, `Number` | `rf` with `helpers` | Typed array access, Unicode transformations and localized numbers |
| `Prompts`, `Question` | `rf` with `console` | Interactive, scripted or explicit default answers |

[Collection examples](../crates/rf-collections/README.md) cover keyed collections
and lazy pipelines. The [HTTP helpers](../crates/rf-global-helpers/README.md)
document session flash, redirects, named links, scoped values and form overrides.
The [value helpers](../extensions/rf-helpers/README.md) and
[interactive console](../extensions/rf-console/README.md) document the two
optional feature groups. Both are included in `rf/full`.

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
