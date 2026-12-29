//! # RustForge (`rf`)
//!
//! Umbrella crate that re-exports the most common RustForge items under a
//! single import. In your handler files write:
//!
//! ```rust,ignore
//! use rf::prelude::*;
//! ```
//!
//! ## Request, validation and persistence
//!
//! The blog example uses `#[controller]` to resolve model calls. Explicit
//! `.await` is also supported. Run `cargo run --locked -p blog-slice`.
//!
//! ```rust,no_run
//! use rf::prelude::*;
//!
//! Model!(Post: title, body);
//!
//! struct Posts;
//!
//! #[controller]
//! impl Posts {
//!     pub fn index() -> AppResult<impl IntoResponse> {
//!         Ok(json(Post::all()?))
//!     }
//!
//!     pub fn show() -> AppResult<impl IntoResponse> {
//!         let id = input::<i64>("id").or_404()?;
//!         Ok(json(Post::findOrFail(id)?))
//!     }
//!
//!     pub fn store() -> AppResult<impl IntoResponse> {
//!         let data = validate! { title: string.max(100), body: string }?;
//!         Ok(json(Post::create(data)?).status(StatusCode::CREATED))
//!     }
//! }
//!
//! fn routes() {
//!     Route::get("/posts", Posts::index);
//!     Route::get("/posts/{id}", Posts::show).name("posts.show");
//!     Route::post("/posts", Posts::store);
//! }
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT, body TEXT)")?;
//!     routes();
//!     rf::run("127.0.0.1:3000")?;
//!     Ok(())
//! }
//! ```
//!
//! To reuse your own runtime, serve [`app()`] with [`serve`]. The request
//! helpers require the request context installed by [`app()`] or [`run`].
//!
//! ## What is real (as of 1.0)
//!
//! | Primitive | Engine |
//! |-----------|--------|
//! | `Model!(T: fields)` / `Model!(T { … })` | SQLite via rusqlite or PostgreSQL via SQLx |
//! | `validate! { field: type.mods }` | Real rule engine (48 rules) |
//! | `create!` / `find!` / `update!` / `delete!` | Real INSERT / SELECT / UPDATE / DELETE |
//! | `get` / `post` / `put` / `patch` / `delete` routing | Real axum `Router` |
//! | `json(data)` | `application/json` axum response |
//! | `view(name, data)` | Renders `resources/views/<name>.blade.html` |
//! | `input("field")` / `has` / `all()` / `file` | Require `capture_request` middleware |
//! | `Cache::get` / `Cache::put` | In-memory default; Redis optional |
//! | `Auth` / `require_auth` | JWT bearer auth, 401 before body extraction |
//! | `Mail::to(..).send(..)` | In-memory default; SMTP / Mailgun / SES optional |
//! | `Storage::put` / `Storage::get` | Local files by default. Use `Storage::disk(name)` for S3. |
//! | `Broadcast::event` | WebSocket pub/sub |
//!
//! ## Module overview
//!
//! | Module | Description | Key exports |
//! |--------|-------------|-------------|
//! | `rf::prelude` | Everything a typical handler file needs | `Model!`, `validate!`, `create!`, `json`, `input`, `DB`, `Auth`, … |
//! | `rf::web` | HTTP, routing, sessions, views | `get`, `post`, `build_router`, `capture_request`, `Session`, `View` (with `views`) |
//! | `rf::data` | ORM, cache, validation, collections | `DB`, `QueryBuilder`, `Cache`, `Validator`, `Collection` |
//! | `rf::background` | Jobs, queue, events, broadcasting | `Job`, `Queue`, `Event`, `Broadcast` |
//! | `rf::services` | Auth, mail, storage, logging, metrics | `Auth`, `Mail`, `Storage`, `Log` |
//! | `rf::facades` | All facades in one place | `Route`, `Auth`, `DB`, `Cache`, `Mail`, … |
//!
//! ## Extension surfaces (use `rf-full` for the full set)
//!
//! Blade templates, Inertia.js, SSE, API resources, pagination, form requests,
//! file uploads, Gate/Policy authorization, Pest testing, Cashier payments, MCP
//! AI integration, Nightwatch monitoring, Passport OAuth2, Nova admin, Horizon
//! dashboard — all available via the `rf-full` crate which re-exports rf plus every
//! extension surface so existing consumers need only change their dep from `rf` to
//! `rf-full`.

// ============================================================================
// DIRECT RE-EXPORTS (Most Common - Laravel-style)
// ============================================================================

extern crate self as rf;

#[path = "macro_support.rs"]
#[doc(hidden)]
pub mod __macro_support;
mod application;
mod date;
pub mod head;
mod jobs;
pub mod precognition;
mod server;
mod transactional_queue;

pub use date::{now, today, Date};
pub use head::Head;
pub use jobs::Jobs;
pub use precognition::Precognition;
pub use rf_macros::{auto_await, await_calls};
pub use rf_validation::{ValidatedData, ValidatedJson, ValidationRules, Validator};
pub use server::{app, run, serve};
pub use transactional_queue::TransactionalQueue;
mod deferred_http;
#[cfg(feature = "feature-flags")]
mod feature_guard;
mod https;
mod supervisor;
mod verified_auth;
pub use application::{shutdown_signal, Application};
/// Strict TLS 1.3 and pure post-quantum key establishment.
pub use rf_tls as tls;
#[cfg(feature = "providers")]
mod service_scope;
#[cfg(feature = "octane")]
pub use rf_octane::{self as octane, Octane};
#[cfg(feature = "packages")]
pub use rf_package_dev as packages;
#[cfg(feature = "providers")]
pub use rf_providers as providers;
#[cfg(feature = "providers")]
pub use service_scope::{App, Service};

// Standard library re-exports
pub use serde_json;
pub use std::time::Duration;

pub use rf_core::axum_support::Exceptions;
pub use rf_core::{concurrency, process};
pub use rf_core::{
    current_trace_id, scope_trace_id, Concurrency, FakeProcessOutput, PipelineError,
    PipelineOutput, PipelineStageOutput, Process, ProcessFake, ProcessFakeError, ProcessPipeline,
};
pub use rf_core::{Context, ContextError, ContextSnapshot};
pub use rf_logging::{LogChannels, Severity};

// Facades (from merged locations in main crates)
pub use rf_auth::Auth;
pub use rf_routing::{
    global_router, GlobalRouter, RouteFacade as Route, SignedUrl, SignedUrlBuilder, UrlGenerator,
};
// Ready-made bearer-auth guard: `route_layer(from_fn(rf::require_auth))` rejects
// unauthenticated requests with a JSON 401 before the handler + its body extractors.
pub use rf_auth::{require_auth, require_auth_with, Claims, JwtManager};
#[cfg(feature = "cache-redis")]
pub use rf_cache::CacheStore;
pub use rf_cache::{
    with_memo_scope, with_memo_scope_sync, AsyncMemoizedCache, Cache as CacheBackend,
    CacheFacade as Cache, MemoizedCache,
};
#[cfg(feature = "mongodb")]
pub use rf_eloquent::mongo as eloquent_mongo;
#[cfg(feature = "sqlserver")]
pub use rf_eloquent::sqlserver as eloquent_sqlserver;
pub use rf_events::{EventFacade as Event, EventFake};
#[cfg(feature = "feature-flags")]
pub use rf_feature_flags as features;
#[cfg(feature = "feature-flags")]
pub use rf_feature_flags::Feature;
/// HTTP requests, bounded response readers and task-local fakes.
#[cfg(feature = "http-client")]
pub use rf_http_client as http_client;
#[cfg(feature = "http-client")]
pub use rf_http_client::Http;
pub use rf_logging::Log;
pub use rf_mail::MailFacade as Mail;
#[cfg(feature = "mongodb")]
pub use rf_orm::mongo;
#[cfg(feature = "sqlserver")]
pub use rf_orm::sqlserver;
pub use rf_orm::DB;
pub use rf_queue::{CommitDispatch, CommitDispatchError, Jobs as QueueJobs, JobsFake, RecordedJob};
pub use rf_storage::{StorageFacade as Storage, StorageFake};
// Process-global broadcasting facade: `Broadcast::event(channel, name, data)`
// (and `Broadcast::to(..).event(..).with(..)`) publish over the global default
// broadcaster with no `Arc` threaded — callable from inside a background job.
pub use rf_broadcast::Broadcast;
pub use rf_config::Config;
#[cfg(feature = "views")]
pub use rf_view::{Folio, Head as HtmlHead, ViewFacade as View};
pub use rf_web::SessionFacade as Session;

// Ambient request globals (behind the `capture_request` middleware):
// callable as `rf::input("field")`, `rf::file("upload")`, `rf::has("field")`,
// `rf::all()` — same items the prelude exposes, now also at the crate root so
// an `rf::` qualified call compiles without a glob import.
pub use rf_request::{all, file, has, input};

// Session helpers at the crate root for rf::session_scope / rf::in_session_scope
// symmetry with rf_web:: qualified usage.  session_scope is the per-request axum
// middleware fn; in_session_scope() returns true when called inside one.
pub use rf_web::{in_session_scope, session_scope, session_scope_with, SessionMiddleware};
pub use rf_web::{method_field, MethodOverride, OriginalMethod};

// Helpers
pub use rf_global_helpers::{
    app_locale, flash, old, once, once_async, once_async_by, once_by, redirect, trans,
    trans_locale, RedirectResponse, __,
};
#[cfg(feature = "localization")]
pub use rf_global_helpers::{trans_choice, with_locale};
/// Redirect to the previous successful HTML path recorded in the active session.
pub fn back() -> rf_response::ResponseBuilder {
    rf_response::Response::redirect(rf_global_helpers::navigation::previous("/"))
}
pub use rf_global_helpers::Hash;

/// Get the token for the current session-protected request, or generate a standalone token.
pub fn csrf_token() -> String {
    rf_web::current_csrf_token()
        .map(|token| token.to_string())
        .unwrap_or_else(rf_global_helpers::csrf_token)
}

/// Render a hidden form field using the current request's CSRF token.
pub fn csrf_field() -> String {
    rf_web::current_csrf_token()
        .map(|token| rf_web::csrf_field(&token))
        .unwrap_or_else(rf_global_helpers::csrf_field)
}

/// Render the token for a JavaScript client in the current HTTP session.
pub fn csrf_meta() -> String {
    rf_web::current_csrf_token()
        .map(|token| rf_web::csrf_meta(&token))
        .unwrap_or_else(rf_global_helpers::csrf::csrf_meta)
}

// Collections
pub use rf_collections::{collect, collection_macro};
pub use rf_collections::{Collection, KeyedCollection, LazyCollection};
#[cfg(feature = "console")]
pub use rf_console as console;
#[cfg(feature = "console")]
pub use rf_console::{Prompts, Question};
#[cfg(feature = "helpers")]
pub use rf_helpers::{Arr, Number, Str, Stringable};
#[cfg(feature = "localization")]
pub use rf_i18n as lang;
#[cfg(feature = "localization")]
pub use rf_i18n::{AcceptLanguage, I18n, LanguagePackage, TranslationCatalog};

// Macros
pub use rf_macros::controller;
pub use rf_macros::route;
pub use rf_macros::rules;
pub use rf_macros::Model;

// Eloquent CRUD Macros (Laravel-style without json! or .await!)
pub use rf_macros::create;
pub use rf_macros::delete;
pub use rf_macros::find;
pub use rf_macros::update;

// Laravel Helper Macros (Phase 23)
pub use rf_macros::dispatch; // Event dispatching
pub use rf_macros::event;
pub use rf_macros::migration; // Database migration DSL
pub use rf_macros::request; // Form request validation
pub use rf_macros::routes; // Route definition without || (German keyboard friendly)
pub use rf_macros::send_mail;
pub use rf_macros::{
    abort, auth, back, cache, collect, config, csrf, job, redirect, response, session, storage,
    view,
};

// Validation
// Re-export both the trait and RustForge's derive under the same name.
pub use crate::data::validation::Validate;

// Errors
pub use rf_errors::Result;
pub use rf_errors::RustForgeError;

// Response
pub use rf_response::{Response, StreamedEvent};

// ============================================================================
// MODULE 1: prelude - Common imports for 90% of use cases
// ============================================================================

/// Common imports for most RustForge applications.
///
/// ```ignore
/// use rf::prelude::*;
/// ```
///
/// Includes: Route, Auth, DB, Cache, Hash, Collection, Response, etc.
pub mod prelude {
    #[cfg(feature = "providers")]
    pub use crate::providers::{
        discover_packages, inject, Application as ProviderApplication, Injectable,
        Lifetime as ServiceLifetime, ServiceProvider,
    };
    #[cfg(feature = "feature-flags")]
    pub use crate::Feature;
    #[cfg(feature = "http-client")]
    pub use crate::Http;
    pub use crate::{
        now, today, Application, Date, Head, Jobs, Precognition, QueueJobs, TransactionalQueue,
    };
    #[cfg(feature = "providers")]
    pub use crate::{App, Service};
    pub use crate::{
        Concurrency, Context, Exceptions, LogChannels, Process, ProcessPipeline, Severity,
    };

    // Standard library
    pub use std::time::Duration;

    // All Facades (from merged locations in main crates)
    pub use rf_routing::RouteFacade as Route;
    // Real handler-based route registration: `get("/", home_handler)` etc.,
    // served via `rf_routing::global_router().build_router()`.
    pub use rf_routing::{delete, get, patch, post, put};
    // RESTful resource routing sugar: `resource!("/posts", PostController { index, show, store })`
    // maps the standard REST routes onto a controller's handlers in one call,
    // reusing the real `get`/`post`/`put`/`patch`/`delete` registration above.
    pub use rf_routing::resource;
    // Implicit-request global helpers (behind the `capture_request` middleware):
    // `file("image")`, `input("title")`, `has("title")`, `all()`.
    pub use rf_auth::Auth;
    pub use rf_request::{all, file, has, input};
    // Ready-made bearer-auth guard middleware for protected routes:
    // `.route_layer(axum::middleware::from_fn(require_auth))` returns a JSON 401
    // before the handler and its body extractors run (so auth precedes any 422).
    pub use rf_auth::{require_auth, require_auth_with, Claims, JwtManager};
    #[cfg(feature = "cache-redis")]
    pub use rf_cache::RedisCache;
    pub use rf_cache::{Cache as CacheBackend, CacheError, CacheFacade as Cache};
    pub use rf_events::EventFacade as Event;
    pub use rf_logging::Log;
    pub use rf_mail::MailFacade as Mail;
    pub use rf_orm::{Migrator, DB};
    #[cfg(feature = "storage-s3")]
    pub use rf_storage::S3Config;
    pub use rf_storage::{StorageDisk, StorageFacade as Storage};
    // Process-global broadcasting facade (handle-free, job-safe): mirrors the
    // Cache/Mail/Event facades. `Broadcast::event(channel, name, data)` publishes
    // over the global default broadcaster that `websocket_router_default()`
    // serves, so a background job can broadcast with no `Arc` threaded.
    pub use rf_broadcast::Broadcast;
    pub use rf_config::Config;
    #[cfg(feature = "views")]
    pub use rf_view::{Folio, Head as HtmlHead, ViewFacade as View};
    pub use rf_web::SessionFacade as Session;

    // Helpers
    pub use crate::{csrf_field, csrf_meta, csrf_token};
    pub use rf_collections::{collect, Collection};
    pub use rf_global_helpers::{app_locale, flash, old, redirect, trans, trans_locale, Hash, __};
    #[cfg(feature = "localization")]
    pub use rf_global_helpers::{trans_choice, with_locale};
    #[cfg(feature = "helpers")]
    pub use rf_helpers::{Arr, Number, Str, Stringable};

    // Real Response global helpers. `json(data)` builds an `application/json`
    // response from any `Serialize` value; `back()` redirects to the previous
    // page (falling back to `/`); `download(path)` serves a file's bytes with a
    // `Content-Disposition` header. Each returns a `rf_response::ResponseBuilder`,
    // which implements `axum::response::IntoResponse`. (`redirect` above already
    // provides the redirect helper, with its richer flash-message API.)
    // `view(name, data)` renders `resources/views/<name>.blade.html`, interpolating
    // `{{ var }}` from the data, and returns a `text/html` response (a
    // `rf_response::ViewResponse`, which implements `IntoResponse`).
    pub use rf_response::{download, download_async, json, view, IntoResponse, StatusCode};

    // Macros
    pub use rf_macros::{auto_await, await_calls, controller, route, rules, Model};
    // `controller_block!` — the vision controller syntax (function-like macro that
    // generates a struct + async, argument-less handler methods returning
    // `IntoResponse`). Its expansion names `rf_response::IntoResponse` by path,
    // which the `rf_response` re-export further below resolves.
    pub use rf_macros::controller_block;
    pub use rf_macros::validate; // typed validation DSL (validates the current request)
    pub use rf_macros::{create, delete, find, update}; // Eloquent CRUD macros
    pub use rf_macros::{dispatch, migration, request, routes, send_mail}; // Laravel helper macros
    pub use rf_validation::{
        precognitive_files, precognitive_json, precognitive_json_nested, FilePreviewRule,
        FilePreviewRules, ValidatedData, ValidatedJson, ValidationRules, Validator,
        PRECOGNITION_CLIENT_JS,
    };
    // The facade exports qualified session, redirect and job macros as well.
    pub use crate::Validate;
    pub use crate::{back, job, session};
    pub use rf_macros::{
        abort, auth, cache, collect, config, csrf, event, redirect, response, storage, view,
    };

    // Direct trait calls and legacy expansions still use these names.
    // Qualified Model! and CRUD calls also work without a prelude import.
    pub use rf_db_facade::{self, Model, QueryBuilder};
    pub use rf_orm::facade::LookupError;
    pub use {jiff, serde, serde_json};

    // Keep legacy crate paths for prelude users and older macro expansions.
    pub use {
        rf_auth_facade, rf_cache_facade, rf_event_facade, rf_mail_facade, rf_response,
        rf_route_facade, rf_storage_facade,
    };
    // The `validate!` macro expands to code naming `rf_validation::` and
    // `rf_request::` by crate path; re-export those crate names so it resolves
    // through the prelude glob for an `rf`-only consumer.
    #[cfg(feature = "localization")]
    pub use rf_i18n::{AcceptLanguage, I18n, TranslationCatalog};
    pub use {rf_request, rf_validation};
    // routes! uses the same executable registry and guard as Route::get.
    pub use {rf_auth, rf_routing};

    // Core Types
    pub use rf_response::{Response, StreamedEvent};
    // Export the framework error type, but NOT the bare one-parameter
    // `rf_errors::Result<T>` alias: glob-imported through `use rf::prelude::*`
    // it SHADOWED std's two-parameter `Result<T, E>`, so any real
    // `Result<T, SomeOtherError>` (e.g. a `rf_queue` Job's
    // `handle() -> Result<(), QueueError>`, or a `.map_err(..)?` with a foreign
    // error) failed to compile with a misleading E0107/E0308/E0277 that never
    // mentioned the shadow (the MediaFlow #1 blocker). Bare `Result` in app
    // code now means `std::result::Result` again. The one-parameter rf alias is
    // still available under a distinct, non-shadowing name for those who want
    // it (or use `rf_core::AppResult` / `rf::services::errors::Result`).
    pub use rf_errors::Result as RfResult;
    pub use rf_errors::RustForgeError;

    // Terse `?`-based handler path (the honest, first-class Result story).
    //
    // A handler can now be written as an argument-less `async fn` returning
    // `AppResult<impl IntoResponse>` and use `?` on every fallible step:
    //   - `validate! {..}?`     -> `From<ValidationErrors>` renders a 422
    //   - `create!(Model, ..)?` -> `From<String>` (ORM error) renders a 500
    //   - `find!(Model, id).or_404()?` -> `OrNotFound` renders a 404
    // `AppError` already implements `axum::IntoResponse` (via `rf-core`'s `axum`
    // feature, enabled below), so the error variant of the returned `Result`
    // maps itself to the correct HTTP status + framework JSON envelope with NO
    // hand-written `match`/`.status()`. This does NOT hide `Result`/`Option`
    // (a language ceiling) — it makes the idiomatic `?` path ergonomic.
    pub use rf_core::{AppError, AppResult, OrNotFound};

    // ── Stable Queue surface (rf-queue is a stable-tier crate, TIERS.md §Stable)
    // These four items are the minimum a newcomer needs to define and dispatch
    // background jobs without leaving `use rf::prelude::*` + a direct rf-queue dep.
    //   `Queue`      — the driver trait (MemoryQueue / RedisQueue implement it)
    //   `Job`        — the trait to impl for each job struct
    //   `Worker`     — spawns async workers that drain a Queue
    //   `MemoryQueue`— the zero-config development driver (panic-isolated, DLQ-capable)
    pub use rf_queue::{Job as QueueJob, JobHandler, MemoryQueue, Queue, QueueError, Worker};
}

// ============================================================================
// MODULE 2: web - HTTP, Routing, Views
// ============================================================================

/// HTTP, Routing, Views, and Sessions.
///
/// Extension surfaces (Blade, Inertia, API resources, pagination, uploads)
/// are available via `rf-full`.
///
/// ```ignore
/// use rf::web::{Request, Response, Router};
/// ```
pub mod web {
    pub use axum;
    // Request & Response
    pub use rf_request::*;
    pub use rf_response::*;

    // Routing
    pub use rf_routing::*;

    #[cfg(feature = "feature-flags")]
    pub use crate::feature_guard::{require_features, FeatureSubject};
    pub use crate::verified_auth::load_verified_auth;
    pub use rf_web::csrf::{current_csrf_token, CsrfMiddleware};
    pub use rf_web::{method_field, MethodOverride, OriginalMethod};
    pub use rf_web::{CsrfConfig, CsrfLayer, CsrfOriginPolicy, InvalidCsrfOrigin};

    /// Session storage, cookie configuration, and per-request facade.
    pub mod sessions {
        pub use rf_web::{
            in_session_scope, session_scope, session_scope_with, SameSite, SessionConfig,
            SessionFacade as Session, SessionMiddleware,
        };
    }

    // Views & Templates (Tera-backed engine; Blade is in rf-full)
    #[cfg(feature = "views")]
    pub mod views {
        pub use rf_view::*;
    }
}

// ============================================================================
// MODULE 3: data - Database, ORM, Cache, Validation, Collections
// ============================================================================

/// Database, ORM, Caching, Validation, and Collections.
///
/// ```ignore
/// use rf::data::{Model, Query, Validator};
/// use rf::data::cache::Store;
/// use rf::data::Collection;
/// ```
pub mod data {
    // ORM: rf_orm is the foundational ORM that `Model`, the model macros, and the
    // rest of the framework are built on, so it is glob-re-exported at the
    // `rf::data` level. rf_eloquent shares many item and module names with rf_orm
    // (`events`, `relationships`, `scopes`, `polymorphic`, `prelude`, `HasScopes`,
    // `HasManyThrough`, `ModelEvents`, ...); glob-merging both here produced
    // ambiguous-glob-reexport warnings, so rf_eloquent lives under its own
    // namespace instead.
    pub use rf_orm::*;

    /// The Eloquent ORM (`rf_eloquent`), re-exported under its own namespace so its
    /// types stay reachable (e.g. `rf::data::eloquent::HasScopes`) without colliding
    /// with the `rf_orm` exports above.
    pub mod eloquent {
        pub use rf_eloquent::*;
    }

    // Collections (re-export at data level)
    pub use rf_collections::{collect, Collection, LazyCollection};

    // Validation
    pub use rf_validation::Validator;
    pub mod validation {
        pub use rf_macros::rules;
        pub use rf_validation::*;
        pub use rf_validation_derive::Validate;
    }

    // Cache
    pub mod cache {
        pub use rf_cache::*;
    }
}

// ============================================================================
// MODULE 4: background - Jobs, Queue, Events, Notifications, Broadcast
// ============================================================================

/// Background processing: Jobs, Queues, Events, Notifications, Broadcasting.
///
/// SSE (Server-Sent Events) is available via `rf-full`.
///
/// ```ignore
/// use rf::background::{Job, JobPayload, Scheduler};
/// use rf::background::events::Event;
/// use rf::background::broadcast::Channel;
/// ```
pub mod background {
    // Jobs
    pub use rf_jobs::{
        Job, JobBatch, JobChain, JobContext, JobError, JobPayload, JobResult, QueueManager,
        Scheduler,
    };

    // Queue
    pub mod queue {
        pub use rf_queue::*;
    }

    // Events
    pub mod events {
        pub use rf_events::*;
    }

    // Notifications
    pub mod notifications {
        pub use rf_notifications::*;
    }

    // Broadcasting (WebSocket)
    pub mod broadcast {
        pub use rf_broadcast::*;
    }
}

// ============================================================================
// MODULE 5: services - Storage, Mail, Logging, Metrics, Auth
// ============================================================================

/// Infrastructure services: Storage, Mail, Logging, Auth.
///
/// Extension services (Testing/Pest, Payments/Cashier, AI/MCP, Monitoring/Nightwatch,
/// Authorization/Gate, file uploads) are available via `rf-full`.
///
/// ```rust
/// use rf::services::storage::StorageDisk;
/// use rf::services::mail::Mailable;
/// use rf::services::auth::Guard;
/// ```
pub mod services {
    // Storage
    pub mod storage {
        pub use rf_storage::*;
    }

    // Mail
    pub mod mail {
        pub use rf_mail::*;
    }

    // Logging & Metrics
    pub mod logging {
        pub use rf_logging::*;
    }

    pub mod metrics {
        pub use rf_metrics::*;
    }

    // Authentication (core auth; Gate/Policy authorization is in rf-full)
    pub mod auth {
        pub use rf_auth::*;
    }

    // Sanctum (API Tokens)
    pub mod sanctum {
        pub use rf_sanctum::*;
    }

    // Errors
    pub mod errors {
        pub use rf_errors::*;
    }
}

// ============================================================================
// BONUS: facades - All core facades in one place
// ============================================================================

/// All Laravel-style core facades.
///
/// ```ignore
/// use rf::facades::*;
/// ```
pub mod facades {
    #[cfg(feature = "providers")]
    pub use crate::App;
    #[cfg(feature = "feature-flags")]
    pub use crate::Feature;
    #[cfg(feature = "http-client")]
    pub use crate::Http;
    pub use crate::{
        Auth, Broadcast, Cache, Concurrency, Config, Date, Event, Hash, Head, Jobs, Log, Mail,
        Precognition, Process, QueueJobs, Response, Route, Session, Storage, TransactionalQueue,
        Validator, DB,
    };
    #[cfg(feature = "views")]
    pub use crate::{Folio, View};
    pub use rf_sanctum::Sanctum;
}

// ============================================================================
// BONUS: helpers - Global helper functions
// ============================================================================

#[cfg(feature = "helpers")]
mod application_helpers;

/// Global helper functions and utilities.
///
/// String, array, path and URL helpers are available with the `helpers` or `full` feature.
///
/// ```ignore
/// use rf::helpers::*;
/// ```
pub mod helpers {
    #[cfg(feature = "helpers")]
    pub use crate::application_helpers::*;
    pub use rf_global_helpers::*;
    #[cfg(feature = "helpers")]
    pub use rf_helpers::{
        abort, abort_if, abort_unless, action, arr, asset, class_uses_recursive, cookie, dd,
        decrypt, dump, e, encrypt, env, env_or, fake, faker, literal, misc::*, path, path::*,
        preg_replace_array, report, route, secure_asset, secure_url, str, to_action, to_route,
        trait_uses_recursive, uri, url, uses_traits, value, Arr, Cookie, EncryptionError,
        Encryptor, HtmlString, InvalidCookie, KeyRing, Number, NumberError, Str, Stringable, Uri,
        UriError, UsesTraits,
    };
}

// ============================================================================
// BONUS: core - Framework internals
// ============================================================================

/// Core framework types (rarely needed directly).
pub mod core {
    pub use rf_config::*;
    pub use rf_core::*;
    pub use rf_web::*;
}
