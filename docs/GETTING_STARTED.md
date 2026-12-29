# Getting started with RustForge

Use the [installation instructions](wiki/Installation.md) to add `rf`
to your project. The [complete application](../README.md#try-it)
also ships as a runnable example. From the repository root, run
`cargo run --locked -p blog-slice`, then try the [HTTP requests](wiki/Quick-Start.md).

## Controllers and facades

Import `use rf::prelude::*;` and declare `Model!(Post: title, body);`. Connect
the model to the `posts` table by creating the table in a migration. The
[example](../examples/blog-slice/src/main.rs) uses one SQL statement at startup.
A model declaration alone does not run migrations. See the [migration and factory guide](wiki/Laravel-Syntax.md#migrations-and-test-data).

```rust
struct Posts;

#[controller]
impl Posts {
    pub fn store() -> AppResult<impl IntoResponse> {
        let data = validate! { title: string.max(100), body: string }?;
        Ok(json(Post::create(data)?).status(StatusCode::CREATED))
    }
}
```

Register the handler with `Route::post("/posts", Posts::store);`.
The free function `post("/posts", Posts::store);` also works. For a named
route, use `Route::get("/posts/{id}", Posts::show).name("posts.show");`.
A string like `"Posts@show"` only creates metadata. Pass a function to
register an executable handler. Use
`Route::get("/me", me).middleware(require_auth_with(jwt));` to apply a JWT guard.
See the [complete setup](FACADE_EXAMPLES.md#protect-a-route) and
[route groups](wiki/Laravel-Syntax.md#protecting-routes).

Call `rf::run("127.0.0.1:3000")?` from `main` to start listening. The router
captures request input before it calls your handler. A field in the matched
path takes precedence over a body or query parameter of the same name.
The body takes precedence over the query string.

### Optional await

Public controller methods are async handlers after macro expansion. They
can use `?` directly on recognized calls. On a standalone function use
`#[auto_await]`. Both forms preserve an explicit `.await`.

```rust
#[auto_await]
async fn lookup(id: i64) -> AppResult<impl IntoResponse> {
    Ok(json(serde_json::json!({
        "post": Post::findOrFail(id)?,
        "total": DB::table("posts").count().await?,
    })))
}
```

The macro recognizes call names at compile time. It passes synchronous
values through and awaits futures. Use the qualified `serde_json::json!` path
for nested JSON values. Arguments to `format!` with a literal format string
and operands in standard assertions also work. With other macros, assign
the result to a variable first. Use `#[await_calls(fetch_report)]` to include
custom names. See the [expression tests](../crates/rf/tests/auto_await_expressions.rs)
and [macro tests](../crates/rf-macros/tests/mixed_await.rs) for both await styles.

For [file storage](wiki/Laravel-Syntax.md#storage-facade), bind a named disk
with `let disk = Storage::disk("uploads");`. In a controller or a function
marked `#[auto_await]`, use `disk.get(key)?` or `disk.get(key).await?`.
In ordinary async Rust call `disk.get_async(key).await?` directly.

### Validation and responses

Pass the result of `validate!` to `Post::create` directly. Only submitted
fields checked by rules are returned. A missing optional field stays absent.
For `bool` and `boolean`, use JSON booleans, 0 or 1, or the form strings
`"0"` and `"1"`. Validation preserves the supplied representation.
Keep server-managed fields such as record owners out of client input.
Use `input::<T>("key")` or `all()` if you intentionally need raw request fields.

| Situation | Response |
| --- | --- |
| A new post is created | 201 with the stored row |
| Malformed JSON | 400 |
| Invalid ID via `.or_404()?` or missing row via `findOrFail` | 404 |
| Parsed body over 10 MiB | 413 |
| Failed `validate! { … }?` | 422 with per-field errors |
| ORM error propagated with `?` | 500 with internal details hidden in production |

### Validate a typed request

Use `ValidatedJson<T>` when the handler needs a Rust struct. RF deserializes
and checks the body before invoking the handler. The prelude supplies both
the derive and the trait for calling `form.validate()` outside HTTP.

```rust
use rf::prelude::*;

#[derive(serde::Deserialize, Validate)]
#[serde(crate = "serde")]
struct Signup {
    #[validate(email, message = "Enter a valid email")]
    email: String,
    #[validate(required_if = ["newsletter", "true"], date)]
    start: Option<String>,
    newsletter: bool,
}

async fn signup(ValidatedJson(form): ValidatedJson<Signup>) -> impl IntoResponse {
    json(form.email).status(StatusCode::CREATED)
}

fn routes() {
    Route::post("/signup", signup);
}
```

With `newsletter: true`, the request must include `start` as a calendar date
in `YYYY-MM-DD` format. Use `#[validate]` on a field containing another
validated struct or a list of them. The [HTTP test](../crates/rf/tests/typed_validation.rs)
checks keys such as `contacts.1.email` and multiple messages on the same field.

For a form that validates while the user types, [Precognition](PRECOGNITION.md)
uses one set of rules for the preview and the final submission. For an HTML
page, set the title with [Head](HEAD.md) and put `@head` in the layout.

### Runtime and database

`rf::app()` builds an axum router with request capture. Use it for an
in-process test or add middleware before calling `rf::serve(listener, app).await?`
on an existing Tokio runtime. The server stops accepting requests on Ctrl-C
or Unix SIGTERM and drains in-flight HTTP requests.

With default features the facade starts with in-memory SQLite. Pass a file path or a PostgreSQL URL
to `DB::connection(&target)?` before running migrations. If opening the new
target fails, the old connection stays active. Propagate the error to stop
startup. The [reference app](../examples/reference-app/README.md) reads
`DATABASE_URL` and checks persistence when `APP_ENV=production`.
For [PostgreSQL without SQLite](PRODUCTION_BACKENDS.md#configuration),
disable default features and connect explicitly before the first query.

For several writes that must succeed together, use an async transaction closure.

```rust
let id = DB::transaction(|| async {
    let id = DB::insert("INSERT INTO posts (title, body) VALUES (?, ?)",
                        &["Hello".into(), "World".into()])?;
    DB::insert("INSERT INTO audit (post_id) VALUES (?)", &[id.into()])?;
    Ok(id)
}).await?;
```

This example assumes an additional `audit` table with `id` and `post_id`.
Returning an error or dropping the transaction future rolls back both writes.
Use `DB::savepoint(|| async { /* ... */ Ok(()) }).await` for a nested unit
of work. Await each savepoint before reusing the transaction.

For a SQLite transaction that reads a value and then writes it, use
`DB::write_transaction(|| { /* ... */ Ok(()) })` to reserve the writer before
the read. The closure runs once. On PostgreSQL this starts a normal
transaction. Choose row locks or advisory locks for your particular writes.
See the [migration example](../examples/reference-app/src/main.rs).

To enqueue a job alongside the write, install the
[transactional queue](PRODUCTION_BACKENDS.md#transactional-queue) at startup
and use `TransactionalQueue::enqueue(job)?` in the closure. The worker
sees the job after the commit.

Synchronous DB facade calls block the current thread. `DB::transaction`
keeps the same connection across awaits within its future. A separately
spawned task uses its own connection. For manual `DB::begin_transaction`,
`DB::commit` and `DB::rollback`, keep every operation on the same OS thread
and finish before awaiting. For explicit state and asynchronous database
access, see [typed-service](../examples/typed-service/src/main.rs).

---

## Building a real REST resource

The `examples/rest-crud-resource` example is the canonical full CRUD story:
all five verbs, correct status codes, validation, and an eager-loaded relation.

### Model with a relation

```rust
use axum::http::StatusCode;
use rf::prelude::*;

Model!(Author {
    name: String,
});

Model!(Article {
    title: String,
    body: String,
    author_id: i64,

    belongsTo author: Author,
});
```

### Routing and eager loading

The [REST example](../examples/rest-crud-resource/src/main.rs) demonstrates
GET, POST, PUT and DELETE. Use `/articles/{id}` for route parameters.
For updates or deletions, a count of zero affected rows can be mapped to a
404. For user-owned resources, include the owner in the write predicate.

```rust
#[auto_await]
async fn index() -> AppResult<impl IntoResponse> {
    let articles = Article::with(&["author"]).get()?;
    Ok(json(articles))
}
```

The eager loader fetches related authors in a batch. It also supports
`hasOne`, `hasMany` and `belongsToMany`. See [the cookbook](COOKBOOK.md)
for more examples.

### Typed reads and pagination

Beyond the trait `Post::all()` (which yields `Vec<serde_json::Value>`), models
also support typed reads through the trait and generated methods:

```rust
let one: Option<Post> = Post::find_typed(1).await?;
let posts: Vec<Post> = Post::all_typed().await?;        // concrete typed rows

// Generated typed page struct `<Name>Page { data, total, per_page, current_page, last_page }`
let page = Post::paginate(15, 2).await?;                // per_page = 15, page = 2
let rows: &Vec<Post> = &page.data;
```

### Validated DTOs via the `@` DSL

Add the `validated` marker to opt the generated Create/Update DTOs into a real
`Validate` impl, then layer explicit checks with the `@` field DSL. A
`ValidatedJson<CreateArticle>` extractor then deserializes **and** validates the
body in one step:

```rust
use rf::prelude::*;

Model!(Article {
    validated,
    title: String @ min(1) max(20),
    email: String @ email message("Please enter a valid email"),
    website: String @ url,
    token: String @ uuid,
    client_ip: String @ ip,             // IPv4 or IPv6
    zipcode: String @ regex("^\\d{5}$"),
    slug: String @ alpha,
    username: String @ alphanumeric,
    code: String @ starts_with("SKU-"),
    rating: i64 @ range(1, 5),
    body: String,
});

async fn create_article(ValidatedJson(article): ValidatedJson<CreateArticle>) -> String {
    // If we get here, the body already validated.
    format!("created: {}", article.title)
}
```

The `@` DSL exposes `email`/`url`/`uuid`/`ip`/`regex`/`alpha`/`alphanumeric`/
`starts_with`/`ends_with` + string `min`/`max` + numeric `range` + a per-field
custom `message`.

---

## Testing

Run the local application tests from the repository root.

```sh
cargo test --locked -p blog-slice -p reference-app
cargo test --locked -p rf -p rf-routing -p rf-orm -p rf-macros -p rf-validation -p rf-request
bash scripts/reference-app-smoke.sh
python3 scripts/reference-app-load.py "${CARGO_TARGET_DIR:-target}/release/reference-app"
```

### Guide examples

Run `python3 scripts/check-doc-links.py` from the repository root to check
local Markdown links and section headings in the handbook, package READMEs,
examples, tests, GitHub templates and top-level guides.

Run `python3 scripts/check-guide-examples.py --http` with Node.js 20+ to build
a separate application with `rf` as its only direct dependency. The check
starts temporary HTTP servers on loopback and runs the blog, page metadata,
JavaScript validation and two independent browser sessions. Omit `--http`
to compile the Rust examples without Node.js. Add
`--postgres-bin "$(pg_config --bindir)"` to generate the
[PostgreSQL starter](wiki/Installation.md#start-with-postgresql) and check
persistence after a restart against a temporary database.

### Isolated PostgreSQL and Redis

On macOS or Linux, install PostgreSQL server tools, `redis-server`,
`redis-cli` and Python 3.9 or later. Run as an ordinary user. From the root,
the following command compiles the selected tests once and runs them against
new temporary services each round.

```sh
python3 scripts/check-service-tests.py --postgres-bin "$(pg_config --bindir)" --rounds 3
```

The [service test runner](../scripts/check-service-tests.py) starts
PostgreSQL on loopback and Redis on a private Unix socket. It sets the test
URLs for migrations, grouped pagination, PostgreSQL search, notification
timestamps, pooled transactions, transactional jobs, Redis queues, scheduling, cache,
broadcasting and Pub/Sub. Add `--memcached-bin "$(command -v memcached)"`
to run the Memcached tests through a second private Unix socket. The
runner removes the test data on exit. Use `--rounds 1` for a single run. To exercise PostgreSQL with SQLite and S3
disabled, use the following command. It needs no Redis server.

```sh
python3 scripts/check-service-tests.py --postgres-only --postgres-bin "$(pg_config --bindir)" --rounds 3
```

### Isolated S3

Follow [the private bucket instructions](../examples/reference-app/README.md#private-uploads)
to check owner-only downloads, storage failure and recovery. Use
`--test-facade` to include the ignored S3 integration test.

### Individual database tests

The [migration test](../crates/rf/tests/migrations.rs) runs with SQLite by default.
To test generation, constraints, ledger reads and rollback on PostgreSQL,
use a separate empty database. The test checks for existing tables before
creating any. Run `cargo test --locked -p rf --test migrations postgres_migration_round_trip -- --ignored`
with `RF_PG_MIGRATION_TEST_URL` set to that database. Use the same variable
for `cargo test --locked -p rf-orm --test migration_atomicity -- --ignored`.
That test creates its own schema for concurrency and rollback checks.

To exercise both PostgreSQL connection paths, set `RF_PG_TEST_URL` to a
**disposable test database** where the test role can create and drop tables.
The database must be separate from production and development data. A
disposable, plaintext server bound to loopback needs an explicit
`?sslmode=disable`. For other TCP connections use verified TLS with a
trusted CA and a server that supports pure ML-KEM-768.

```sh
: "${RF_PG_TEST_URL:?set the URL of a disposable PostgreSQL database}"
export RF_PG_TEST_URL
for test in test_postgres_integration_full_cycle test_postgres_transaction_atomicity; do
  bash scripts/run-required-test.sh -p rf-orm --lib \
    -- --nocapture --exact "facade::db_manager::tests::$test"
done
cargo test --locked -p rf-orm --test pooled_postgres -- --ignored
cargo test --locked -p rf-orm --test facade_paging -- --ignored
```

The first two tests cover CRUD, commit and rollback. The pooled test checks
abandoned transactions, isolation and lock release through the global facade.
It repeats the same query before and after changing columns on one connection.
The paging test checks grouped and distinct totals, page boundaries and lazy
reads inside a transaction with a temporary table.
It fails if the URL is missing. Use [the deployment guide](../examples/reference-app/README.md)
to configure readiness checks, storage and secrets.
