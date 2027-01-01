# RustForge

Build JSON APIs in Rust with Laravel-style controllers, validation, models and
facades. The `rf` crate runs on axum 0.8 and Tokio. Start with a regular
`fn main()` and use `#[controller]` to write handlers without `.await`.

**Release status** · This checkout targets `1.0.0-rc.3`. The changes below are
under development. The older [release candidate](https://github.com/Chregu12/RustForge/releases/tag/v1.0.0-rc.2)
does not include the new server entry points. Use the local checkout for this guide.
The [production review](docs/PRODUCTION_READINESS.md) records the tested builds
and checks still required before rollout. The four reference profiles passed
the vulnerability checks. The workspace passed `cargo deny`. See the
[time migration guide](docs/wiki/Laravel-Syntax.md#migrating-timestamp-types)
for the public timestamp changes.

[Get started](docs/GETTING_STARTED.md) · [Laravel syntax](docs/wiki/Laravel-Syntax.md) · [API reference](docs/STABLE_CORE.md) · [Deployment](examples/reference-app/README.md)

## Run the blog

Use Rust 1.96.0, the toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml).
The [minimum supported Rust version](docs/RELEASING.md#declared-msrv) is 1.94.1.
Run the following command from the repository root.

```sh
cargo run --locked -p blog-slice
```

In a second terminal, create a post and fetch it by ID.

```sh
curl -i http://127.0.0.1:3000/posts -H 'Content-Type: application/json' \
  -d '{"title":"Hello","body":"World"}'
curl -i http://127.0.0.1:3000/posts/1
```

The first request returns **201** and the new post. The second returns **200**
and the stored row. This example uses in-memory SQLite, so restarting clears all posts.

## Create your own project

Run these commands from this checkout. The [Forge CLI](crates/forge-cli/src/commands/new.rs)
creates a sibling directory with the same blog, a pinned Rust toolchain and a
relative path to `rf`. Keep the checkout available. The command leaves an
existing directory untouched.

```sh
cargo run --locked -p forge-cli -- new ../my-blog --minimal
cd ../my-blog
cargo run
```

For a [PostgreSQL project](docs/wiki/Installation.md#start-with-postgresql),
use `cargo run --locked -p forge-cli -- new ../my-api --minimal --postgres`
from the framework checkout. Set `DATABASE_URL` to a dedicated PostgreSQL
database and run `cargo run` inside `../my-api`. The same controllers now
persist posts between runs. This starter has public write routes. Use the
[reference app](examples/reference-app/README.md) for authenticated writes.

## The complete application

The [blog test](examples/blog-slice/src/main.rs) checks that this code matches
the runnable example. Its only application dependency is `rf`. To create a
separate project, follow [Installation](docs/wiki/Installation.md).

```rust
use rf::prelude::*;

Model!(Post: title, body);

struct Posts;

#[controller]
impl Posts {
    pub fn index() -> AppResult<impl IntoResponse> {
        Ok(json(Post::all()?))
    }

    pub fn show() -> AppResult<impl IntoResponse> {
        let id = input::<i64>("id").or_404()?;
        Ok(json(Post::findOrFail(id)?))
    }

    pub fn store() -> AppResult<impl IntoResponse> {
        let data = validate! { title: string.max(100), body: string }?;
        Ok(json(Post::create(data)?).status(StatusCode::CREATED))
    }
}

fn routes() {
    Route::get("/posts", Posts::index);
    Route::get("/posts/{id}", Posts::show).name("posts.show");
    Route::post("/posts", Posts::store);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)")?;
    routes();
    rf::run("127.0.0.1:3000")?;
    Ok(())
}
```

- `Route::get` and `Route::post` accept Rust handlers. Append `.name("posts.show")`
  for URL generation. Legacy string labels only describe routes.
- `#[controller]` resolves known model and query calls. You can still write
  `Post::findOrFail(id).await?`. Use `#[auto_await]` on standalone functions or
  `#[await_calls(fetch_report)]` to include your own async functions.
  Mix both styles in nested [JSON responses and formatted output](docs/wiki/Laravel-Syntax.md#async-calls-outside-controllers).
- For [batch reads](docs/wiki/Laravel-Syntax.md#read-rows-in-batches),
  `posts.try_next()?` distinguishes the end of a result from a failed query.
- `validate!` returns only fields checked by the declared rules. A request
  cannot set `id` by adding it to the JSON in this example.
- `AppResult` propagates failures with `?`. Malformed JSON returns **400**,
  a missing post **404**, and failed validation **422** with field errors.
- `rf::run` starts Tokio and installs request capture. Use `rf::app()` for tests
  or additional middleware. With your own runtime, call
  `rf::serve(listener, rf::app()).await?`.

## Coming from Laravel

Compare [PHP and Rust syntax side by side](docs/LARAVEL_SYNTAX_AUDIT.md) or
look up a feature in the [Laravel 13 chapter comparison](docs/LARAVEL_PARITY.md).
The table distinguishes tested paths, other core code, optional packages,
Rust alternatives and gaps.

### Write a one-shot script

```rust
use rf::script::*;

fn main() {
    Cache::put("status", "ready", 60);
    let status = Cache::get::<String>("status");
    assert_eq!(status.as_deref(), Some("ready"));
    Event::dispatch("script.finished", 1);
}
```

The script prelude works without the `artifacts` feature. Import it once in
a script where the first facade error should stop execution. A successful
`Result<T, E>` becomes `T`, and an error triggers a panic. Optional values
stay optional. Script facade calls run to completion on the calling thread.
Remove any previous `.await` from these calls when upgrading a script.

```rust
use rf::script::*;

fn main() {
    DB::connection("app.sqlite");
    let users = DB::table("users").get();
    println!("{} users", users.len());
}
```

The example assumes an existing SQLite database with a users table.
The script bridge preserves thread-local transactions. It blocks the caller,
so avoid waiting on work that can only progress on the same blocked thread.

Declare models in the same script prelude for synchronous CRUD, scopes and
eager loading. This example creates an in-memory database.

```rust
use rf::script::*;

Model!(Note: title);

fn main() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT)");
    DB::transaction(|| {
        create!(Note, title = "First note");
    });
    let count = Cache::remember("note-count", 60, || Note::count());
    assert_eq!(count, 1);
    let notes = Note::query().order_by_desc("id").get();
    assert_eq!(notes[0]["title"], "First note");
}
```

Feature flags still apply, including `artifacts` for `Crypt` and `Artifact`.
Use `rf::prelude::*` in server code or qualify a call such as
`rf::Storage::get(path)` to handle a recoverable error in a script.
See the [script API audit](docs/SCRIPT_API_AUDIT.md) for callback signatures,
migration notes and the boundaries of the script prelude.

### Protect a route

With the prelude imported, register this route before `rf::run`. Supply a
deployment-specific `JWT_SECRET` accepted by `JwtManager`.

```rust
async fn me() -> impl IntoResponse {
    json(Auth::id())
}

fn account_routes() -> Result<(), Box<dyn std::error::Error>> {
    let secret = std::env::var("JWT_SECRET")?;
    let jwt = std::sync::Arc::new(JwtManager::new(&secret)?);
    Route::get("/me", me).middleware(require_auth_with(jwt)).name("me");
    Ok(())
}
```

A valid bearer token gives the handler a request-local user. Missing and
invalid tokens return **401**. Use [route groups](docs/wiki/Laravel-Syntax.md#protecting-routes)
to apply one guard to several handlers.

### Validate a form while the user types

Attach [Precognition](docs/PRECOGNITION.md) with
`Route::post("/api/users", register).middleware(Precognition::json(registration_rules));`.
The preview and final submission use the same rules. A valid preview returns
**204** without running `register`. On submit, the handler receives
`data: ValidatedData`. For [manual validation](docs/wiki/Laravel-Syntax.md#manual-validation)
in a controller, use `Validator::make(all(), signup_rules()).validate()?`.
For typed JSON bodies, use
[`#[derive(Validate)]` and `ValidatedJson<T>`](docs/GETTING_STARTED.md#validate-a-typed-request).

### Set page metadata

Call `Head::title("News").description("Latest articles");` before returning
`view(...)`. The layout's `@head` directive renders the tags for this request.
The built-in renderer works without extra features. For Tera, keep the
default `views` feature on `rf` enabled. See
[page defaults, social cards and JSON-LD](docs/HEAD.md).

For [browser sessions](docs/SESSIONS.md), add `.middleware(rf::session_scope)`
to both routes. Return `redirect("/settings").with_success("Saved")` and
read `Session::get("success")` on the next request. The built-in session store is process-local.

### Work with dates

Use `now()` for the current instant and `today()` for the UTC date. Use
`Date::in_timezone("Europe/Zurich")?.date()` for a local calendar date.
[Date and time helpers](docs/wiki/Laravel-Syntax.md#dates-and-time-zones)
include a clock you can fix within one test or async task.

### Save a file

Register a [local or S3 disk](docs/PRODUCTION_BACKENDS.md#storage) named
`uploads` once at startup. Both calls below run asynchronously. Write
`.await` where you prefer to show the suspension point.

```rust
use rf::prelude::*;

#[auto_await]
fn save(key: &str, bytes: Vec<u8>) -> Result<u64, String> {
    let disk = Storage::disk("uploads");
    disk.put(key, bytes)?;
    disk.size(key).await
}
```

## From a demo to a deployment

See the [production readiness report](docs/PRODUCTION_READINESS.md) for the
tested features and remaining deployment checks.

The [reference app](examples/reference-app/README.md) adds JWT authentication,
persistent SQLite or PostgreSQL, migrations, health probes and metrics.
Set `APP_ENV=production` there to require a persistent `DATABASE_URL` and a
deployment-specific `JWT_SECRET`. Check `/health/ready` before routing traffic.
The [readiness probe](examples/reference-app/README.md#database-and-probes)
returns 503 when host memory use reaches 80%. Allow room for other workloads
on the same host. The [local measurements](docs/PRODUCTION_READINESS.md#local-concurrency-sample)
include failed runs at that threshold.

For PostgreSQL with local files, build just the drivers you need. Supply a
PostgreSQL URL and a signing secret of at least 32 bytes through your environment.
Use a persistent directory for uploads and for the default mail transport.

```sh
cargo build --locked --release -p reference-app --no-default-features
APP_ENV=production HOST=127.0.0.1 RF_STORAGE_DISK=local \
  RF_STORAGE_ROOT=./data/uploads MAIL_MAILBOX=./data/mailbox \
  ./target/release/reference-app
```

The [build profiles](examples/reference-app/README.md#build-profiles)
show how to include SQLite or S3. The default build includes both.
Use `bash scripts/production_check.sh --postgres-local` to repeat the
PostgreSQL checks on disposable services.
Registration saves the user and the welcome job together with
[`TransactionalQueue::enqueue`](docs/PRODUCTION_BACKENDS.md#transactional-queue).
Workers can resume pending jobs after a restart. Set `RF_POSTS_REDIS_URL` for
a shared list cache. SQL triggers invalidate old results for all instances,
including instances using the default local cache. Welcome mail stays in a
file mailbox by default. For [SMTP](docs/PRODUCTION_BACKENDS.md#mail-delivery),
set an approved `MAIL_FROM` and plan for duplicate delivery after a crash.
The [upload API](examples/reference-app/README.md#private-uploads) keeps files
under `RF_STORAGE_ROOT` by default. Set `RF_STORAGE_DISK=s3` and configure
a private bucket to share files across replicas. Only the owner can download
an upload. See [running several instances](examples/reference-app/README.md#running-several-instances)
for storage, retry and delivery requirements.

The [core API](docs/STABLE_CORE.md) includes routing, validation, authentication,
the ORM and facades such as `Cache`, `Mail` and `Storage`. For Blade, Inertia,
GraphQL and other extensions see [tiers](docs/TIERS.md) and the
[extension migration guide](docs/EXTENSIONS_EXTRACTION_PLAN.md).
The [typed service example](examples/typed-service/src/main.rs) shows how to
inject dependencies explicitly.

## Verify a checkout

```sh
python3 scripts/check-doc-links.py
cargo check --locked --workspace
cargo test --locked -p blog-slice -p rf -p rf-routing -p rf-macros -p rf-request -p rf-validation -p rf-orm -p reference-app
cargo test --locked -p rf -p rf-queue --features rf/database-queue,rf/redis-cache --tests
python3 scripts/check-guide-examples.py --http
bash scripts/reference-app-smoke.sh
python3 scripts/reference-app-smtp.py target/release/reference-app
python3 scripts/reference-app-load.py target/release/reference-app
```

The [guide check](scripts/check-guide-examples.py) runs `forge new --minimal`,
checks the generated source against this README and compiles the app and
backend examples with `rf` as the only application dependency. With `--http`,
it uses Node.js 20+ and loopback servers to test the documented browser code,
metadata, validation and flash messages. Omit the flag for compile checks only.
The smoke test starts a temporary release server. The SMTP check uses
OpenSSL and a disposable local relay. The
[concurrency and recovery test](examples/reference-app/README.md#concurrency-and-recovery)
then checks parallel edits and restores a live backup. The
[replica tests](examples/reference-app/README.md#reproduce-the-replica-checks)
also exercise worker crashes, mailbox replay and Redis recovery.
The [S3 test](examples/reference-app/README.md#private-uploads) uses a
disposable private bucket and checks reads and writes after an outage.
For real database tests see [the testing guide](docs/GETTING_STARTED.md#testing).
Read the [changelog](CHANGELOG.md), [security policy](SECURITY.md) and
[release guide](docs/RELEASING.md) before deploying.
For local file encryption, run `forge artifact:install` once, then
`forge artifact:encrypt target/release/reference-app`. With the `artifacts`
feature enabled, call [`rf::Crypt::encrypt.aes256_gcm("target/release/reference-app")?`](docs/RELEASING.md#encrypted-release-artifacts)
to sign and encrypt the compiled binary.

## License

MIT OR Apache-2.0.
