# Laravel-style RustForge syntax

## Standalone scripts

The [script guide](Scripts.md) targets development revision `44b7502`.
Use a plain `fn main()` for one-shot tasks. This example assumes an
existing SQLite database with a `users` table.

```rust
use rf::script::*;

fn main() {
    DB::connection("app.sqlite");
    let users = DB::table("users").get();
    let count = Cache::remember("users:count", 60, || users.len());
    println!("{count} users");
}
```

The [self-contained example](Scripts.md#run-your-first-script) creates its
own table. Script facades wait for completion and panic on wrapped errors.
For recoverable errors use the application API below.

## Web controllers

The [blog example](../../examples/blog-slice/src/main.rs) uses the prelude for routing, request inputs, validation, models, and responses.

```rust
use rf::prelude::*;

Model!(Post: title, body);

struct Posts;

#[controller]
impl Posts {
    pub fn show() -> AppResult<impl IntoResponse> {
        let id = input::<i64>("id").or_404()?;
        Ok(json(Post::findOrFail(id)?))
    }

    pub fn store() -> AppResult<impl IntoResponse> {
        let data = validate! { title: string.max(100), body: string }?;
        Ok(json(Post::create(data)?).status(StatusCode::CREATED))
    }
}
```

Register these methods with `Route::get("/posts/{id}", Posts::show).name("posts.show")` and `Route::post("/posts", Posts::store)`. Passing a controller function registers a live handler. String labels only describe routes. Use the [route tests](../../crates/rf-routing/tests/facade_handlers.rs) to see all six HTTP methods and URL generation. The braces bind `id` as a route parameter. For this route, the path value wins when the query string also contains `id`. The `.or_404()?` handles a missing or invalid ID. `findOrFail` returns a `LookupError` that maps a missing row to 404 and a failed query to 500 in `AppResult`.

Use `put`, `patch`, and `delete` from the same prelude to register handlers for those HTTP methods. Register routes before building or serving the app.

`#[controller]` turns public methods into async handlers and resolves known framework calls such as `Post::find` and `Post::create`, so these methods can use `?` directly. `validate!` reads the current request and returns `ValidatedData` containing only fields that were present and checked by the rules. In this example, only `title` and `body` flow into `Post::create`.

See the [PHP and Rust comparison](../LARAVEL_SYNTAX_AUDIT.md) for common porting mistakes and the [feature matrix](../LARAVEL_PARITY.md) for an assessment of each Laravel 13 chapter.

## Async calls outside controllers

With `rf::prelude::*`, use `#[auto_await]` for standalone async helpers. It makes a function async
when needed. You can mix implicit and explicit awaits in the same function.

```rust
#[auto_await]
fn mixed_queries() -> AppResult<String> {
    let implicit = DB::table("posts").filter("id", 1).first()?.or_404()?;
    let explicit = Post::find(1).await?.or_404()?;
    assert_eq!(implicit, explicit);
    Ok(format!("First post: {}", Post::findOrFail(1)?))
}
```

Calls are recognized by name. Use `#[await_calls(fetch_report)]` in place of
`#[auto_await]` to include a custom function. The transformer also recognizes
positional and named arguments of `format!` with a literal format string.
The operands of `assert!`, `assert_eq!` and `assert_ne!` also support
implicit awaits. With `serde_json::json!` or `rf::prelude::serde_json::json!`,
you can mix both styles in nested object and array values.

```rust
#[auto_await]
fn post_payload(id: i64) -> AppResult<serde_json::Value> {
    Ok(serde_json::json!({
        "posts": [{ "current": Post::find(id)?.or_404()? }],
        "count": DB::table("posts").count().await?,
    }))
}
```

Use the qualified JSON macro path for this syntax. JSON object keys,
synchronous closures and other macro tokens keep their original meaning.
For other macros, assign query results to variables first. The
[expression tests](../../crates/rf/tests/auto_await_expressions.rs) cover
both await styles and error propagation.

## Dates and time zones

Use `now()` for an instant and `today()` for the UTC calendar date. To show a
local time, choose an IANA zone such as `Europe/Zurich`. RF bundles the time
zone database for deployments without system zone files.

```rust
use rf::prelude::*;

fn zurich_time() -> Result<String, jiff::Error> {
    let local = Date::in_timezone("Europe/Zurich")?;
    Ok(local.strftime("%Y-%m-%d %H:%M %:z").to_string())
}

#[auto_await]
fn check_clock() -> Result<(), jiff::Error> {
    let fixed = Date::parse("2026-03-29T01:30:00Z")?;
    Date::with_now_async(fixed, async {
        assert_eq!(now(), fixed);
        assert_eq!(today().to_string(), "2026-03-29");
        assert_eq!(zurich_time()?, "2026-03-29 03:30 +02:00");
        Ok::<(), jiff::Error>(())
    })?;
    Ok(())
}
```

`Date::parse` requires a time with an explicit offset. At the daylight
saving change in the example, Zurich has already skipped from 02:00 to
03:00. Use `Date::with_now(fixed, || ...)` for synchronous code.
`Date::with_now_async(fixed, work).await` also works in plain Rust. Time
overrides apply only to these application helpers while the supplied
closure or future runs. The [clock tests](../../crates/rf/tests/date.rs)
cover interleaved futures and cancellation. Separate tasks, SQL clocks,
token checks and queue leases keep using their own time sources.

### Migrating timestamp types

The switch from Chrono changes public Rust types. The prelude re-exports
`jiff`, so an RF-only application can use `jiff::Timestamp` for model fields.
A SeaORM entity instead uses its prelude’s `TimeDateTimeWithTimeZone` alias
for `time::OffsetDateTime`. Use `time::PrimitiveDateTime` for a timestamp
without an offset. Keep the distinction when mapping existing SQL columns.

| Earlier Rust code | Current equivalent |
| --- | --- |
| `Utc::now()` | `now()` for application time, `time::OffsetDateTime::now_utc()` for SeaORM |
| `value.timestamp()` | `value.as_second()` on a Jiff timestamp, `value.unix_timestamp()` on an offset date-time |
| `value.format("%Y-%m-%d")` | `value.strftime("%Y-%m-%d")` on a Jiff timestamp |
| `chrono::Duration::minutes(5)` | `jiff::SignedDuration::from_mins(5)` or `time::Duration::minutes(5)` for SQL models |

Jiff timestamps serialize to strings. To keep RFC 3339 JSON in a custom
SQL model, enable the `serde-well-known` feature of `time` and annotate
the field with `#[serde(with = "time::serde::rfc3339")]`. Optional fields
use `#[serde(default, with = "time::serde::rfc3339::option")]`.
See the [database demo](../../examples/database-demo/src/entities/user.rs).
For the [notification entity](../../crates/rf-notifications/src/entities/notification.rs),
use `MIGRATION_SQL` on SQLite and `MIGRATION_SQL_POSTGRES` on PostgreSQL.
PostgreSQL uses `jsonb` and `timestamptz` for the payload and both instants.
Existing tables are left in place. Check the stored time zone before converting
naive timestamps, then test reads and writes against a restored copy of your data.

## Serve and test the router

After registering routes, call `rf::run("127.0.0.1:3000")?` from an ordinary `fn main`. It creates the runtime and serves the app with request capture enabled.

Use `rf::app()` to build the same Axum router for in-process tests or to add middleware. In a Tokio application with an existing runtime, bind a listener and call `rf::serve(listener, rf::app()).await?`. See the [HTTP entry points](../../crates/rf/src/server.rs) for the signatures.

## Request globals

Routes served through `rf::app()` or `rf::run()` can read request input without a handler argument. On a custom router, install `rf_request::capture_request` after registering the routes.

```rust
use rf::prelude::*;

async fn store() -> impl IntoResponse {
    // Read a body or query field (coerces "2" -> 2 for numeric types).
    let title: Option<String> = input("title");
    let page:  Option<usize>  = input("page");   // "?page=2" -> Some(2)
    let id:    i64            = input("id").unwrap_or(0);  // path param

    // Check presence (does not consume the value).
    if has("draft") { /* field was present */ }

    // Access an uploaded file.
    let avatar = file("avatar"); // Option<UploadedFile>

    // All fields as a map.
    let fields = all(); // HashMap<String, serde_json::Value>

    json(serde_json::json!({ "ok": true }))
}
```

`input`, `has`, `file`, and `all` read the current request's task-local context. They panic when called outside that scope. For a standalone test, supply a context with [`with_request_context`](../../crates/rf-request/src/context.rs), or use the router in an HTTP test as in the [blog example](../../examples/blog-slice/src/main.rs). The map from `all()` contains unvalidated input. Use the `ValidatedData` returned by `validate!` for fields you plan to write to a model.

---

## ORM — Model! macro and CRUD

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Declare `Model!(User: name, email);` with the script import. Then use `find!(User, 1)` or `User::query().order_by_desc("id").get()`.

### Declaring a model

```rust
use rf::prelude::*;

// Concise form — field types default to String.
Model!(Post: title, body);

// Explicit form with a numeric foreign key.
Model!(Comment {
    title:   String,
    body:    String,
    user_id: i64,
});

// With relations.
Model!(Author { name: String });
Model!(Article {
    title:    String,
    body:     String,
    author_id: i64,
    belongsTo author: Author,
});

// With built-in scopes.
Model!(Task {
    title:   String,
    status:  String,
    scope open: where("status", "open"),
});
```

`Model!` generates the entity struct, a `create` DTO, a table mapping (plural snake-case table
name), and a `Model` trait implementation. Create the corresponding tables and columns before using the models. The RF prelude supplies Serde for the generated derives.

### CRUD macros

Use these macros inside an async function. The macro expansion awaits the model method.

```rust
// INSERT — returns Result<serde_json::Value, String>.
// The returned Value includes the auto-assigned `id` field.
let post = create!(Post, title = "Hello", body = "World")?;
let post_id = post["id"].as_i64().unwrap();

// SELECT by PK — returns Result<Option<serde_json::Value>, String>.
let post = find!(Post, post_id)?;  // None if not found

// UPDATE by PK — returns Result<u64, String> (affected rows).
let affected = update!(Post, post_id, title = "Updated")?;
if affected == 0 { /* row not found */ }

// DELETE by PK — returns Result<u64, String> (affected rows).
let deleted = delete!(Post, post_id)?;
if deleted == 0 { /* row not found */ }
```

The `create!` / `update!` / `delete!` macros generate parameterised SQL. The `update!` and `delete!`
macros return the number of affected rows so you can distinguish "not found" (0) from success (>0).

### Eloquent-style methods

The `Model` trait is in `rf::prelude`. In ordinary async functions, await model and query-builder calls.

```rust
let posts = Post::all().await?;     // Vec<serde_json::Value>
let post = Post::find(42).await?;   // Option<serde_json::Value>
let typed = Post::find_typed(42).await?; // Option<Post>

// Eager-load authors for a batch of articles.
let articles = Article::with(&["author"]).get().await?;

// Paginate a query or use the named scope declared above.
let page = Task::query().paginate(10, 1).await?;
let open_tasks = Task::open().get().await?;
```

`Model::find_typed` deserializes the row into the model. A missing row returns `Ok(None)`, and a row that fails deserialization returns an error. With `AppResult`, use `.await?.or_404()?` to preserve that distinction. See the [Model trait](../../crates/rf-orm/src/facade/model.rs) and the [article example](../../examples/rest-crud-resource/src/main.rs).

### Read rows in batches

Use a unique sort order for offset pagination. The example below keeps one
batch in memory. A failed query propagates through `?`. Only the end of the
result returns `Ok(None)`. The table should stay unchanged during the scan,
since inserts and deletes can shift later pages.

```rust
use rf::prelude::*;

#[auto_await]
fn post_count() -> Result<usize, String> {
    let mut posts = DB::table("posts").orderByAsc("id").lazy(100)?;
    let mut count = 0;
    while let Some(_post) = posts.try_next()? {
        // Process the current post here.
        count += 1;
    }
    Ok(count)
}
```

Use `posts.try_next().await?` to show the suspension point explicitly.
Use `posts.try_collect()?` when the remaining rows fit in memory.
The older `next().await` and `collect().await` cannot distinguish a read
error from the end of a result. See the [mixed syntax tests](../../crates/rf/tests/batch_reads.rs).

### Database backends

SQLite and PostgreSQL are enabled by default. If you connect through
SeaORM to MySQL, enable the `mysql` feature on `rf` or `rf-orm`.
The `DB::connection` facade supports the targets in this table.

For [PostgreSQL with local files](../PRODUCTION_BACKENDS.md#configuration),
use `default-features = false` on `rf`. This removes the default SQLite and
S3 drivers. A PostgreSQL URL is then required for `DB::connection`.

The `DB` facade and these model methods use in-memory SQLite by default. Set an explicit connection at startup, before running migrations or registering routes that use the database.

| Argument to `DB::connection` | Backend |
| --- | --- |
| `":memory:"` or `"default"` | Fresh in-memory SQLite |
| `"app.sqlite"` | Persistent SQLite file |
| `postgres://…` or `postgresql://…` | PostgreSQL |

```rust
DB::connection("app.sqlite")?;
```

To configure the connection from the environment, read `DATABASE_URL` in your app and pass it to `DB::connection`. PostgreSQL inserts use `RETURNING id` by default. Use an `id` primary key for these models. When selecting PostgreSQL `NUMERIC` values, cast to `TEXT` for exact decimal text or to `FLOAT8` for approximate JSON numbers.

---

## Migrations and test data

`migration!` builds one reversible migration. Register it on a migrator
connected to your application database. Applying it creates the table
and records the name `create_posts`. Rolling back this migration drops
the table and its contents. Run rollbacks only when that is intended.

```rust
use rf::prelude::*;
use rf::data::{sea_orm::DatabaseConnection, MigrationResult};

#[auto_await]
async fn migrate(db: DatabaseConnection) -> MigrationResult<()> {
    let mut migrator = Migrator::new(db);
    migrator.add_migration(migration! {
        create_table posts {
            id: primary,
            title: string unique,
            subtitle: string nullable,
            body: text = "It's a draft",
            published: bool = false,
            views: integer = 10,
            timestamps,
        }
    });
    migrator.add_migration(migration! {
        add_columns posts as add_post_metadata {
            author: string nullable,
            likes: integer = 0,
        }
    });
    migrator.run_checked()?;
    Ok(())
}
```

To upgrade an existing installation, keep the original migration unchanged
and append the named `add_columns` step. Existing rows get a null author
and zero likes. Each added column needs a default or `nullable`. The DSL
rejects primary keys and unique constraints in this operation. Give each
migration a unique, permanent name. RF records completed names in the
`migrations` table and skips those steps on future runs.

A rollback of the upgrade drops the new columns and **all values stored
in them**. Existing columns and rows remain. Rollback works by batch. If
both steps ran together on a new installation, reversing that entire batch
also drops the posts table. Test rollbacks on a copy before deployment.

The [round-trip tests](../../crates/rf/tests/migrations.rs) cover the creation
ledger, default values, constraints and rollback. For custom operations or
a different rollback, implement `Migration` with explicit `up` and `down`.
`run_checked` stops with an error on the first failure. The lower-level
`run` returns the partial batch report with individual errors in `report.failed`.
On SQLite and PostgreSQL, pending changes run in order under a database
lock. A failed step rolls back both its `SchemaContext` operations and its
ledger update. Earlier successful steps remain applied. A failed `fresh()`
rolls back the whole reset. The [concurrency tests](../../crates/rf-orm/tests/migration_atomicity.rs)
exercise two independent pools and failures during ledger updates. These
guarantees cover operations on the supplied schema context. External effects,
other connections and MySQL DDL are outside that transaction.

For test fixtures, the optional `rf-testing` extension supports
`impl_factory!(PostFactory, PostDraft, persist = save_post)`. The async
function `save_post` takes the draft and returns `Result<PostDraft, FactoryError>`.
With this callback, `.build()` stays local and `.create().await?` saves a row.
The two-argument form only generates fixtures. See the [SQLite example](../../extensions/rf-testing/tests/factory_sqlite.rs)
for field overrides, batches, reload and rollback.

## DB query builder

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Run `let users = DB::table("users").get();` after configuring your connection.

For queries that go beyond the CRUD macros, use the `DB` facade directly:

```rust
use rf::prelude::*;

// Raw DDL / DML (idempotent migrations).
DB::statement("CREATE TABLE IF NOT EXISTS posts (id INTEGER PRIMARY KEY, title TEXT)")
    .expect("migration");

// Fluent builder — returns Vec<serde_json::Value>.
let rows = DB::table("posts")
    .r#where("user_id", user_id)
    .order_by("created_at", "desc")
    .limit(20)
    .get()
    .await?;

// Search with LIKE (safe: escapes %, _, \ in the user term).
let results = DB::table("posts")
    .where_like_escaped("title", &search_term)
    .get()
    .await?;

// First row or None.
let post = DB::table("posts").r#where("id", id).first().await?;

// Raw SELECT with positional parameters.
let rows = DB::select(
    "SELECT id, email FROM users WHERE email = ?",
    &[serde_json::Value::String(email.clone())],
)?;

// Raw INSERT.
DB::insert(
    "INSERT INTO files (path, filename) VALUES (?, ?)",
    &[serde_json::Value::String(path), serde_json::Value::String(name)],
)?;

// Check which backend is active.
let is_pg = DB::connection_name().starts_with("postgres");

```

See [reference-app](../../examples/reference-app/src/main.rs) and [taskflow](../../examples/taskflow/src/main.rs).

---

## Validation

For [typed fields and nested requests](../GETTING_STARTED.md#validate-a-typed-request),
derive `Validate` and take `ValidatedJson(form): ValidatedJson<Signup>` in the
handler. For [live validation](../PRECOGNITION.md), register a JSON route with
`.middleware(Precognition::json(registration_rules))` and take
`data: ValidatedData` on submission. Unknown input keys are excluded from
the checked field map.

### Manual validation

Use `Validator::make` with `all()` for current request fields or supply your
own `HashMap<String, serde_json::Value>`. Both calls below produce the same
checked data. Outside a controller or `#[auto_await]`, use the explicit form.

```rust
use rf::prelude::*;

fn signup_rules() -> ValidationRules {
    rules! { email: required | email }
}

#[auto_await]
fn implicit() -> AppResult<ValidatedData> {
    let mut form = Validator::make(all(), signup_rules());
    form.messages([("email.email", "Enter an email address")].into());
    Ok(form.validate()?)
}

async fn explicit() -> AppResult<ValidatedData> {
    Ok(Validator::make(all(), signup_rules()).validate().await?)
}
```

### Inline `validate!` DSL

Use `validate!` in a handler that returns `AppResult`. Propagate validation errors with `?` to return HTTP 422.

```rust
async fn store() -> AppResult<impl IntoResponse> {
    let data = validate! {
        title: string.max(200),
        body: string,
    }?;
    Ok(json(Post::create(data).await?).status(StatusCode::CREATED))
}
```

Types include `string`, `int`, `float`, `bool`, `email`, `url`, `uuid`, `date`, `array`, `image`, and `file`. Fields are required by default. Use modifiers such as `.optional`, `.min(n)`, `.max(n)` or `.between(lo, hi)` where supported. For uploads, use `.mime("image/png")` and size limits such as `.max(mb(5))`. See the [inline validation DSL](../../crates/rf-macros/src/validate_macro.rs) for the supported types and modifiers.

### Per-field `@` rules in `Model!`

Add `validated` to a `Model!` declaration and attach `@` rules per field. The generated DTO then
implements `rf_validation::Validate`, making it usable with the `ValidatedJson` extractor:

```rust
use rf::prelude::*;
use rf_validation::ValidatedJson; // rf_validation is re-exported by the prelude

Model!(User {
    validated,
    username: String @ min(3) max(20) alphanumeric,
    email:    String @ email message("Please enter a valid email address"),
    password: String @ min(8),
    zipcode:  String @ regex("^\\d{5}$"),
});

// ValidatedJson validates before the handler body runs.
// Invalid body -> 422 with per-field errors map; the handler body is never entered.
async fn signup(ValidatedJson(dto): ValidatedJson<CreateUser>) -> impl axum::response::IntoResponse {
    (axum::http::StatusCode::CREATED, axum::Json(serde_json::json!({
        "username": dto.username,
        "email":    dto.email,
    })))
}
```

Available `@` rules: `min(N)`, `max(N)`, `email`, `url`, `uuid`, `ip`, `regex("…")`,
`alpha`, `alphanumeric`, `starts_with("…")`, `ends_with("…")`, `range(lo, hi)`,
`message("…")` (custom error text override).

### 422 error shape

Both paths include an `errors` object for field validation failures. For example, the field data in a 422 response can look like this.

```json
{
  "errors": {
    "email":    [{ "code": "email",   "message": "Please enter a valid email address" }],
    "password": [{ "code": "min",     "message": "must be at least 8 characters" }]
  }
}
```

See [validated-signup](../../examples/validated-signup/src/main.rs) and [rest-crud-resource](../../examples/rest-crud-resource/src/main.rs).

---

## Auth facade and JWT middleware

### Protecting routes

Use `require_auth_with` to bind a shared JWT manager to a handler. The
[README](../../README.md#protect-a-route) shows a single protected route.
With `routes!`, apply the guard once to a group of callable handlers.

```rust
use rf::prelude::*;
use std::sync::Arc;

async fn me() -> impl IntoResponse {
    json(Auth::id())
}

fn routes(jwt: Arc<JwtManager>) {
    routes! {
        prefix "/api" {
            middleware [require_auth_with(jwt)] {
                get "/me" => me,
                post "/posts" => Posts::store,
            }
            get "/posts" => Posts::index,
        }
    }
}
```

The public GET and the protected POST share `/api/posts`. Middleware executes
in declaration order, from outer groups to inner groups. Missing, invalid or
expired tokens return JSON 401 before the handler runs. The guard injects
`Extension<Claims>` and opens the request-local `Auth` scope. The outer input
capture in `rf::app()` can reject malformed or oversized requests earlier.
Add a separate authorization check for actions such as editing someone else's post.

If you install `rf::app().layer(axum::Extension(jwt))` with an
`Arc<JwtManager>`, use `.middleware(require_auth)` or the `routes!` group
`middleware ["auth"]`. This guard returns 401 without its manager. The macro
rejects unknown string aliases and HTTP verbs. String actions such as
`"Posts@index"` remain metadata only. The [HTTP tests](../../crates/rf/tests/route_middleware.rs)
exercise both guard styles and nested authorization.

### Reading the authenticated user

```rust
use rf::prelude::*;
use rf::services::auth::Claims;
use axum::extract::Extension;

// Option 1: Extension<Claims> extractor (explicit, compile-time safe).
async fn me_handler(Extension(claims): Extension<Claims>) -> impl axum::response::IntoResponse {
    json(serde_json::json!({
        "user_id": claims.user_id,
        "email":   claims.sub,
        "roles":   claims.roles,
    }))
}

// Option 2: Auth facade inside the auth middleware scope.

async fn profile() -> impl axum::response::IntoResponse {
    if Auth::check() {
        let user = Auth::user::<serde_json::Value>();
        let id = Auth::id(); // Option<u64>
        json(serde_json::json!({ "user": user, "id": id }))
    } else {
        json(serde_json::json!({ "error": "unauthenticated" }))
            .status(axum::http::StatusCode::UNAUTHORIZED)
    }
}
```

`Auth::user`, `Auth::check`, and `Auth::id` panic outside an auth scope. Use `require_auth`, `require_auth_with`, or `auth_scope` to establish it. The `Extension<Claims>` extractor reads claims injected by JWT middleware.

### Issuing JWT tokens

```rust
use rf::services::auth::{Claims, JwtManager};

let jwt = JwtManager::new("your-secret-min-32-characters")?;

// 24-hour token with roles.
let claims = Claims::new(user_id as i32, email.clone(), vec!["user".to_string()], 24);
let token  = jwt.generate_token(&claims)?;
```

### Password hashing

```rust
use rf::prelude::*;

let hash  = Hash::make("password123");     // String
let valid = Hash::check("password123", &hash); // bool

// Fine-grained bcrypt with cost control (from rf-auth):
use rf::services::auth::PasswordHasher;

let hasher = PasswordHasher::bcrypt(12)?;
let hash   = hasher.hash("password123")?;
let ok     = hasher.verify_timing_safe("password123", &hash)?;
```

See [reference-app](../../examples/reference-app/src/main.rs).

---

## Cache facade

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Use `Cache::remember("posts:count", 60, || Post::count())` with a script model. The closure runs on a cache miss.

Static `Cache::get`, `Cache::put` and `cache!` use process-local memory.
Enable the `redis-cache` feature on `rf` for a separate, shared client. Create
it once at startup, then pass a reference to callers. Processes need the
same Redis endpoint, database and namespace. Use whole seconds for the TTL.

```rust
use rf::prelude::*;

#[auto_await]
async fn shared_count(cache: &RedisCache) -> Result<Option<u32>, CacheError> {
    cache.set("count", &42u32, Duration::from_secs(60))?;
    cache.get::<u32>("count").await
}

#[auto_await]
async fn connect(url: &str) -> Result<RedisCache, CacheError> {
    Cache::redis(url, "blog")
}
```

A missing value yields `Ok(None)`. Connection and decoding errors propagate
as `Err`. See the [two-process Redis test](../../crates/rf-cache/tests/redis_shared_process.rs).
For data that belongs to one process, use these static methods.

```rust
use rf::prelude::*;

// Store with TTL (accepts u64 seconds or Duration).
Cache::put("posts:list", posts_value, 60u64)?;

// Retrieve (turbofish the expected type).
let cached: Option<serde_json::Value> = Cache::get::<serde_json::Value>("posts:list")?;

// Cache-aside pattern.
let count = Cache::remember("users:count", 300u64, || async {
    Ok(42usize)
})?;

// Store forever.
Cache::forever("settings", settings_value)?;

// Atomic check-and-set (returns true if the key was absent).
let added = Cache::add("lock:export", "1", 30u64)?;

// Delete one key.
Cache::forget("posts:list")?;

// Flush everything.
Cache::flush()?;

// Check presence.
if Cache::has("posts:list")? { /* ... */ }

// Pull (get + delete atomically).
let value: Option<String> = Cache::pull::<String>("temp_key")?;

// Counters.
Cache::increment("request_count", 1)?;
Cache::decrement("request_count", 1)?;
```

See [reference-app](../../examples/reference-app/src/main.rs) and [facades-demo](../../examples/facades-demo/src/main.rs).

---

## Mail facade

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Call `Mail::to(email).subject("Received").text("Thank you.").send();` to wait for delivery to the configured transport.

The default transport is `FileMailer` (writes `.eml` files to `$MAIL_MAILBOX` or
the system temporary directory under `rustforge-mailbox`). Configure `Mail::smtp` at startup to send through an SMTP server.

```rust
use rf::prelude::*;
use rf::services::mail::{Address, MailBuilder, Mailable};

// Implement Mailable to describe a message.
struct WelcomeMail { to: String, name: String }

impl Mailable for WelcomeMail {
    fn build(&self) -> MailBuilder {
        MailBuilder::new()
            .from(Address::new(Mail::default_from()))
            .to(Address::new(&self.to))
            .subject("Welcome!")
            .text(format!("Welcome, {}!", self.name))
    }
}

fn welcome(email: &str, name: &str) -> rf::services::mail::MailResult<()> {
    Mail::send(WelcomeMail { to: email.into(), name: name.into() })
}

fn receipt(email: &str) -> rf::services::mail::MailResult<()> {
    Mail::to(email).subject("Received").text("Thank you.").send()
}
```

Set `MAIL_FROM` or call `Mail::from` at startup. These synchronous calls
perform I/O. The [reference application](../../examples/reference-app/src/main.rs)
runs them on a blocking worker. See [mail delivery](../PRODUCTION_BACKENDS.md#mail-delivery)
for relay configuration and retries.

---

## Storage facade

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Read text with `Storage::disk("reports").get_string("summary.txt")` after configuring the disk.

Configure a local directory with `Storage::configure_local_disk("uploads", root)?`
at startup, or [register a private S3 bucket](../PRODUCTION_BACKENDS.md#storage)
under the same name. Application code can use either backend.

```rust
use rf::prelude::*;

struct Files;

#[controller]
impl Files {
    pub fn save(key: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
        let uploads = Storage::disk("uploads");
        uploads.put(key, bytes)?;
        uploads.get(key).await
    }
}
```

Inside `#[controller]` and `#[auto_await]`, both `uploads.get(key)?` and
`uploads.get(key).await?` use the async implementation. The macro recognizes
`Storage::disk(name)` directly or in a simple `let` binding. It recognizes
`put`, `get`, `size`, `exists`, `delete`, `files`, `files_in` and `temporary_url`.
Outside those macros, use `uploads.get_async(key).await?` in async code.
The short methods are synchronous in ordinary Rust. See the
[mixed await tests](../../crates/rf/tests/storage_await.rs).

Unknown disk names fail on use. Existing handles keep their original backend
after reconfiguration. Use relative paths, restrict write access to local
roots and avoid symlinks. Static calls remain synchronous on the default
local disk. Configure that root with `Storage::set_root`.

```rust
use rf::prelude::*;

// Write bytes.
Storage::put("uploads/avatar.png", bytes)?;

// Read bytes.
let data: Vec<u8> = Storage::get("uploads/avatar.png")?;

// Delete.
Storage::delete("uploads/avatar.png")?;

// Check existence.
if Storage::exists("uploads/avatar.png") { /* ... */ }

// List files in a directory.
let files = Storage::files_in("uploads");
```

See [private uploads in the reference app](../../examples/reference-app/src/uploads.rs).

---

## Queue and background jobs

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Submit a job with `let id = Jobs::dispatch(job);`. A registered worker can process one job with `worker.work_once();`.

The prelude exposes `Jobs`, `QueueJob` and `Worker`. The default memory queue
lasts until the process exits. Here is a job that counts the number of posts
processed. The [integration test](../../crates/rf/tests/facade_jobs.rs) verifies
that submission and execution are separate steps.

```rust
use rf::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNT: AtomicUsize = AtomicUsize::new(0);

#[derive(serde::Serialize, serde::Deserialize, QueueJob)]
#[serde(crate = "serde")]
struct Count(usize);

#[rf_queue::async_trait::async_trait]
impl JobHandler for Count {
    async fn handle(&self) -> Result<(), QueueError> {
        COUNT.fetch_add(self.0, Ordering::SeqCst);
        Ok(())
    }
}

#[auto_await]
async fn submit() -> AppResult<String> {
    Jobs::dispatch(Count(1))
}

async fn run_once() -> Result<bool, QueueError> {
    let worker = Worker::new(Jobs::queue()).register::<Count>();
    worker.work_once().await
}
```

In ordinary async Rust, write `Jobs::dispatch(Count(1)).await?`. For a
long-running worker, await `worker.run_until(shutdown)` with a future that
resolves to `()` on shutdown. The worker finishes current reservations and
leaves unreserved jobs queued. Propagate the result so the supervisor sees
backend errors.
The lower-level `rf_queue::Jobs::dispatch` waits synchronously. When you
need a typed `QueueError` in async code, use `rf_queue::Jobs::dispatch_async`.

For a write and a job that must commit together, call
`TransactionalQueue::enqueue(job)?` inside the synchronous `DB::transaction`
closure. The [transactional queue guide](../PRODUCTION_BACKENDS.md#transactional-queue)
shows the schema and worker setup. The [reference application](../../examples/reference-app/src/main.rs)
uses this driver for welcome messages.

Enable `database-queue` on `rf` to expose `DatabaseQueue`. Apply the queue
schema, then pass a SeaORM connection to
`Jobs::set_queue(std::sync::Arc::new(DatabaseQueue::new(db, "default".into())))`
before starting workers or accepting requests. The [SQLite tests](../../crates/rf-queue/tests/database_retry.rs)
cover concurrent reservation, acknowledgement and retry after reopening
the database. A worker crash can leave a reserved row behind. Stop all workers
for the affected queue, then call
`driver.recover_abandoned_reservations("default", Duration::from_secs(300)).await?`
with a minimum age appropriate for your workload. Confirm that no worker still
owns these reservations before releasing them. Make handlers idempotent because
an external effect may have completed before the crash. `rf-jobs` provides a separate Redis-backed
scheduler and queue manager.

### Scheduled work

The [job scheduler](../../crates/rf-jobs/src/scheduler.rs) and the
[task extension](../../extensions/rf-scheduler/src/lib.rs) evaluate schedules
in UTC. Five fields imply zero seconds. A late tick runs at most one due
occurrence per schedule and advances to the next future time. Startup begins
a new schedule. Missed occurrences are not replayed across restarts.
Use one scheduler instance unless you coordinate multiple processes.

---

## Event facade

> **[Script mode](Scripts.md)** with `use rf::script::*;`
> Call `Event::dispatch("script.finished", 1);` after registering listeners.

```rust
use rf::prelude::*;  // Event re-exported as rf_events::EventFacade

// Register a listener (process-global, sync).
Event::listen("user.created", |data: &serde_json::Value| {
    println!("user created: {:?}", data);
});

// Dispatch (sync).
Event::dispatch("user.created", serde_json::json!({ "id": 42, "email": "u@example.com" }))?;

// Check and clean up.
if Event::has_listeners("user.created") { /* ... */ }
Event::forget("user.created");
```

---

## Sessions and redirects

Install `.middleware(rf::session_scope)` on both routes. Return
`redirect("/settings").with_success("Saved")` and read
`Session::get("success")` after the redirect. The
[session example](../SESSIONS.md) covers one-request messages, old input
and per-process storage.

## Response helpers

For HTML metadata, use `Head::title("News").description("Latest articles");`
in the handler and place `@head` in the template. The
[Head guide](../HEAD.md) covers application defaults, route overrides,
error pages and structured data.

```rust
use rf::prelude::*;
// JSON response (any Serialize value).
let json_response = json(serde_json::json!({ "id": 1 }));

// Set status code.
let created = json(data).status(StatusCode::CREATED);

// No-body responses.
let empty = Response::no_content(); // 204

// HTML view (renders resources/views/posts/index.blade.html).
let page = view("posts.index", context);

// Redirect.
let dashboard = redirect("/dashboard");

// Redirect to previous page.
let previous = back();
```

---

## Error handling

```rust
use rf::prelude::*;

// AppResult<T> = Result<T, AppError>. Use as a handler return type for ?-propagation.
async fn show_post(axum::extract::Path(id): axum::extract::Path<i64>)
    -> AppResult<impl IntoResponse>
{
    let post = find!(Post, id)?
        .or_404()?;   // Option<T>::or_404() converts None to AppError::NotFound -> 404
    Ok(json(post))
}

// AppError variants render RFC 7807 JSON automatically:
// AppError::NotFound { resource }  -> 404
// AppError::Unauthorized           -> 401
// AppError::Forbidden { reason }   -> 403
// AppError::BadRequest { message } -> 400
// AppError::ValidationFailed { errors } -> 422
// AppError::Conflict { message }   -> 409
// AppError::Internal(_)            -> 500
```

---

## Helpers

```rust
use rf::prelude::*;

// Password hashing (bcrypt, simple API).
let hash  = Hash::make("password");
let valid = Hash::check("password", &hash);

// CSRF.
let token = csrf_token();   // UUID v4 string
let field = csrf_field();   // HTML hidden-input string

// Laravel-style Collection.
let names: Vec<String> = collect(users)
    .map(|u| u.name)
    .filter(|n| !n.is_empty())
    .to_vec();
```

---

## Explicit request extraction

Use the `rf_request::Request` extractor when a handler should take request data as an argument. The handler declares which values it reads and handles missing or invalid fields through `require`.

```rust
use rf::prelude::*;

async fn create(req: rf_request::Request) -> Result<impl IntoResponse, rf_request::RequestError> {
    let title: String = req.require("title")?;
    let body: String = req.require("body")?;
    Ok(json(serde_json::json!({ "title": title, "body": body })))
}
```

You can also use `ValidatedJson<T>` for JSON body validation and read an optional query field with `input("page")` when serving through `rf::app()`. Request capture restores the buffered JSON body for the extractor. See the [request extractor](../../crates/rf-request/src/extractors.rs).

---

## See also

- [API-Documentation.md](API-Documentation.md) — reference-style page (types, signatures, crate locations)
- [docs/STABLE_CORE.md](../STABLE_CORE.md) — the v1 API contract and full entry-point table
- [docs/API_PHILOSOPHY.md](../API_PHILOSOPHY.md) — two-layer framing and honest trade-offs
- [docs/TIERS.md](../TIERS.md) — maturity tiers for every crate
- [docs/COOKBOOK.md](../COOKBOOK.md) — task-oriented recipes with CI-verified snippets
- [reference-app](../../examples/reference-app/src/main.rs) — the flagship app (auth + CRUD + cache + storage + queue + mail + health)
- [blog-slice](../../examples/blog-slice/src/main.rs) — minimal vertical slice
- [rest-crud-resource](../../examples/rest-crud-resource/src/main.rs) — five-verb CRUD with relations
- [validated-signup](../../examples/validated-signup/src/main.rs) — `ValidatedJson` + `@` DSL end-to-end
