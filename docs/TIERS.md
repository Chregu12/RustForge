# RustForge Feature-Tier Taxonomy

**Single source of truth** for every workspace crate's maturity classification.
The [repository README](../README.md) and [documentation index](README.md)
link to this roster for package maturity details.

---

## At a glance: small stable core + optional extensions

RustForge has 34 stable packages and 71 beta packages. Choose extensions
based on the surfaces your application needs. Beta APIs may change in minor
versions. The 8 experimental packages have no compatibility guarantee.
The 9 stub packages are compatibility shims and carry no compatibility guarantee.

This roster covers all 122 packages under `crates/` and `extensions/`.
Workspace examples and test packages are outside the roster.

---

## Tier Definitions

| Tier | Meaning | SemVer |
|------|---------|--------|
| `stable` | Real engine, CI-tested or probe-verified, used in a shipped example. v1 compat promise. | Covered from v1.0 |
| `beta` | Real core implementation, documented minor gaps or not exhaustively integration-tested. API may shift in minor versions. | Best-effort; no guarantee |
| `experimental` | Exists and compiles but is excluded from `default-members` and the 1.0 supported surface. API may change or be removed without a version bump. | None |
| `stub` | Placeholder crate with no real implementation beyond type definitions or forwarding. | None |

> **Machine-check convention (COMPLETE — CI-enforced):** Every `crates/*/Cargo.toml`
> and `extensions/*/Cargo.toml` carries `[package.metadata.rustforge] tier = "<tier>"`.
> Coverage is 122/122 (100%). A CI gate (`scripts/check-tiers.sh`, wired into the
> `workspace-gate` job) asserts a valid tier on every crate directory (scanning both
> `crates/` and `extensions/`) on every push; a missing or invalid tier value fails
> the build immediately.
> Run `bash scripts/check-tiers.sh` locally to verify coverage.

---

## Stable Crates (34) — the v1.0 supported surface

These 34 packages form the **v1.0 supported surface**. The `rf` umbrella
provides common application APIs through its prelude and named modules.
See [STABLE_CORE.md](STABLE_CORE.md) for the documented API and imports.

| Crate | Tier | Justification |
|-------|------|---------------|
| `rf-core` | stable | AppError/AppResult/RequestContext — foundation used by every other crate; real RFC 7807 impl |
| `rf-web` | stable | axum 0.8 routing/middleware stack; real CORS, security-headers, JSON 404/405 |
| `rf-request` | stable | Task-local request globals with JSON/form replay, multipart upload capture, and passthrough for other body types |
| `rf-response` | stable | JSON/HTML response types wiring axum and rf-core error envelope. Tera-engine integration (rf-view) is behind the opt-in `view` Cargo feature; the default build uses the built-in `{{ }}`/`@if`/`@foreach`/`@extends` renderer and has **zero** beta dependencies. |
| `rf-macros` | stable | Model!, validate!, CRUD helpers, and controller attributes with optional await |
| `rf-model-macro` | stable | Model derive proc-macro used internally by rf-orm and rf-macros |
| `rf-validation` | stable | Validation rules and filtered validated data. ValidationErrors map to HTTP 422 through AppError. |
| `rf-validation-derive` | stable | #[derive(Validate)] proc-macro used by rf-validation |
| `rf-orm` | stable | SQLite/PostgreSQL facade, CRUD, relations, scopes and pagination. Also provides the explicit SeaORM path. |
| `rf-eloquent` | stable | Eloquent-style ORM macros layered on rf-orm; used in examples/phase12-blog. `CastType::Encrypted` (AES-256-GCM) is available behind the opt-in `encryption` Cargo feature (`features = ["encryption"]`) which pulls in rf-encryption (beta); the default build has **zero** beta dependencies. |
| `rf-auth` | stable | Auth facade + require_auth middleware; per-request state (no cross-request bleed), bearer-before-body ordering |
| `rf-sanctum` | stable | Transient API token auth (DB-free); real JSON error envelope on 401 |
| `rf-cache` | stable | Cache facade — Memory + optional Redis via AsyncBridge; no block_on panic in async runtime |
| `rf-queue` | stable | MemoryQueue + Worker; priority FIFO, retry, dead-letter (Queue::failed()), panic-isolation |
| `rf-jobs` | stable | Redis-backed WorkerPool; requires live Redis (examples/jobs-demo) |
| `rf-mail` | stable | Mail facade — real lettre SMTP + FileMailer; queued mail drains to configured transport |
| `rf-storage` | stable | Storage facade — Local + S3 via AsyncBridge; path-traversal-safe; 413 on oversize upload. `FileService` (rf-plugins StoragePort adapter) is behind the opt-in `plugins` Cargo feature; the default build has **zero** beta dependencies. |
| `rf-events` | stable | Type-keyed sync event bus; listener panics isolated; no deadlock on re-entrant dispatch |
| `rf-broadcast` | stable | WebSocket broadcast — room isolation, Subscribed ack, Lagged skip-and-continue |
| `rf-ratelimit` | stable | Per-client IP RateLimitLayer; JSON 429; non-destructive info() peek |
| `rf-i18n` | stable | AcceptLanguage extractor; CLDR plural rules (Slavic/Arabic); Handlebars rendering without leakage |
| `rf-health` | stable | HealthChecker fail-closed by default; Degraded returns 503 |
| `rf-logging` | stable | Real trace/span IDs in log correlation via tracing |
| `rf-metrics` | stable | Unified Prometheus registry including HTTP timings |
| `rf-notifications` | stable | Multi-channel Notifier; aggregates failures instead of aborting on first |
| `rf-async-bridge` | stable | AsyncBridge — critical glue preventing block_on panics inside async runtimes |
| `rf-global-helpers` | stable | Hash (bcrypt/argon2), csrf_token, redirect, event() global helpers |
| `rf-facades` | stable | Consolidated facade re-exports (Auth, Cache, Mail, Storage, Event, DB) |
| `rustforge` | stable | Single-import umbrella crate re-exporting the full stable surface |
| `rf` | stable | Simplified-import umbrella (use rf::Route, rf::Hash, etc.) |
| `forge-cli` | stable | Forge CLI — make:model/controller/request/migration generates compiling code; forge deploy generate |
| `foundry-cli` | stable | Foundry CLI — legacy scaffolding commands; kept for backward compatibility |
| `rf-config` | stable | AppConfig::from_env + `Config` are re-exported in the rf prelude and are part of the 1.0 stable surface (see STABLE_CORE.md); dotenvy-backed. Internal consolidation must not break the exported surface. |
| `rf-routing` | stable | The routing facade the rf prelude exposes (`get/post/put/delete/patch/resource`, `Route`, `global_router`); part of the 1.0 stable surface (see STABLE_CORE.md). Named routes, signed URLs, route groups, resource routing (20 files/6.6k lines). |

---

## Beta Crates (71) — optional extensions, no 1.0 SemVer promise

Real implementations with gaps, not fully integration-tested, or API not yet
frozen. These are **optional extensions** to the stable core — include only
the ones your project uses. APIs may shift in minor versions.

Two crates in this section are **DEPRECATED** (see "Deprecation Queue" below):
`rf-views` (superseded by `rf-view`) and `rf-service-container` (superseded
by `rf-container`). They remain in the workspace until dependents are migrated.

| Crate | Tier | Justification |
|-------|------|---------------|
| `rf-full` | beta | Opt-in umbrella that re-exports core and extension APIs. Excluded from `default-members`. |
| `rf-inertia` | beta | Full Inertia.js protocol (X-Inertia-Location, SharedProps); not exhaustively load-tested |
| `rf-deploy` | beta | DockerCompose serialization correct; forge deploy generate CLI wired; not prod-battle-tested |
| `rf-env` | beta | dotenvy-backed env loading; real implementation, API surface minimal |
| `rf-graphql` | beta | async-graphql 7.2.1 with per-request context. See [RF DataLoader](guides/graphql.md#dataloader) for batching and cancellation. |
| `rf-tenancy` | beta | Real axum Layer + Tenant::current() + isolation helpers + spawn_with_tenant(); not stress-tested |
| `rf-api-resources` | beta | WrappedResource/WrappedCollection; manual Serialize; no silent wrapper drop — API may evolve |
| `rf-requests` | beta | Laravel-style form-request helpers with limited coverage |
| `rf-collections` | beta | Laravel-style Collection helpers; real map/filter/reduce/chunk impl |
| `rf-authorization` | beta | Gates, policies, RBAC (9 files/2.8k lines); real but not exhaustively integration-tested |
| `rf-pagination` | beta | Real paginator with page/per_page/total metadata |
| `rf-upload` | beta | File upload with size limits; real multipart handling |
| `rf-sse` | beta | Server-Sent Events; real axum SSE integration |
| `rf-2fa` | beta | TOTP/HOTP two-factor auth (real rfc6238 impl); no example in CI |
| `rf-search` | beta | [PostgreSQL search](../extensions/rf-search/src/drivers/postgresql.rs) with live index and query tests. Other engines need separate verification. |
| `rf-audit` | beta | Audit log (700 lines); real append-only log writer; no integration test |
| `rf-export` | beta | CSV/JSON/Excel export (595 lines); real but no end-to-end test |
| `rf-blade` | beta | Blade-like template engine (17 files/6.7k lines); real Tera-based impl |
| `rf-views` | beta | **DEPRECATED** — use `rf-view` instead. Session-aware flash helpers kept here until tests/probe-sweep/flash_no_bleed is ported to rf-view. |
| `rf-view` | beta | **CANONICAL view crate.** Tera-based ViewEngine; global singleton pattern; `View::make()` API; layout support. |
| `rf-admin` | beta | Basic admin surface (610 lines); real but not integration-tested |
| `rf-horizon` | beta | Queue monitoring UI (16 files/6.8k lines); real dashboards but not prod-tested |
| `rf-tinker-enhanced` | beta | Enhanced REPL with history and multi-line (8 files/1.4k lines); real — **canonical Tinker crate** (rf-tinker removed cycle 13) |
| `rf-seeder` | beta | Database seeder (208 lines); real SeaORM integration; no CI test |
| `rf-pest` | beta | Testing DSL with expectations and BDD-style test cases. |
| `rf-testing` | beta | Testing utilities (17 files/6.6k lines); real test helpers for requests/responses |
| `rf-scheduler` | beta | Cron scheduler with fluent API (2 files/672 lines); **canonical Scheduler crate** (rf-scheduling removed cycle 13) |
| `rf-passport` | beta | Laravel Passport OAuth (28 files/4.7k lines); real impl but requires live DB |
| `rf-encryption` | beta | AES-256-GCM encrypt/decrypt (3 files/475 lines); real aes-gcm impl |
| `rf-socialite` | beta | [OAuth browser flow](security/OAUTH_SETUP.md) with state and PKCE per session. Pending attempts are process-local. |
| `rf-errors` | beta | RFC 7807 + dev/prod error display + Sentry integration (9 files/3.3k lines) |
| `rf-forms` | beta | Form validation/rendering (8 files/2.7k lines); real Tera-based forms |
| `rf-http-client` | beta | Reqwest-based HTTP client (6 files/828 lines); real impl |
| `rf-helpers` | beta | String/array/number helpers (5 files/1.2k lines); real |
| `rf-scaffold` | beta | Code scaffolding generator (5 files/2.3k lines); real but separate from forge-cli |
| `rf-cli-gen` | beta | CLI code gen (550 lines); real but contains a few TODO stubs for edge cases |
| `rf-feature-flags` | beta | Feature flag management (497 lines); real in-memory + env-based flags |
| `rf-cashier` | beta | Stripe client and [signed webhook receiver](../extensions/rf-cashier/src/webhook.rs). Application persistence and sandbox verification remain necessary. |
| `rf-ai` | beta | AI/LLM integration — Anthropic Messages API over reqwest; MockChatProvider for tests |
| `rf-vector` | beta | Vector search (5 files/1.2k lines); real but backend-dependent |
| `rf-soft-deletes` | beta | Soft-delete support (4 files/241 lines); real SeaORM integration |
| `rf-resources` | beta | Resource transformer layer (8 files/1.3k lines); real |
| `rf-auth-scaffolding` | beta | Auth scaffolding generator (14 files/2.7k lines); real code gen |
| `rf-maintenance` | beta | Maintenance mode (5 files/776 lines); real axum middleware |
| `rf-assets` | beta | Asset publishing with content-hash and manifest (5 files/633 lines) |
| `rf-package-dev` | beta | Package development tools (4 files/814 lines); real |
| `rf-providers` | beta | Service provider pattern (3 files/453 lines); real |
| `rf-plugins` | beta | Plugin system (2 files/463 lines); real but undocumented |
| `rf-application` | beta | DDD application layer (50 files/16.3k lines); real RustForge Core architecture layer |
| `rf-domain` | beta | DDD domain value objects/descriptors (2 files/369 lines); real but minimal |
| `rf-infra` | beta | DDD infrastructure layer (16 files/2.9k lines); real adapters for cache/db/queue/storage |
| `rf-api` | beta | DDD API layer (31 files/6.9k lines); real HTTP/artisan/event integration |
| `rf-interactive` | beta | CLI interactive prompts (3 files/391 lines); real dialoguer integration |
| `rf-console` | beta | Console output formatting (9 files/1.3k lines); real colored output |
| `rf-service-container` | beta | **DEPRECATED** — use `rf-container` instead. Laravel-style string-key DI kept here until rf-application is migrated to the TypeId API. |
| `rf-container` | beta | **CANONICAL DI crate.** Type-safe TypeId-based DI: ServiceRegistry, Scope enum (Singleton/Scoped/Transient), ScopedContainer, AutoResolver. |
| `rf-observability` | beta | [OTLP tracing and metrics](../extensions/rf-observability/README.md) with a local gRPC integration test. |
| `rf-command-executor` | beta | Command execution runner (7 files/1.1k lines); real |
| `rf-command-events` | beta | Command event bus (6 files/918 lines); real |
| `rf-command-pipeline` | beta | Command pipeline builder (5 files/676 lines); real |
| `rf-signal-handler` | beta | Signal handling + graceful shutdown (6 files/975 lines); real tokio signal |
| `rf-verbosity` | beta | CLI verbosity levels -v/-vv/-vvv (3 files/336 lines); real |
| `rf-stub-system` | beta | Stub/template system for code gen (7 files/1.1k lines); real |
| `rf-advanced-input` | beta | Advanced CLI input (5 files/785 lines); real |
| `rf-nightwatch` | beta | Monitoring and alerting (10 files/1.5k lines); real |
| `rf-dusk` | beta | WebDriver via thirtyfour. [Protocol tests](../extensions/rf-dusk/tests/webdriver.rs) use a loopback HTTP server. |
| `rf-echo` | beta | WebSocket channels a la Laravel Echo (6 files/1.6k lines); real but untested in CI |
| `rf-envoy` | beta | Deployment task runner (7 files/1.8k lines); real SSH-based deployment |
| `rf-sail` | beta | Docker local dev environment (5 files/1.5k lines); real Docker Compose generation |
| `rf-spark` | beta | App platform scaffolding (6 files/2k lines); real but not integration-tested |
| `rf-mcp` | beta | Model Context Protocol server (8 files/1.5k lines); real MCP wire protocol |

---

## Experimental Crates (8)

Excluded from `default-members`; not part of the 1.0 supported surface; no SemVer guarantees.
Plain `cargo check` skips them; `cargo check --workspace` compiles them to prevent bitrot.

These 8 packages live under `extensions/` and are workspace members. Use
`--workspace` to include them. See the [extension extraction plan](EXTENSIONS_EXTRACTION_PLAN.md).

| Crate | Tier | Justification |
|-------|------|---------------|
| `rf-nova` | experimental | Nova admin panel — multi-resource type-erased dispatch unfinished; not production-ready |
| `rf-nova-macros` | experimental | Nova derive macros — #[derive(Resource)] generates broken stubs |
| `rf-swagger` | experimental | [OpenAPI for Axum 0.8](../extensions/rf-swagger/README.md) via utoipa 6 annotations. Router tests cover JSON, Swagger UI, CSS and ReDoc. |
| `rf-telescope` | experimental | [Axum request tracking](../extensions/rf-telescope/src/middleware.rs) with route labels, status and timing. Check dashboard access and retention separately. |
| `rf-cms` | experimental | CMS features — media processing/versioning unfinished |
| `rf-breeze` | experimental | Auth scaffolding generator — depends on rf-blade; not integration-tested |
| `rf-vite` | experimental | Vite asset pipeline — dev-tool only; not verified against axum 0.8 handler model |
| `rf-livereload` | experimental | Live reload/HMR — WebSocket watcher not integration-tested |

---

## Stub Crates (9)

Nine workspace packages provide compatibility shims for legacy facade names.
New applications can use the corresponding crates or the `rf::prelude` exports.

| Crate | Tier | Justification |
|-------|------|---------------|
| `rf-auth-facade` | stub | Superseded by rf-auth (Phase 20 merge); legacy compatibility shim |
| `rf-cache-facade` | stub | Superseded by rf-cache (Phase 20 merge); legacy compatibility shim |
| `rf-db-facade` | stub | Superseded by rf-orm facade module (Phase 20 merge); legacy compatibility shim |
| `rf-event-facade` | stub | Superseded by rf-events (Phase 20 merge); legacy compatibility shim |
| `rf-mail-facade` | stub | Superseded by rf-mail (Phase 20 merge); legacy compatibility shim |
| `rf-passport-facade` | stub | Superseded by rf-passport facade module (Phase 20 merge); legacy compatibility shim |
| `rf-route-facade` | stub | Superseded by rf-routing facade module (Phase 20 merge); legacy compatibility shim |
| `rf-sanctum-facade` | stub | Superseded by rf-sanctum facade module (Phase 20 merge); legacy compatibility shim |
| `rf-storage-facade` | stub | Superseded by rf-storage (Phase 20 merge); legacy compatibility shim |

Note: the smallest *workspace* crates (rf-domain: 369 lines, rf-async-bridge: 222 lines)
have real implementations behind their lib.rs and are classified `beta`/`stable` respectively —
not stub.

---

## Tier Counts

| Tier | Count |
|------|-------|
| stable | 34 |
| beta | 71 |
| experimental | 8 |
| stub | 9 |
| **Total (packages under `crates/` and `extensions/`)** | **122** |

The count includes `rf-full` and all nine facade shims. The umbrella `rf-full`
and the experimental packages are excluded from `default-members`.

Cycle-13 removals: rf-oauth, rf-oauth-server, rf-oauth2-server (redundant OAuth servers → canonical rf-passport),
rf-broadcasting (redundant → canonical rf-broadcast), rf-scheduling (redundant → canonical rf-scheduler),
rf-tinker (redundant → canonical rf-tinker-enhanced). All had zero workspace dependents before removal.

---

## Deprecation Queue (cycle 18)

Crates marked **DEPRECATED** in the beta table above. They remain in the workspace
because they still have at least one dependent; removal is blocked until the
prerequisite migration is complete.

| Deprecated crate | Canonical replacement | Blocking prerequisite before physical removal |
|---|---|---|
| `rf-views` | `rf-view` | Port session-aware flash + `Context` + `redirect_with_success` helpers from rf-views into rf-view; update `tests/probe-sweep/tests/flash_no_bleed.rs` to import from rf-view; confirm flash isolation test still passes. |
| `rf-service-container` | `rf-container` | Migrate `rf-application`'s ~25 import sites from the string-key `Container::singleton("key", …)` API to the TypeId-based `ServiceRegistry` API in rf-container. |

Until those prerequisites are done: do NOT use either deprecated crate in new code.
Use their canonical replacement instead.

---

## OAuth Crate Landscape

**Cycle-13 consolidation: rf-oauth, rf-oauth-server, and rf-oauth2-server were removed.**
`rf-passport` is the single canonical OAuth crate.

| Crate | Role | Status |
|-------|------|--------|
| `rf-passport` | **CANONICAL** — Laravel Passport-style complete OAuth2 server (authorization code + PKCE, password grant, client credentials, personal access tokens, scope management, axum integration). 28 files / 4.7k lines. Requires live DB. | **Supported** — use this for OAuth2 |
| `rf-socialite` | OAuth2 social login — GitHub/Google/Facebook/Twitter client flows. 15 files / 1.8k lines. | **Supported** — use this for social login |

**Rule of thumb:**
- Building an OAuth2 **server** / authorization endpoint: use `rf-passport`.
- Social login / OAuth2 **client** flow: use `rf-socialite`.
- `rf-oauth`, `rf-oauth-server`, `rf-oauth2-server` — removed in cycle 13 (zero dependents, rf-passport is canonical).

---

## Updating the roster

Update the package metadata and this roster together when a package changes
tier. Check the totals in the wiki and documentation index after changing
package membership.
