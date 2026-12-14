# Laravel 13.x syntax in RustForge

Named routes, query chains and JSON responses have close RustForge equivalents. The most consequential differences are **which calls register executable handlers**, **which values carry errors** and **who sets up request state**.

This source review compares the RustForge working tree on 2026-12-13 with the [Laravel PHP 13.x release notes](https://laravel.com/php/docs/13.x/releases) and [official documentation at 979ff63](https://github.com/laravel/docs/blob/979ff634934a8190ac29886bb15b1ed7ed2d228c/documentation.md). See the [chapter matrix](LARAVEL_PARITY.md) for full coverage. This guide compares 66 examples across all eleven chapter groups. Links to tests identify the assertions in the checkout. The audit itself used source inspection.

The table counts literal substrings in 4,925 fenced `php` blocks across 105 distinct linked Markdown pages. Both test tabs count. Dusk counts once. A method name can occur on unrelated types, so these figures describe the examples only.

| Call fragment | Occurrences | Pages |
| --- | ---: | ---: |
| `Route::get(` | 198 | 41 |
| `->middleware(` | 65 | 20 |
| `->where(` | 147 | 17 |
| `->input(` | 23 | 11 |
| `Auth::user(` | 18 | 9 |
| `User::factory(` | 48 | 9 |
| `DB::table(` | 183 | 8 |
| `Str::of(` | 198 | 4 |
| `->prompt(` | 37 | 4 |
| `Validator::make(` | 41 | 2 |

## One endpoint, two languages

For an existing [Eloquent model](https://laravel.com/php/docs/13.x/eloquent) and a numeric ID, the Laravel route can return the row or produce a 404.

```php
Route::get('/posts/{id}', function (int $id) {
    return response()->json(Post::findOrFail($id));
})->name('posts.show');
```

The equivalent RustForge path uses the callable route API added in this checkout. Register it before building [`rf::app()`](../crates/rf/src/server.rs). This fragment assumes a configured database and a `posts` table.

```rust
use rf::prelude::*;

Model!(Post: title, body);

#[auto_await]
async fn show() -> AppResult<impl IntoResponse> {
    let id = input::<i64>("id").or_404()?;
    let post = Post::findOrFail(id)?;
    Ok(json(post))
}

fn routes() {
    Route::get("/posts/{id}", show).name("posts.show");
}
```

The [model](../crates/rf-orm/src/facade/model.rs) returns `Result<Value, LookupError>` for this required lookup. A missing row yields 404 in `AppResult`. A failed query yields 500. The [blog integration test](../examples/blog-slice/src/main.rs) covers both `Post::findOrFail(id)?` and `Post::findOrFail(id).await?`, plus invalid IDs, typed decoding failures, malformed bodies and validation errors. For an optional result, use `Post::find(id)?`.

## How to read the comparisons

**Direct** means a similar call performs the operation shown. **Adapt** means RustForge has an implementation with a different contract. **Metadata** means a name or descriptor is recorded without installing executable behavior. **Gap** identifies an unavailable or incomplete operation. **Extension** identifies an additional workspace crate under `extensions/`. Its linked code determines what it actually does. **New** identifies a change in this working tree.

The Rust fragments assume [`use rf::prelude::*`](../crates/rf/src/lib.rs), additional imports where indicated, application-specific values and a compatible enclosing return type for `?`. [`#[controller]`](../crates/rf-macros/src/controller_macro.rs) makes eligible public methods asynchronous. It and [`#[auto_await]`](../crates/rf-macros/src/await_transformer.rs) resolve recognized call names while preserving explicit awaits. Thus `Post::all()?` can appear inside a controller, while ordinary async Rust uses `Post::all().await?`. [Macro tests](../crates/rf-macros/tests/mixed_await.rs) also cover `::where(...).where(...)` inside `controller_block!`. Use `filter` or `r#where` in regular Rust.

## Bootstrap, routing and HTTP

| Laravel PHP or CLI | RustForge | Behavior and evidence |
| --- | --- | --- |
| [Installation](https://laravel.com/php/docs/13.x/installation) `laravel new journal` | `forge new journal --minimal` | **New** · The [generator](../crates/forge-cli/src/commands/new.rs) uses the local RF checkout. The [guide check](../scripts/check-guide-examples.py) builds the generated app. |
| [Configuration](https://laravel.com/php/docs/13.x/configuration) `config('app.name', 'Journal')` | `Config::get_or("app.name", "Journal")` | **Adapt** · [Flat key store](../crates/rf-config/src/facade.rs). Set the key or supply a default. Typed reads use `get_value::<T>`. |
| [Container](https://laravel.com/php/docs/13.x/container) `app()->make(Mailer::class)` | `registry.resolve::<Mailer>()?` | **Extension** · [`rf-container`](../extensions/rf-container/src/registry.rs) resolves a registered Rust type to `Arc<Mailer>`. The separate [service container](../extensions/rf-service-container/src/container.rs) accepts a named key via `container.resolve::<Mailer>("mail").await?`. |
| [Providers](https://laravel.com/php/docs/13.x/providers) `register()`, `boot()` | `Application::new().provider(provider).boot().await?` | **Extension** · [`rf-providers`](../extensions/rf-providers/src/application.rs) calls every registration before any boot hook. This application has its own container and lifecycle separate from `rf::app()`. |
| [Routing](https://laravel.com/php/docs/13.x/routing) `Route::get('/posts', [Posts::class, 'index'])->name('posts.index')` | `Route::get("/posts", Posts::index).name("posts.index")` | **New** · The [callable overload](../crates/rf-routing/src/facade/route.rs) installs a handler immediately. [Tests](../crates/rf-routing/tests/facade_handlers.rs) exercise GET, POST, PUT, PATCH, DELETE and OPTIONS. The existing `get("/posts", Posts::index)` also serves requests. |
| [Route groups](https://laravel.com/php/docs/13.x/routing#route-groups) `Route::prefix('api')->group($routes)` | `routes! { prefix "/api" { get "/posts" => Posts::index } }` | **New** · The [macro](../crates/rf-macros/src/laravel_macros.rs) registers the function in the same router as `Route::get`. Unknown methods and guard labels fail at compile time. |
| [Middleware](https://laravel.com/php/docs/13.x/middleware) `->middleware('auth')` | `Route::get("/me", me).middleware(require_auth_with(jwt))` | **New** · [HTTP tests](../crates/rf/tests/route_middleware.rs) verify token checks, guard order, named routes and nested groups. A string action only creates metadata. |
| [PHP attributes](https://laravel.com/php/docs/13.x/controllers#middleware-attributes) `#[Middleware('auth')]` | `#[controller]` on `impl Posts` | **Gap for attribute-based guards** · The [controller macro](../crates/rf-macros/src/controller_macro.rs) modifies method signatures and calls. It installs no route, middleware or permission check. |
| [Controllers](https://laravel.com/php/docs/13.x/controllers) `Route::apiResource('posts', Posts::class)` | `resource!("/posts", Posts)` | **Adapt** · The [handler macro](../crates/rf-routing/src/macros.rs) wires five actions, including both PUT and PATCH for `update`. `Route::resource("posts", "Posts")` records metadata. |
| [URLs](https://laravel.com/php/docs/13.x/urls) `route('posts.show', ['id' => 7])` | `rf::global_router().url("posts.show", &params)` | **Adapt** · Pass a string map. [Substitution](../crates/rf-routing/src/named_routes.rs) returns a path for a registered name, leaves missing placeholders intact and does no URL encoding. |
| [Requests](https://laravel.com/php/docs/13.x/requests) `$request->input('id')`, `$request->file('photo')` | `input::<i64>("id")`, `file("photo")` | **Adapt** · [Task-local helpers](../crates/rf-request/src/context.rs) return `Option` and panic outside request scope. Path values override [body and query fields](../crates/rf-request/src/extractors.rs). Keys are literal, so `input("user.name")` does no nested traversal. |
| [Validation](https://laravel.com/php/docs/13.x/validation) `$request->validate(['title' => ['required', 'string', 'max:100']])` | `validate! { title: string.max(100) }?` | **Adapt** · Fields are [required by default](../crates/rf-macros/src/validate_macro.rs). The [validator](../crates/rf-validation/src/validator.rs) returns only present, ruled fields. A failure through `AppResult` produces [HTTP 422](../crates/rf-validation/src/error.rs). |
| [Manual validation](https://laravel.com/php/docs/13.x/validation#manually-creating-validators) `Validator::make($data, $rules)->validate()` | `Validator::make(data, rules).validate()?` | **Direct** · [Controller tests](../crates/rf/tests/validation_await.rs) cover the implicit and explicit awaits, custom messages, field filtering and 422 responses. Use `all()` for request fields. |
| [Form requests](https://laravel.com/php/docs/13.x/validation#form-request-validation) `store(StoreUserRequest $request)` | `signup(ValidatedJson(user): ValidatedJson<CreateUser>)` | **Adapt** · [Generated DTO example](../examples/validated-signup/src/main.rs) rejects invalid input before the handler runs. Authorization is separate. The [form request extension](../extensions/rf-requests/src/form_request.rs) also defines an `authorize` hook. |
| [Responses](https://laravel.com/php/docs/13.x/responses) `response()->json($post, 201)` | `json(post).status(StatusCode::CREATED)` | **Direct** · [Response builder](../crates/rf-response/src/response.rs) accepts serializable data and implements `IntoResponse`. |
| [Redirects](https://laravel.com/php/docs/13.x/responses#redirects) `redirect('/posts')->with('success', 'Saved')` | `redirect("/posts").with_success("Saved")` | **Adapt** · A 303 carries a [flash message](SESSIONS.md) with `rf::session_scope` installed on both endpoints. [The test](../crates/rf/tests/session_redirect.rs) checks session rotation and a second visitor. |
| [Blade](https://laravel.com/php/docs/13.x/blade) `@foreach ($posts as $post)` and `{{ $post->title }}` | `view("posts.index", data)` with `@foreach(post in posts)` and `{{ post.title }}` | **Adapt** · The [core renderer](../crates/rf-response/src/view.rs) escapes interpolated values and supports selected directives in `.blade.html` files. PHP expressions require translation. [The Blade extension](../extensions/rf-blade/src/lib.rs) has a separate `render_compiled` method. |
| [Head](https://laravel.com/php/docs/13.x/head) `Head::title($title)->description($text)` | `Head::title(title).description(text)` | **Direct** · Place `@head` in the [built-in layout](HEAD.md). The [tests](../crates/rf/tests/head.rs) cover concurrent requests, JSON-LD and social cards. |
| [Precognition](https://laravel.com/php/docs/13.x/precognition) `->middleware([HandlePrecognitiveRequests::class])` | `.middleware(Precognition::json(signup_rules))` | **Adapt** · Share a rule factory between a [fetch preview](PRECOGNITION.md) and the normal handler. The handler takes `data: ValidatedData`. Select exact JSON field names on the preview. |
| [Session](https://laravel.com/php/docs/13.x/session) `$request->session()->flash('ok', true)` | `Session::flash("ok", true.into())` | **Adapt** · Install [`rf::session_scope`](../crates/rf-web/src/session_facade.rs) explicitly. It associates an in-process store with a cookie and ages flash values across requests. |
| [Request forgery protection](https://laravel.com/php/docs/13.x/csrf) `@csrf` | `csrf_field()` | **Gap** · The [prelude helper](../crates/rf-global-helpers/src/csrf.rs) produces markup with a separate token store. [`rf_web::CsrfLayer`](../crates/rf-web/src/csrf.rs) is a separate integration. [`rf::app()`](../crates/rf/src/server.rs) installs request capture only. |
| [Logging](https://laravel.com/php/docs/13.x/logging) `Log::info('Saved')` | `Log::info("Saved")` | **Direct** · [Tracing wrapper](../crates/rf-logging/src/facade.rs) accepts a message. The PHP context array requires separate instrumentation. |

## Database, Eloquent and serialization

The prelude's `DB` and the [trait behind `Model!`](../crates/rf-db-facade/src/lib.rs) both reach `rf_orm::facade`. These examples use that path. Other RustForge crates expose their own query types.

| Laravel PHP | RustForge | Behavior and evidence |
| --- | --- | --- |
| [Connection](https://laravel.com/php/docs/13.x/database) `DB::connection('reports')` | `DB::connection(&url)?` | **Adapt** · This [startup operation](../crates/rf-orm/src/facade/db.rs) changes the process-wide target and returns unit. Use a SQLite target or PostgreSQL URL. |
| [Transactions](https://laravel.com/php/docs/13.x/database#database-transactions) `DB::transaction($work)` | `DB::transaction(work)?` | **Adapt** · [Synchronous closure](../crates/rf-orm/src/facade/db.rs) returns `Result<T, String>` on one OS thread. Errors roll back. Keep awaits and nested transactions outside this closure. |
| [Queries](https://laravel.com/php/docs/13.x/queries) `DB::table('posts')->where('id', 7)->first()` | `DB::table("posts").filter("id", 7).first().await?` | **Adapt** · [`filter` and `r#where`](../crates/rf-orm/src/facade/query_builder.rs) express equality. Use `where_op("id", ">", 7)` for a comparison. `first` yields an optional JSON row. |
| [Ordering](https://laravel.com/php/docs/13.x/queries#ordering) `->orderBy('id', 'desc')->limit(5)->get()` | `.orderBy("id", "desc").limit(5).get().await?` | **Direct** · [`order_by` alias](../crates/rf-orm/src/facade/query_builder.rs) takes both arguments too. The terminal operation yields a `Vec<Value>`. |
| [Raw predicates](https://laravel.com/php/docs/13.x/queries#raw-methods) `->whereRaw('score > ?', [5])` | `.whereRaw("score > ?", vec![5.into()])` | **New** · [Bindings test](../crates/rf-orm/tests/raw_bindings.rs) checks grouped predicates, `orWhereRaw`, order of bound values and a real update. `build_sql()` exposes SQL and bindings. `toSql()` returns the SQL alone. |
| [Pagination](https://laravel.com/php/docs/13.x/pagination) `->paginate(15)` | `.paginate(15, page)?` | **Adapt** · The [builder](../crates/rf-orm/src/facade/query_builder.rs) takes an explicit page number and counts distinct rows or groups before paging. Links require application code. |
| [Lazy results](https://laravel.com/php/docs/13.x/queries) `->orderBy('id')->lazy(100)` | `let mut rows = query.orderByAsc("id").lazy(100)?;` | **New** · [Batch reads](wiki/Laravel-Syntax.md#read-rows-in-batches) use `while let Some(row) = rows.try_next()?`. Use a stable order. Both calls support explicit awaits. |
| [Migrations](https://laravel.com/php/docs/13.x/migrations) `Schema::create('posts', $define)` | `migrator.add_migration(migration! { create_table posts { id: primary, title: string } })` | **New** · Register the [generated migration](../crates/rf-macros/src/laravel_macros.rs), then use `migrator.run_checked().await?`. [Round-trip tests](../crates/rf/tests/migrations.rs) exercise the migration ledger, `add_columns posts as add_post_metadata { likes: integer = 0 }` and rollback. |
| [Models](https://laravel.com/php/docs/13.x/eloquent) `Post::find($id)` | `Post::find(id).await?` or `Post::find_typed(id).await?` | **Adapt** · [Two representations](../crates/rf-orm/src/facade/model.rs) give `Option<Value>` or `Option<Post>`. A mismatched typed row yields an error. |
| [Inserts](https://laravel.com/php/docs/13.x/eloquent#inserts) `Post::create($validated)` | `Post::create(data).await?` | **Adapt** · The [model trait](../crates/rf-orm/src/facade/model.rs) accepts serializable input and returns JSON. Pass validated fields. [`create_guarded`](../crates/rf-macros/src/simple_model.rs) is a distinct generated operation. |
| [Updates](https://laravel.com/php/docs/13.x/eloquent#updates) `$post->update($data)` and [deletes](https://laravel.com/php/docs/13.x/eloquent#deleting-models) `Post::destroy($id)` | `Post::update_by_id(id, data).await?` and `Post::destroy(id).await?` | **Adapt** · [Both operations](../crates/rf-orm/src/facade/model.rs) return an affected-row count. Handle zero rows explicitly. |
| [Relationships](https://laravel.com/php/docs/13.x/eloquent-relationships) `Article::with('author')->get()` | `Article::with(&["author"]).get().await?` | **Direct** · [Declare `belongsTo author: Author`](../examples/rest-crud-resource/src/main.rs) in `Model!`. The generated builder loads typed articles and authors. [Taskflow](../examples/taskflow/src/main.rs) also shows nested `"tasks.assignee"`. |
| [JSON:API](https://laravel.com/php/docs/13.x/eloquent-resources#jsonapi-resources) `$post->toResource()` | `post.to_document().with_included(related)` | **Extension** · Implement [`JsonApiResource`](../extensions/rf-api-resources/src/jsonapi.rs) for a serializable model. It builds a document. Selecting sparse fields and setting `application/vnd.api+json` remain HTTP-layer work. |

## Services, jobs and security

| Laravel PHP | RustForge | Behavior and evidence |
| --- | --- | --- |
| [Date helpers](https://laravel.com/php/docs/13.x/helpers#dates) `now()`, `today()` | `now()`, `today()`, `Date::in_timezone("Europe/Zurich")?` | **Adapt** · [RF clocks](../crates/rf/tests/date.rs) return UTC instants or calendar dates. Use a named zone for local time. |
| [Collections](https://laravel.com/php/docs/13.x/collections) `collect($ids)->map($f)->all()` | `collect(ids).map(f).to_vec()` | **Adapt** · [`map`](../crates/rf-collections/src/collection.rs) consumes each element. `all()` borrows a slice and `to_vec()` takes ownership. |
| [Strings](https://laravel.com/php/docs/13.x/strings) `Str::of($title)->slug()` | `rf_helpers::str::slug(&title)` | **Extension** · [Standalone function](../extensions/rf-helpers/src/str.rs) transliterates and joins words with hyphens. |
| [Artisan](https://laravel.com/php/docs/13.x/artisan) `Artisan::call('list')` | `artisan.call("list").dispatch().await?` | **Extension** · [Programmatic commands](../extensions/rf-api/src/artisan.rs) use an `Artisan` instance backed by a Foundry invoker. Read the result and captured output. |
| [Console tests](https://laravel.com/php/docs/13.x/console-tests) `$this->artisan('test')->assertExitCode(0)` | `assert_eq!(data["exit_code"], 0)` | **Adapt** · [TestCommand](../extensions/rf-application/src/commands/test.rs) runs Cargo in the selected project. Extract `data` from the command result to inspect exit status and totals. |
| [Cache](https://laravel.com/php/docs/13.x/cache) `Cache::touch('home', 90)` | `Cache::touch("home", 90u64)?` | **Direct** · The [facade](../crates/rf-cache/src/facade.rs) reports whether a key existed. Its [memory backend](../crates/rf-cache/src/cache_manager.rs) is process-local and treats `forever` as 365 days. |
| [Storage](https://laravel.com/php/docs/13.x/filesystem) `Storage::disk('s3')->put($key, $bytes)` | `Storage::disk("uploads").put(&key, bytes)?` | **Adapt** · [Register the disk](PRODUCTION_BACKENDS.md#storage) with `Storage::configure_s3_disk` or `Storage::configure_local_disk`. [Both await styles](../crates/rf/tests/storage_await.rs) work in controllers and `#[auto_await]`. An unknown name fails on use. |
| [HTTP client](https://laravel.com/php/docs/13.x/http-client) `Http::get($url)->json()` | `HttpClient::new().get(url).send().await?.json::<T>().await?` | **Extension** · [Sending](../extensions/rf-http-client/src/request.rs) and [decoding](../extensions/rf-http-client/src/response.rs) are separate fallible operations. |
| [Mail](https://laravel.com/php/docs/13.x/mail) `Mail::to($email)->send($letter)` | `Mail::to(email).send(letter)?` | **Direct** · [Synchronous facade](../crates/rf-mail/src/facade.rs) writes an `.eml` file by default. Configure `Mail::smtp` for network delivery. |
| [Events](https://laravel.com/php/docs/13.x/events) `PostSaved::dispatch($post)` | `Event::dispatch("post.saved", post)?` | **Adapt** · [Named listeners](../crates/rf-events/src/facade.rs) receive JSON synchronously through `Event::listen`. |
| [Dispatch helper](https://laravel.com/php/docs/13.x/queues#dispatching-jobs) `dispatch(new SendDigest($id))` | `Jobs::dispatch(SendDigest { id })?` | **New** · The [async prelude facade](../crates/rf/src/jobs.rs) supports omitted awaits in controllers. The [dispatch macro](../crates/rf-macros/src/helpers.rs) sends an event. |
| [Broadcasting](https://laravel.com/php/docs/13.x/broadcasting) `broadcast(new PostSaved($post))` | `Broadcast::event("posts", "saved", data)?` | **Adapt** · The [broadcast facade](../crates/rf-broadcast/src/facade.rs) takes the channel, event name and JSON payload separately. |
| [Notifications](https://laravel.com/php/docs/13.x/notifications) `$user->notify($notice)` | `user.notify(notice, &notifier).await?` | **Adapt** · Import [`NotifiableExt`](../crates/rf-notifications/src/lib.rs) from `rf::background::notifications`. The `should_queue` flag alone does not enqueue delivery. |
| [Queues](https://laravel.com/php/docs/13.x/queues) `SendDigest::dispatch($id)` | `Jobs::dispatch(SendDigest { id }).await?` | **Adapt** · Register a [worker](../crates/rf-queue/src/worker.rs) using `Jobs::queue()`. Use the [database queue](../crates/rf-queue/tests/database_retry.rs) for persistence. The default is memory. |
| [Queue routing](https://laravel.com/php/docs/13.x/releases) `Queue::route(SendDigest::class, queue: 'mail')` | `rf_jobs::JobRouter::route::<SendDigest>("mail")` | **Adapt** · The separate [`rf-jobs` registry](../crates/rf-jobs/src/routing.rs) affects [`QueueManager::dispatch`](../crates/rf-jobs/src/queue.rs). `route_to` stores a connection name that the manager ignores. For `rf-queue`, use [job-level attributes](../crates/rf-queue/src/job.rs). |
| [Scheduling](https://laravel.com/php/docs/13.x/scheduling) `Schedule::command('digest')->daily()` | `scheduler.daily(task).await?` | **Adapt** · Start the [extension scheduler](../extensions/rf-scheduler/src/lib.rs) after registering tasks. It and the [job scheduler](../crates/rf-jobs/src/scheduler.rs) coalesce late ticks and track due times per process. |
| [Authentication](https://laravel.com/php/docs/13.x/authentication) `Auth::attempt($credentials)` | `Auth::attempt(credentials)?` | **Adapt** · Requires an [auth scope](../crates/rf-auth/src/facade.rs). The [manager](../crates/rf-auth/src/auth_manager.rs) checks a configured provider and returns false without one. Success updates the current scope. |
| [Current user](https://laravel.com/php/docs/13.x/authentication) `Auth::user()` | `Auth::user::<User>()` | **Adapt** · [JWT middleware](../crates/rf-auth/src/middleware.rs) supplies ID, email and roles. Deserialize into a matching type. Access outside auth scope panics. |
| [Authorization](https://laravel.com/php/docs/13.x/authorization) `Gate::authorize('publish')` | `gate.authorize(&user, "publish").await?` | **Adapt** · Core has a typed [`Gate<U>`](../crates/rf-auth/src/authorization/gates.rs) and [`PolicyRegistry::check`](../crates/rf-auth/src/authorization/registry.rs). [The extension](../extensions/rf-authorization/src/gate.rs) offers synchronous `Gate::authorize("publish", &user)?`. |
| [Hashing](https://laravel.com/php/docs/13.x/hashing) `Hash::check($password, $hash)` | `Hash::check(password, &hash)` | **Direct** · [String helpers](../crates/rf-global-helpers/src/hash.rs) expose a boolean check and `Hash::make` with a bcrypt default. |

## AI, tests and first-party packages

| Laravel PHP or CLI | RustForge | Behavior and evidence |
| --- | --- | --- |
| [AI SDK](https://laravel.com/php/docs/13.x/ai-sdk) `Reviewer::make()->prompt($text)` | `Agent::new(provider).prompt(text).run().await?` | **Extension** · [`rf-ai`](../extensions/rf-ai/src/agent.rs) executes a bounded tool loop. It returns final text. The [provider exports](../extensions/rf-ai/src/lib.rs) include Anthropic and mocks. |
| [Vector search](https://laravel.com/php/docs/13.x/search) `->whereVectorSimilarTo('embedding', $text)` | `store.search(&vector, 5, DistanceMetric::Cosine)` | **Gap in the DB builder** · [`rf-vector`](../extensions/rf-vector/src/store.rs) ranks vectors in memory. Its [pgvector helpers](../extensions/rf-vector/src/pgvector.rs) construct SQL strings. Both paths need an input vector. |
| [MCP](https://laravel.com/php/docs/13.x/mcp) `Mcp::local('docs', DocsServer::class)` | `Mcp::serve().await?` | **Extension** · [Server](../extensions/rf-mcp/src/server.rs) runs JSON-RPC over stdio using global registries. [The facade](../extensions/rf-mcp/src/lib.rs) has no matching `Mcp::web` or `Mcp::client` call. |
| [Test runner](https://laravel.com/php/docs/13.x/testing) `php artisan test` | `cargo test -p blog-slice` | **Adapt** · [Foundry's `test` subcommand](../crates/foundry-cli/src/main.rs) also delegates to Cargo. The [example](../examples/blog-slice/src/main.rs) sends in-process requests via Tower. |
| [HTTP status](https://laravel.com/php/docs/13.x/http-tests#assert-ok) `$this->get('/posts')->assertOk()` | `HttpTester::new(rf::app()).get("/posts").await.assert_status(StatusCode::OK)` | **Extension** · [`assert_ok()`](../extensions/rf-testing/src/http.rs) accepts any 2xx status, like [Laravel’s `assertSuccessful()`](https://laravel.com/php/docs/13.x/http-tests#assert-successful). Use `assert_status` to require 200. |
| [JSON assertions](https://laravel.com/php/docs/13.x/http-tests#assert-json) `$response->assertJson($subset)` | `response.assert_json(expected).await` | **Extension** · [`HttpTester`](../extensions/rf-testing/src/http.rs) compares the entire JSON value, like [Laravel’s `assertExactJson`](https://laravel.com/php/docs/13.x/http-tests#assert-exact-json). Its `assert_json_path` looks up one top-level string field. |
| [Factories](https://laravel.com/php/docs/13.x/eloquent-factories) `User::factory()->count(3)->create()` | `PostFactory::count(3).create().await?` | **Extension** · [Register a persistence callback](../extensions/rf-testing/tests/factory_sqlite.rs) with `impl_factory!(PostFactory, PostDraft, persist = save_post)`. Batch overrides apply to each row. Without the callback, creation returns fixtures only. |
| [Mocking](https://laravel.com/php/docs/13.x/mocking) and [events](https://laravel.com/php/docs/13.x/events) `Event::fake()` | `EventFake::new()` | **Extension** · [Standalone recorder](../extensions/rf-testing/src/fakes/event.rs) exposes `dispatch_simple` and `assert_dispatched`. Creating it leaves the core event facade untouched. |
| [Sanctum](https://laravel.com/php/docs/13.x/sanctum) `$user->createToken('tablet', ['read'])` | `user.create_token("tablet", vec!["read"], None, &db).await?` | **Adapt** · [`rf::services::sanctum::Tokenable`](../crates/rf-sanctum/src/tokenable.rs) requires a SeaORM connection and passes the optional expiry to the repository. |
| [Socialite](https://laravel.com/php/docs/13.x/socialite) `Socialite::driver('github')->redirect()` | `redirect_to_provider_for_session(&manager, "github", &session_id)?` | **Extension** · The [session-bound login](security/OAUTH_SETUP.md) returns a URL. Redirect the browser there and use the same manager and session for `handle_callback_for_session`. |
| [Cashier](https://laravel.com/php/docs/13.x/billing) `$user->newSubscription('main', $price)->create($method)` | `user.new_subscription("main", price).create(method).await` | **Gap** · [`BillableExt`](../extensions/rf-cashier/src/billable.rs) constructs the builder. [`SubscriptionBuilder::create`](../extensions/rf-cashier/src/subscription.rs) ends in an unconditional database-integration error. |

## Remaining integration checks

1. **Worker recovery.** Verify the effect of redelivery with each deployed provider. A [local TLS relay](../scripts/reference-app-smtp.py) received the message twice when the worker died before acknowledgement. A [shared file mailbox](../scripts/reference-app-replicas.py) retained one copy per delivery key.
2. **Schema upgrades.** Test existing factory relationships and rehearse the target application’s complete upgrade and rollback on a data copy.
3. **Browser sessions.** The [HTTP guide check](../scripts/check-guide-examples.py) follows a redirect with separate cookie jars. Verify HTTPS cookie handling at the application ingress and session persistence when scaling.
4. **Payments.** Verify a durable subscriber record after a successful sandbox checkout and replay a notification without creating a duplicate.
