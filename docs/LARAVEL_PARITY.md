# Laravel 13 and RustForge feature comparison

The strongest tested path is a JSON API with named routes, controllers, validation, data access and authenticated writes. For a working starting point, use the [blog](../examples/blog-slice/src/main.rs) or [reference application](../examples/reference-app/README.md). For PHP and Rust calls side by side, see the [syntax audit](LARAVEL_SYNTAX_AUDIT.md).

## What was reviewed

On 13 December 2026, the [Laravel PHP releases page](https://laravel.com/php/docs/releases) pointed to 13.x. The review uses the [official chapter index](https://github.com/laravel/docs/blob/979ff634934a8190ac29886bb15b1ed7ed2d228c/documentation.md) at commit `979ff63` and the RF working tree based on `e9f81410`. There are 106 chapter links in 11 sections. Browser Tests and Dusk point to the same file, leaving **105 distinct pages**. The separate generated PHP API reference and repository history are outside this count.

The [scanner](../scripts/check-laravel-coverage.py) read every linked Markdown page and extracted 4,925 fenced PHP blocks. Counts include alternate test tabs. The [routing](https://laravel.com/php/docs/13.x/routing) pattern `Route::get(` occurs 198 times across 41 pages. The [query builder](https://laravel.com/php/docs/13.x/queries) pattern `DB::table(` occurs 183 times across eight. These counts describe examples in the documentation. They provide no evidence about how often developers use a feature.

Each row identifies a representative workflow and a local source or test. The label describes the evidence for that workflow. No label guarantees the entire chapter, identical semantics, or production readiness.

| Label | Pages | Meaning |
| --- | ---: | --- |
| Tested | 36 | A representative path ran locally, including application, integration or HTTP tests. |
| Core | 21 | There is related code under `crates/`. Verify the listed boundaries when porting. |
| Extension | 26 | The closest match requires a package under `extensions/`. Check [maturity](TIERS.md) and runtime wiring. |
| Native | 13 | Use Rust, Cargo or an application-level approach for this concern. |
| Gap | 9 | No working counterpart for the indicated workflow was established. The link identifies the closest code reviewed. |

## What changed after the comparison

| Workflow | Evidence | Remaining boundary |
| --- | --- | --- |
| Manual validation | [Controller tests](../crates/rf/tests/validation_await.rs) cover both forms of `Validator::make(data, rules).validate()?`. [Typed requests](../crates/rf/tests/typed_validation.rs) return nested field paths. | Plain async Rust still uses `.await`. |
| Live form validation | [Precognition](PRECOGNITION.md) uses one rule factory for previews and submissions. [HTTP tests](../crates/rf/tests/precognition.rs) count writes and verify guard order. | Only top-level JSON field names are selectable. RF returns its own structured 422 response. |
| Server-rendered pages | [Head](HEAD.md) covers page defaults, route metadata, error pages, JSON-LD and Tera. [Session redirects](SESSIONS.md) preserve a success message for one request. | No client-side metadata synchronization. Sessions are process-local. |
| Required lookups | The [blog test](../examples/blog-slice/src/main.rs) exercises `findOrFail` with and without `.await`, including missing and failed requests. | Typed reads still use `find_typed` and return an option. |
| Protected routes | [HTTP tests](../crates/rf/tests/route_middleware.rs) check 401, 403 and 200 on callable routes and nested `routes!` groups. | String controller actions are metadata. Explicitly authorize record ownership. |
| Scheduling | [Redis dispatch](../crates/rf-jobs/src/scheduler.rs) and [task tests](../extensions/rf-scheduler/src/lib.rs) cover late and repeated ticks. | No coordination across processes or persisted schedule history. |
| Named disks and cache | [Private uploads](../scripts/reference-app-storage.py) and [Redis cache entries](../crates/rf-cache/tests/redis_shared_process.rs) are checked across processes. | Named disks support local directories and S3. Static storage calls use a local disk. Static cache methods run in memory. |
| Persistent queues | [Transactional dispatch](../crates/rf/tests/transactional_queue.rs) covers SQLite and PostgreSQL. [Replica checks](../scripts/reference-app-replicas.py) replay a committed job after a crash. | Handle repeated effects. The separate [SeaORM driver](../crates/rf-queue/src/drivers/database.rs) needs manual reservation recovery. |

## What to verify next

1. Check the deployment's relay with a test inbox. The [TLS test](../scripts/reference-app-smtp.py) shows duplicate delivery after a worker crash. The [replica test](../scripts/reference-app-replicas.py) verifies replay in a shared file mailbox.
2. Rehearse the target application's schema upgrade and verify that related factory records survive a reload. The [pool test](../crates/rf-orm/tests/pooled_postgres.rs) exercises a query before and after adding and dropping a column on one connection.
3. Verify cookie behavior behind the deployment proxy and decide how replicas share session state. Keep [billing](../extensions/rf-cashier/src/subscription.rs) gated on a real sandbox round trip.

## Chapter review

### Prologue

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Release Notes](https://laravel.com/php/docs/13.x/releases) | Native | [RELEASING.md](../docs/RELEASING.md) | Cargo workspace and Git release tags. Track RF compatibility and version support separately. |
| [Upgrade Guide](https://laravel.com/php/docs/13.x/upgrade) | Native | [CHANGELOG.md](../CHANGELOG.md) | Pin the revision, rebuild the consumer and check the compatibility notes around validation and database errors. |
| [Contribution Guide](https://laravel.com/php/docs/13.x/contributions) | Native | [CONTRIBUTING.md](../CONTRIBUTING.md) | Cargo checks and pull requests replace the PHP contributor setup. |

### Getting Started

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Installation](https://laravel.com/php/docs/13.x/installation) | Tested | [Forge generator](../crates/forge-cli/tests/minimal.rs) | `forge new my-blog --minimal` creates the README app. Its single path dependency needs a local RF checkout. |
| [Configuration](https://laravel.com/php/docs/13.x/configuration) | Core | [rf-config](../crates/rf-config/src/facade.rs) | `Config::get` returns an option. Startup must initialize configuration and choose backends explicitly. |
| [Agentic Development](https://laravel.com/php/docs/13.x/ai) | Gap | [rf-mcp](../extensions/rf-mcp/src/lib.rs) | No equivalent repository onboarding flow for development agents was verified. MCP is a separate package. |
| [Directory Structure](https://laravel.com/php/docs/13.x/structure) | Native | [reference-app](../examples/reference-app) | Rust modules, workspace packages and a binary entry point replace PHP application directories. |
| [Frontend](https://laravel.com/php/docs/13.x/frontend) | Extension | [rf-inertia](../extensions/rf-inertia/src/lib.rs) | Explicit Inertia integration. Verify matching middleware and browser client in the target app. |
| [Starter Kits](https://laravel.com/php/docs/13.x/starter-kits) | Extension | [rf-breeze](../extensions/rf-breeze/src/lib.rs) | Scaffold templates exist. Verify a clean generated app with login and logout before recommending a kit. |
| [Deployment](https://laravel.com/php/docs/13.x/deployment) | Tested | [reference-app-smoke.py](../scripts/reference-app-smoke.py) | Production-mode startup and shutdown, probes and authenticated writes. The Linux image has a separate smoke test. A cluster rollout is pending. |

### Architecture Concepts

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Request Lifecycle](https://laravel.com/php/docs/13.x/lifecycle) | Tested | [rf](../crates/rf/src/server.rs) | `rf::app()` builds routes and attaches input capture. `rf::run` creates a runtime. No implicit provider boot. |
| [Service Container](https://laravel.com/php/docs/13.x/container) | Extension | [rf-service-container](../extensions/rf-service-container/src/container.rs) | Explicit container and bindings. No implicit constructor injection into the blog handlers. |
| [Service Providers](https://laravel.com/php/docs/13.x/providers) | Extension | [rf-providers](../extensions/rf-providers/src/lib.rs) | Registration is application-driven. Trace boot order before relying on deferred services. |
| [Facades](https://laravel.com/php/docs/13.x/facades) | Tested | [blog-slice](../examples/blog-slice/src/main.rs) | `use rf::prelude::*` exposes named types and helpers. Traits and macros resolve during compilation. |

### The Basics

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Routing](https://laravel.com/php/docs/13.x/routing) | Tested | [rf-routing](../crates/rf-routing/tests/facade_handlers.rs) | Six verbs accept Rust handlers. Naming works. Strings describe metadata and do not run controllers. |
| [Middleware](https://laravel.com/php/docs/13.x/middleware) | Tested | [route guards](../crates/rf/tests/route_middleware.rs) | A callable route accepts middleware functions. JWT guards work for individual methods and nested groups. |
| [CSRF Protection](https://laravel.com/php/docs/13.x/csrf) | Core | [rf-web](../crates/rf-web/src/csrf.rs) | Explicit CSRF layer. Confirm session and form handling for browser routes. |
| [Controllers](https://laravel.com/php/docs/13.x/controllers) | Tested | [rf-macros](../crates/rf-macros/src/controller_macro.rs) | Public methods in `#[controller]` become async handlers. Known calls can omit `.await`. |
| [Requests](https://laravel.com/php/docs/13.x/requests) | Tested | [rf-request](../crates/rf-request/tests/capture_request.rs) | `input::<T>`, field capture and body limits work. Test multipart separately from raw body extraction. |
| [Responses](https://laravel.com/php/docs/13.x/responses) | Tested | [blog-slice](../examples/blog-slice/src/main.rs) | `json(value).status(...)` and `AppResult` return actual HTTP responses. |
| [Views](https://laravel.com/php/docs/13.x/views) | Core | [rf-view](../crates/rf-view/src/lib.rs) | Template engine and view facade are available. Choose and initialize a renderer explicitly. |
| [Blade Templates](https://laravel.com/php/docs/13.x/blade) | Core | [rf-response](../crates/rf-response/src/view.rs) | Basic directives and escaped output work in the core renderer. A separate [Blade extension](../extensions/rf-blade/src/lib.rs) has its own compiler. Test component compatibility. |
| [Asset Bundling](https://laravel.com/php/docs/13.x/vite) | Extension | [rf-vite](../extensions/rf-vite/src/lib.rs) | Manifest and dev-server tools. Check production asset URLs and refresh behavior with a real frontend. |
| [URL Generation](https://laravel.com/php/docs/13.x/urls) | Tested | [rf-routing](../crates/rf-routing/src/named_routes.rs) | `rf::global_router().url(...)` substitutes supplied values. Check missing parameters and URL encoding separately. |
| [Session](https://laravel.com/php/docs/13.x/session) | Tested | [redirect test](../crates/rf/tests/session_redirect.rs) | A 303 carries a message, old input and field errors for one request. Another visitor and the previous session ID see none of them. State lives in one server process. |
| [Validation](https://laravel.com/php/docs/13.x/validation) | Tested | [rf-validation](../crates/rf-validation/src/validator.rs) | `validate! { title: string.max(100) }?` yields declared fields. Validate typed DTOs with a separate extractor. |
| [Error Handling](https://laravel.com/php/docs/13.x/errors) | Tested | [rf-core](../crates/rf-core/src/axum_support.rs) | `.or_404()?` distinguishes a missing row from storage errors. Plain string errors have no resource type. |
| [Logging](https://laravel.com/php/docs/13.x/logging) | Core | [rf-logging](../crates/rf-logging/src/lib.rs) | Structured tracing and a Log facade. Provision filters and sinks at startup. |

### Digging Deeper

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Artisan Console](https://laravel.com/php/docs/13.x/artisan) | Tested | [Artisan builder](../extensions/rf-api/src/artisan.rs) | The programmatic `list` command returns a catalog and captures output. The separate Forge CLI creates projects. Command names differ. |
| [Broadcasting](https://laravel.com/php/docs/13.x/broadcasting) | Core | [rf-broadcast](../crates/rf-broadcast/src/lib.rs) | The [Redis tests](../crates/rf-broadcast/src/redis.rs) cover subscriptions, presence and delivery. Verify WebSocket authorization and reconnection separately. |
| [Cache](https://laravel.com/php/docs/13.x/cache) | Tested | [Shared posts](../examples/reference-app/src/posts_cache.rs) | SQL triggers version the list. The app can share Redis entries and read SQL while Redis is down. |
| [Collections](https://laravel.com/php/docs/13.x/collections) | Core | [rf-collections](../crates/rf-collections/src/lib.rs) | Collection and lazy iterator utilities. Check eager versus lazy execution and ownership when porting pipelines. |
| [Concurrency](https://laravel.com/php/docs/13.x/concurrency) | Native | [rf](../crates/rf/src/server.rs) | Tokio tasks and blocking workers. Explicitly choose concurrency bounds and cancellation behavior. |
| [Context](https://laravel.com/php/docs/13.x/context) | Core | [rf-core](../crates/rf-core/src/context.rs) | Request context exists. Verify propagation into spawned tasks and jobs separately. |
| [Contracts](https://laravel.com/php/docs/13.x/contracts) | Native | [typed-service](../examples/typed-service/src/main.rs) | Rust traits and explicit dependencies provide substitutable implementations. |
| [Events](https://laravel.com/php/docs/13.x/events) | Core | [rf-events](../crates/rf-events/src/facade.rs) | Dispatch and listener APIs use an in-process bus. Check transaction and queue boundaries. |
| [File Storage](https://laravel.com/php/docs/13.x/filesystem) | Tested | [rf-storage](../crates/rf-storage/src/storage_manager.rs) | [Named disks](../crates/rf/tests/storage_s3.rs) support both await styles. HTTP tests cover owner-only downloads on [local storage](../scripts/reference-app-smoke.py) and [two replicas sharing S3](../scripts/reference-app-storage.py). |
| [Helpers](https://laravel.com/php/docs/13.x/helpers) | Tested | [Date and time](../crates/rf/tests/date.rs), [rf-global-helpers](../crates/rf-global-helpers/src/lib.rs) | `now()` and `today()` use UTC. `Date::in_timezone` resolves named zones. Scoped overrides affect only the RF date helpers. |
| [HTTP Client](https://laravel.com/php/docs/13.x/http-client) | Extension | [rf-http-client](../extensions/rf-http-client/src/lib.rs) | Client, authentication and middleware options. Verify retries and fake request assertions. |
| [Images](https://laravel.com/php/docs/13.x/images) | Extension | [rf-upload](../extensions/rf-upload/src/lib.rs) | Image processing is linked to uploads. Check codecs, output size limits and renderer setup. |
| [Localization](https://laravel.com/php/docs/13.x/localization) | Core | [i18n-localized-api](../examples/i18n-localized-api/src/main.rs) | Catalogs, locale selection and pluralization. Confirm per-request locale isolation. |
| [Mail](https://laravel.com/php/docs/13.x/mail) | Tested | [File and SMTP facade](../crates/rf-mail/src/facade.rs) | Registration delivers a welcome message to a file or an [authenticated TLS relay](../scripts/reference-app-smtp.py) on loopback. Test provider acceptance separately. |
| [Notifications](https://laravel.com/php/docs/13.x/notifications) | Core | [rf-notifications](../crates/rf-notifications/src/lib.rs) | Notification and channel traits exist. Verify actual queue dispatch independently of `should_queue`. |
| [Package Development](https://laravel.com/php/docs/13.x/packages) | Extension | [rf-package-dev](../extensions/rf-package-dev/src/lib.rs) | Discovery and package utilities. Cargo features and dependencies remain explicit. |
| [Processes](https://laravel.com/php/docs/13.x/processes) | Native | [forge-cli](../crates/forge-cli/src/main.rs) | Use `std::process::Command` or Tokio. No comparable process facade with fake assertions was verified. |
| [Queues](https://laravel.com/php/docs/13.x/queues) | Tested | [Queue tests](../crates/rf/tests/transactional_queue.rs) | The framework defaults to memory. The reference app uses SQL with transaction-bound dispatch and expiring reservations. |
| [Rate Limiting](https://laravel.com/php/docs/13.x/rate-limiting) | Core | [rf-ratelimit](../crates/rf-ratelimit/src/lib.rs) | Rate limit primitives. Verify identity keys, HTTP 429 and shared counters under parallel requests. |
| [Search](https://laravel.com/php/docs/13.x/search) | Tested | [PostgreSQL driver](../extensions/rf-search/src/drivers/postgresql.rs) | The optional driver indexes and searches documents with ranked, paginated results. Verify other backends separately. |
| [Strings](https://laravel.com/php/docs/13.x/strings) | Extension | [rf-helpers](../extensions/rf-helpers/src/lib.rs) | String helpers alongside Rust methods. A complete fluent `Str::of` pipeline was not verified. |
| [Task Scheduling](https://laravel.com/php/docs/13.x/scheduling) | Tested | [rf-scheduler](../extensions/rf-scheduler/src/lib.rs) | The extension and [rf-jobs](../crates/rf-jobs/src/scheduler.rs) coalesce late ticks to one occurrence per entry. Times use UTC. |

### Security

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Authentication](https://laravel.com/php/docs/13.x/authentication) | Tested | [reference-app-smoke.py](../scripts/reference-app-smoke.py) | Registration, JWT issuance, protected requests and ownership enforced over HTTP. Cookie guards are separate. |
| [Authorization](https://laravel.com/php/docs/13.x/authorization) | Core | [rf-auth](../crates/rf-auth/src/authorization/gates.rs) | Use an explicit `Gate<U>` or a policy registry. The [extension](../extensions/rf-authorization/src/gate.rs) offers a static API. The reference app checks ownership in SQL. |
| [Email Verification](https://laravel.com/php/docs/13.x/verification) | Core | [rf-auth](../crates/rf-auth/src/verification) | Tokens and URL helpers. Verify mail, expiry, replay and route wiring as one application flow. |
| [Encryption](https://laravel.com/php/docs/13.x/encryption) | Extension | [rf-encryption](../extensions/rf-encryption/src/lib.rs) | Explicit encryptor and cipher selection. No guarantee of PHP payload compatibility. |
| [Hashing](https://laravel.com/php/docs/13.x/hashing) | Tested | [rf-auth](../crates/rf-auth/src/password.rs) | The auth round trip uses bcrypt. The standalone helper also exposes algorithm selection. |
| [Password Reset](https://laravel.com/php/docs/13.x/passwords) | Core | [rf-auth](../crates/rf-auth/src/password_reset) | Tokens and reset handlers. Exercise expiry, single use and mail transport in the target app. |

### Database

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Getting Started](https://laravel.com/php/docs/13.x/database) | Tested | [rf-orm](../crates/rf-orm/src/facade/db.rs) | `DB::transaction` groups synchronous writes. A connection switch is global, unlike a named connection handle. |
| [Query Builder](https://laravel.com/php/docs/13.x/queries) | Tested | [rf-orm](../crates/rf-orm/tests/raw_bindings.rs) | `DB::table`, conditions and bound raw fragments. Check join, aggregate and subquery coverage before porting. |
| [Pagination](https://laravel.com/php/docs/13.x/pagination) | Tested | [Pagination tests](../crates/rf-orm/tests/facade_paging.rs) | Grouped and distinct totals and explicit page and size arguments. Cursor pagination is a separate extension. |
| [Migrations](https://laravel.com/php/docs/13.x/migrations) | Tested | [migration tests](../crates/rf/tests/migrations.rs) | Create a table and add columns to existing rows. SQLite and PostgreSQL tests cover typed defaults, concurrent starts and rollback. |
| [Seeding](https://laravel.com/php/docs/13.x/seeding) | Extension | [rf-seeder](../extensions/rf-seeder/src/lib.rs) | Seeders and factories. Run an idempotent seed against the target database. |
| [Redis](https://laravel.com/php/docs/13.x/redis) | Tested | [shared cache](../crates/rf-cache/tests/redis_shared_process.rs) | Use `Cache::redis(url, prefix)` with the `redis-cache` feature on `rf`. Redis and decoding failures return errors. |
| [MongoDB](https://laravel.com/php/docs/13.x/mongodb) | Gap | [rf-orm](../crates/rf-orm/src/facade/db_manager.rs) | The DB facade selects SQLite or PostgreSQL. No MongoDB document mapping was verified. |

### Eloquent ORM

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Getting Started](https://laravel.com/php/docs/13.x/eloquent) | Tested | [rf-orm](../crates/rf-orm/src/facade/model.rs) | `Post::findOrFail(id)?` propagates 404 for absence and 500 for a query failure in `AppResult`. Use `find` for optional JSON and `find_typed` for an optional model. |
| [Relationships](https://laravel.com/php/docs/13.x/eloquent-relationships) | Core | [rest-crud-resource](../examples/rest-crud-resource/src/main.rs) | Eager loading through `with`. Test relation cardinality, filters, query counts and missing children. |
| [Collections](https://laravel.com/php/docs/13.x/eloquent-collections) | Core | [rf-orm](../crates/rf-orm/src/collection.rs) | Collection types exist. Default model reads return vectors, without implicit relation-aware collection methods. |
| [Mutators / Casts](https://laravel.com/php/docs/13.x/eloquent-mutators) | Core | [rf-eloquent](../crates/rf-eloquent/src/casting.rs) | Explicit casts and accessor traits. Check which paths apply them to writes and JSON reads. |
| [API Resources](https://laravel.com/php/docs/13.x/eloquent-resources) | Extension | [rf-api-resources](../extensions/rf-api-resources/src/lib.rs) | Collections and conditional resources. Test the exact JSON envelope and pagination links. |
| [Serialization](https://laravel.com/php/docs/13.x/eloquent-serialization) | Core | [rf-macros](../crates/rf-macros/src/simple_model.rs) | Generated Serde types and hidden fields. Raw JSON rows do not pass through the model serializer. |
| [Factories](https://laravel.com/php/docs/13.x/eloquent-factories) | Tested | [rf-testing](../extensions/rf-testing/tests/factory_sqlite.rs) | The opt-in persistence callback inserts rows. SQLite tests reload overrides and roll back via the migrator. |

### AI

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Getting Started](https://laravel.com/php/docs/13.x/ai-getting-started) | Extension | [rf-ai](../extensions/rf-ai/src/lib.rs) | Provider traits and prompt types. Verify a provider against a real model before relying on deployment behavior. |
| [AI SDK](https://laravel.com/php/docs/13.x/ai-sdk) | Extension | [rf-ai](../extensions/rf-ai/src/agent.rs) | Agent prompts, tools and multimodal input. Provider support and streaming vary. |
| [Converse](https://laravel.com/php/docs/13.x/converse) | Gap | [rf-ai](../extensions/rf-ai/src/agent.rs) | An agent loop exists. No equivalent multi-channel bot lifecycle was verified. |
| [MCP](https://laravel.com/php/docs/13.x/mcp) | Extension | [rf-mcp](../extensions/rf-mcp/src/server.rs) | Server and tool abstractions. Exercise initialization, discovery and error responses with a real client. |
| [Boost](https://laravel.com/php/docs/13.x/boost) | Gap | [rf-mcp](../extensions/rf-mcp/src/lib.rs) | Generic MCP facilities do not supply framework-specific development tools or documentation search. |
| [Agent Kit](https://laravel.com/php/docs/13.x/agent-kit) | Gap | [rf-ai](../extensions/rf-ai/src/lib.rs) | No integrated toolkit covering the chapter's agent project setup was verified. |

### Testing

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Getting Started](https://laravel.com/php/docs/13.x/testing) | Native | [Cargo.toml](../Cargo.toml) | Use Cargo test targets, optional fixtures and local integration servers. Isolate process-global state. |
| [HTTP Tests](https://laravel.com/php/docs/13.x/http-tests) | Tested | [blog-slice](../examples/blog-slice/src/main.rs) | Tower `oneshot` drives the real router. Check body, status and persistence in one scenario. |
| [Console Tests](https://laravel.com/php/docs/13.x/console-tests) | Tested | [Command test](../extensions/rf-application/src/commands/test.rs) | An isolated Cargo project verifies exit code, unit and integration totals, ignored tests and filters. Interactive console expectations need separate tests. |
| [Browser tests and Dusk](https://laravel.com/php/docs/13.x/dusk) | Extension | [rf-dusk](../extensions/rf-dusk/src/browser.rs) | The WebDriver client passed [protocol tests](../extensions/rf-dusk/tests/webdriver.rs) with a local HTTP stub. A real browser run is pending. |
| [Database](https://laravel.com/php/docs/13.x/database-testing) | Tested | [rf-orm](../crates/rf-orm/tests/pooled_sqlite.rs) | Separate integration binaries isolate globals. Use throwaway databases for live tests. `DB::refresh` drops tables. |
| [Mocking](https://laravel.com/php/docs/13.x/mocking) | Extension | [rf-testing](../extensions/rf-testing/src/fakes) | Domain-specific fakes. Prefer injected Rust traits when tests must replace a dependency. |

### Packages

| Laravel chapter | Evidence | RF entry point | What to check when porting |
| --- | --- | --- | --- |
| [Cashier (Stripe)](https://laravel.com/php/docs/13.x/billing) | Gap | [rf-cashier](../extensions/rf-cashier/src/subscription.rs) | Stripe types exist. The subscription builder returns an error instead of persisting a subscription. |
| [Cashier (Paddle)](https://laravel.com/php/docs/13.x/cashier-paddle) | Gap | [rf-cashier](../extensions/rf-cashier/src/lib.rs) | No Paddle-specific billing and webhook lifecycle was verified. |
| [Envoy](https://laravel.com/php/docs/13.x/envoy) | Extension | [rf-envoy](../extensions/rf-envoy/src/lib.rs) | Remote tasks and runners. Test failure handling and quoting in a disposable environment. |
| [Fortify](https://laravel.com/php/docs/13.x/fortify) | Extension | [rf-auth-scaffolding](../extensions/rf-auth-scaffolding/src/lib.rs) | Authentication building blocks. No prewired equivalent of the entire headless package was verified. |
| [Folio](https://laravel.com/php/docs/13.x/folio) | Gap | [rf-routing](../crates/rf-routing/src/facade/registry.rs) | Explicit route registration. No automatic route discovery from view filenames was verified. |
| [Head](https://laravel.com/php/docs/13.x/head) | Tested | [Head tests](../crates/rf/tests/head.rs) | `Head::title`, defaults, route layers, social cards and JSON-LD work with isolated requests. Use `@head` in the built-in renderer or register the Tera helper. |
| [Homestead](https://laravel.com/php/docs/13.x/homestead) | Native | [reference-app](../examples/reference-app/docker-compose.yml) | Compose supplies a local environment. The VM tooling is outside the Rust runtime. |
| [Horizon](https://laravel.com/php/docs/13.x/horizon) | Extension | [rf-horizon](../extensions/rf-horizon/src/lib.rs) | Dashboard and queue balancing abstractions. Verify workers and shared statistics with live queues. |
| [Mix](https://laravel.com/php/docs/13.x/mix) | Native | [rf-vite](../extensions/rf-vite/src/lib.rs) | Use a frontend build tool separately. A Vite extension exists for current projects. |
| [Octane](https://laravel.com/php/docs/13.x/octane) | Native | [rf](../crates/rf/src/server.rs) | Tokio already runs a long-lived process. Test request isolation and clean shutdown under concurrency. |
| [Passport](https://laravel.com/php/docs/13.x/passport) | Extension | [rf-passport](../extensions/rf-passport/src/lib.rs) | OAuth-related repositories and grant APIs. Verify real authorization, refresh and revocation flows before deployment. |
| [Pennant](https://laravel.com/php/docs/13.x/pennant) | Extension | [rf-feature-flags](../extensions/rf-feature-flags/src/lib.rs) | Feature flags and storage abstractions. Test user scoping, persistence and rollout behavior. |
| [Pint](https://laravel.com/php/docs/13.x/pint) | Native | [rustfmt.toml](../rustfmt.toml) | Use rustfmt and Clippy with the pinned toolchain. Keep format and lint checks separate. |
| [Precognition](https://laravel.com/php/docs/13.x/precognition) | Tested | [Precognition tests](../crates/rf/tests/precognition.rs) | Opt-in JSON previews with field filters return 204 or 422 before the handler. The [guide check](../scripts/check-guide-examples.py) runs the JavaScript fetch example. |
| [Prompts](https://laravel.com/php/docs/13.x/prompts) | Extension | [rf-interactive](../extensions/rf-interactive/src/lib.rs) | Prompt and selection APIs. Check validation retries and noninteractive fallback. |
| [Pulse](https://laravel.com/php/docs/13.x/pulse) | Gap | [rf-metrics](../crates/rf-metrics/src/lib.rs) | Metrics and observability components exist. No matching application performance dashboard was verified. |
| [Reverb](https://laravel.com/php/docs/13.x/reverb) | Core | [rf-broadcast](../crates/rf-broadcast/src/lib.rs) | WebSocket publishing and channels. Test wire compatibility and distributed scaling separately. |
| [Sail](https://laravel.com/php/docs/13.x/sail) | Extension | [rf-sail](../extensions/rf-sail/src/lib.rs) | Compose generation and container helpers. Verify startup on a fresh machine. |
| [Sanctum](https://laravel.com/php/docs/13.x/sanctum) | Core | [rf-sanctum](../crates/rf-sanctum/src/lib.rs) | Token abilities and auth extractors. Confirm token revocation and browser session behavior independently. |
| [Scout](https://laravel.com/php/docs/13.x/scout) | Extension | [rf-search](../extensions/rf-search/src/orm_integration.rs) | Model search integrations. Verify synchronization on create, update, deletion and failed indexing. |
| [Socialite](https://laravel.com/php/docs/13.x/socialite) | Extension | [rf-socialite](../extensions/rf-socialite/src/lib.rs) | [Session-bound callbacks](security/OAUTH_SETUP.md) keep one verifier per attempt. Check the complete login and local account linking with a configured provider. |
| [Telescope](https://laravel.com/php/docs/13.x/telescope) | Tested | [Telescope HTTP tests](../extensions/rf-telescope/src/middleware.rs) | Optional middleware records route templates, response status and timing. Check dashboard access and retention separately. |
| [Valet](https://laravel.com/php/docs/13.x/valet) | Native | [blog-slice](../examples/blog-slice/src/main.rs) | Serve on loopback and manage local DNS and TLS separately. No built-in site parking was verified. |

## Reproduce the comparison

From the RF root with Git and Python 3.9 or later, run the following commands. The temporary checkout is independent of the framework.

```sh
source_dir="$(mktemp -d)"
git clone --single-branch --branch 13.x https://github.com/laravel/docs.git "$source_dir/docs"
git -C "$source_dir/docs" switch --detach 979ff634934a8190ac29886bb15b1ed7ed2d228c
python3 scripts/check-laravel-coverage.py "$source_dir/docs"
```

The [CI workflow](../.github/workflows/ci.yml) runs the scanner at this revision. It checks the syntax frequency table, the PHP block count, the chapter roster, the category totals and the local links in both reports. A human must review behavior when either project changes. To check a newer 13.x revision, omit the detached checkout step.

Run `cargo test --locked --workspace --lib --tests` to exercise the workspace. See the [testing guide](GETTING_STARTED.md#testing) for PostgreSQL and the [HTTP smoke test](../examples/reference-app/README.md#test-the-running-api) for the application. Use a disposable database for live backend tests.
