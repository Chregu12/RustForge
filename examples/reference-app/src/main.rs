//! # RustForge Reference Application — cycle 7
//!
//! A realistic blog-post API that exercises every stable-core surface end-to-end:
//!
//! | Surface          | How it is exercised                                    |
//! |------------------|--------------------------------------------------------|
//! | AUTH             | POST /auth/register, POST /auth/login, GET /me          |
//! | CRUD + ORM       | GET/POST/PUT/DELETE /posts (Model! + create!/find!/ … )|
//! | MIGRATIONS       | DB::statement() at startup creates all tables          |
//! | VALIDATION       | validate! DSL on create/update payloads (422 on fail)  |
//! | CACHE            | CacheFacade on GET /posts list (MemoryCache default)   |
//! | STORAGE          | Named disk for POST /upload and GET /storage/{id}       |
//! | QUEUE + JOB      | TransactionalQueue + Worker + SendWelcomeJob on signup |
//! | MAIL             | MailFacade::send() on register (FileMailer default)    |
//! | HEALTH           | GET /health (rf-health, memory and database checks)    |
//! | METRICS          | GET /metrics (rf-metrics, Prometheus)                  |
//! | OBSERVABILITY    | rf-logging structured tracing throughout               |
//!
//! ## Environment switches (CI vs production)
//!
//! | Env var             | Absent / default              | Present                                          |
//! |---------------------|-------------------------------|--------------------------------------------------|
//! | `APP_ENV`           | development                   | production mode with `production` or `prod`      |
//! | `DATABASE_URL`      | in-memory SQLite (rusqlite)   | SQLite file path OR `postgres://...` URL         |
//! | `JWT_SECRET`        | built-in dev secret           | custom secret (>= 32 chars)                      |
//! | `SMTP_HOST`         | FileMailer → writes .eml      | real SMTP (+ PORT/USER/PASS)                     |
//! | `SMTP_PORT`         | 465                           | custom SMTP port                                 |
//! | `SMTP_USER`         | (none)                        | SMTP username                                    |
//! | `SMTP_PASS`         | (none)                        | SMTP password                                    |
//! | `MAIL_FROM`         | noreply@rustforge.local       | required for production SMTP                     |
//! | `SMTP_CA_DER`       | (none)                        | additional root certificate path for this relay  |
//! | `MAIL_MAILBOX`      | /tmp/rustforge-mailbox        | custom .eml directory                            |
//! | `RF_QUEUE_WORKER`   | true                          | false leaves welcome jobs for another replica    |
//! | `RF_POSTS_REDIS_URL` | process memory                | shared post cache with SQL fallback              |
//! | `HOST`              | 0.0.0.0                       | listen IP address                                |
//! | `PORT`              | 3000                          | custom listen port                               |
//!
//! ## Postgres support
//!
//! Set `DATABASE_URL` to a `postgres://` URL and the `DB` facade — and all
//! ORM macros (`Model!`, `create!`, `find!`, `update!`, `delete!`) — will use
//! Postgres via `rf-orm`'s `DBManager` Postgres backend.  The backend rewrites
//! `?` placeholders to `$1`/`$2`/… and appends `RETURNING id` on INSERT so the
//! Laravel-DX macros work identically on both databases.
//!
//! ```sh
//! cargo run -p reference-app          # in-memory SQLite, FileMailer, MemoryCache
//! DATABASE_URL=./blog.db cargo run -p reference-app   # persistent SQLite
//! DATABASE_URL=postgres://user:pass@localhost/db cargo run -p reference-app  # Postgres
//! ```
//!
//! RF_POSTS_REDIS_URL selects the shared Redis cache. RF_STORAGE_DISK selects local
//! storage under RF_STORAGE_ROOT (default ./storage/app) or a shared S3 bucket.

mod posts_cache;
mod uploads;

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{DefaultBodyLimit, Extension, Path, State},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post, put},
    Router,
};
use rf::prelude::*;
use rf_auth::{require_auth_with, Claims, JwtManager, PasswordHasher};
use rf_health::{checks::MemoryCheck, health_router, CheckResult, HealthCheck, HealthChecker};
use rf_logging::{init_logging, LogConfig};
use rf_metrics::{metrics_middleware, metrics_router};
use rf_queue::Job as RfJob;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tracing::{info, warn};

// ── ORM Models ───────────────────────────────────────────────────────────────

// Blog post — backed by the `posts` SQLite table.
Model!(Post {
    title: String,
    body: String,
    user_id: i64,
});

// ── Welcome Mail (defined at module level — trait impls must be at item level) ──

/// A welcome message sent to new registrants via MailFacade::send().
struct WelcomeMail {
    to: String,
}

impl rf_mail::Mailable for WelcomeMail {
    fn build(&self) -> rf_mail::MailBuilder {
        rf_mail::MailBuilder::new()
            .from(rf_mail::Address::new(rf_mail::MailFacade::default_from()))
            .to(rf_mail::Address::new(self.to.as_str()))
            .subject("Welcome to RustForge Reference App!")
            .text(format!(
                "Hi {}!\n\nThanks for joining the RustForge reference app.\n\nEnjoy!",
                self.to
            ))
    }
}

// ── Background Job: SendWelcomeJob ───────────────────────────────────────────

/// Dispatched on user registration. The worker drains it asynchronously and
/// sends the welcome email via the global MailFacade (FileMailer by default).
#[derive(Serialize, Deserialize)]
struct SendWelcomeJob {
    email: String,
    delivery_key: String,
}

#[async_trait::async_trait]
impl RfJob for SendWelcomeJob {
    async fn handle(&self) -> Result<(), rf_queue::QueueError> {
        let mail = WelcomeMail {
            to: self.email.clone(),
        };
        // The facade performs blocking filesystem or SMTP I/O. Let the
        // queue apply its retry policy if delivery reports an error.
        let key = self.delivery_key.clone();
        tokio::task::spawn_blocking(move || rf_mail::MailFacade::send_with_key(mail, &key))
            .await
            .map_err(|e| rf_queue::QueueError::JobFailed(e.to_string()))?
            .map_err(|e| rf_queue::QueueError::JobFailed(e.to_string()))
    }

    fn queue(&self) -> &str {
        WELCOME_QUEUE
    }

    fn job_type(&self) -> &'static str {
        "send_welcome"
    }
}

// ── Application State ─────────────────────────────────────────────────────────

struct AppState {
    uploads: uploads::Uploads,
    jwt: Arc<JwtManager>,
    hasher: Arc<PasswordHasher>,
}

// (jwt_auth removed — protected routes now use rf_auth::require_auth_with,
// which validates JWTs, populates Auth::user(), and injects Extension<Claims>
// all in one reusable framework middleware.)

// ── Migrations ────────────────────────────────────────────────────────────────

/// Run schema migrations using `DB::statement()`.
///
/// `IF NOT EXISTS` makes this idempotent on every startup.  The DDL is
/// generated to match the active backend: `BIGSERIAL` on Postgres,
/// `INTEGER PRIMARY KEY AUTOINCREMENT` on SQLite.
fn run_migrations() -> anyhow::Result<()> {
    let pg = DB::connection_name().starts_with("postgres");

    let (users_ddl, posts_ddl, files_ddl) = if pg {
        (
            "CREATE TABLE IF NOT EXISTS users (\
                 id BIGSERIAL PRIMARY KEY, \
                 email TEXT NOT NULL UNIQUE, \
                 password_hash TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS posts (\
                 id BIGSERIAL PRIMARY KEY, \
                 title TEXT NOT NULL, \
                 body TEXT NOT NULL, \
                 user_id BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS files (\
                 id BIGSERIAL PRIMARY KEY, \
                 path TEXT NOT NULL, \
                 filename TEXT NOT NULL)",
        )
    } else {
        (
            "CREATE TABLE IF NOT EXISTS users (\
                 id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 email TEXT NOT NULL UNIQUE, \
                 password_hash TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS posts (\
                 id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 title TEXT NOT NULL, \
                 body TEXT NOT NULL, \
                 user_id INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS files (\
                 id INTEGER PRIMARY KEY AUTOINCREMENT, \
                 path TEXT NOT NULL, \
                 filename TEXT NOT NULL)",
        )
    };

    DB::write_transaction(|| {
        if pg {
            // Serialize DDL on concurrent starts, including first-time table creation.
            DB::statement("SELECT pg_advisory_xact_lock(1731218241, 144751212)")?;
        }
        for (table, ddl) in [
            ("users", users_ddl),
            ("posts", posts_ddl),
            ("files", files_ddl),
        ] {
            DB::statement(ddl).map_err(|error| format!("create {table} table: {error}"))?;
        }
        uploads::migrate(pg)?;
        TransactionalQueue::migrate()?;
        posts_cache::migrate()
    })
    .map_err(|error| anyhow::anyhow!("migration: {error}"))
}

fn configure_database(require_persistence: bool) -> anyhow::Result<()> {
    let url = match std::env::var("DATABASE_URL") {
        Ok(url) => url,
        Err(std::env::VarError::NotPresent) => String::new(),
        Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("DATABASE_URL must be valid UTF-8"),
    };

    let postgres = url.starts_with("postgres://") || url.starts_with("postgresql://");
    if !cfg!(feature = "sqlite") && !postgres {
        anyhow::bail!("this build requires a PostgreSQL DATABASE_URL (postgres:// or postgresql://)");
    }
    let in_memory = matches!(url.as_str(), "" | "default" | ":memory:");
    if require_persistence && in_memory {
        anyhow::bail!("production requires DATABASE_URL to point to a persistent database, as does RF_QUEUE_WORKER=false");
    }
    if url.is_empty() {
        info!("Using in-memory SQLite");
        return Ok(());
    }

    let backend = if postgres {
        "Postgres"
    } else if in_memory {
        "in-memory SQLite"
    } else {
        "SQLite file"
    };
    // Connection errors can include the configured URL, which may contain credentials.
    DB::connection(&url).map_err(|_| {
        anyhow::anyhow!("could not connect to the {backend} database configured by DATABASE_URL")
    })?;
    if require_persistence && !postgres {
        // SQLite also accepts URI filenames. Inspect the actual main database
        // so memory and temporary URI forms cannot bypass the production check.
        let databases = DB::select("PRAGMA database_list", &[])
            .map_err(|_| anyhow::anyhow!("could not verify SQLite persistence"))?;
        let persistent = databases.iter().any(|row| {
            row["name"].as_str() == Some("main")
                && row["file"].as_str().is_some_and(|path| !path.is_empty())
        });
        if !persistent {
            anyhow::bail!("production requires DATABASE_URL to point to a persistent database, as does RF_QUEUE_WORKER=false");
        }
    }
    info!(backend, "Database connected");
    Ok(())
}

fn configure_jwt(production: bool) -> anyhow::Result<JwtManager> {
    const DEV_JWT_SECRET: &str = "rustforge-reference-app-jwt-secret-key-32ch!!";
    const TEMPLATE_JWT_SECRET: &str = "REPLACE_WITH_RANDOM_32_CHAR_HEX_SECRET";

    let secret = match std::env::var("JWT_SECRET") {
        Ok(secret) => secret,
        Err(std::env::VarError::NotPresent) => DEV_JWT_SECRET.to_string(),
        Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("JWT_SECRET must be valid UTF-8"),
    };
    if production
        && (secret.trim().len() < 32
            || [DEV_JWT_SECRET, TEMPLATE_JWT_SECRET].contains(&secret.trim()))
    {
        anyhow::bail!("production requires a deployment-specific JWT_SECRET");
    }
    Ok(JwtManager::new(&secret)?)
}

// The DB facade is synchronous. Keep at most one blocking probe in flight
// even when the HTTP request times out and the underlying query keeps running.
struct DatabaseCheck {
    permit: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl HealthCheck for DatabaseCheck {
    fn name(&self) -> &str {
        "database"
    }

    async fn check(&self) -> CheckResult {
        let check = async {
            let Ok(permit) = self.permit.clone().acquire_owned().await else {
                return false;
            };
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                DB::select(
                    "SELECT c.generation, f.ready, f.disk, f.user_id FROM rf_posts_cache_state c
                     LEFT JOIN users u ON 1 = 0
                     LEFT JOIN posts p ON 1 = 0
                     LEFT JOIN files f ON 1 = 0
                     LEFT JOIN rf_queue_jobs q ON 1 = 0
                     WHERE c.id = 1",
                    &[],
                )
                .is_ok_and(|rows| rows.len() == 1)
            })
            .await
            .unwrap_or(false)
        };

        match tokio::time::timeout(Duration::from_secs(2), check).await {
            Ok(true) => CheckResult::healthy(self.name()),
            _ => CheckResult::unhealthy(self.name(), "Database probe failed"),
        }
    }
}

fn internal_error_response(error: impl std::fmt::Display) -> rf_response::ResponseBuilder {
    tracing::error!(%error, "Request failed");
    json(serde_json::json!({"error": "Internal server error"}))
        .status(StatusCode::INTERNAL_SERVER_ERROR)
}

// ── Auth Handlers ─────────────────────────────────────────────────────────────

/// POST /auth/register
///
/// Validates email + password (≥ 8 chars) via `validate!`, hashes the password
/// with bcrypt, inserts it once per email address, and dispatches a
/// `SendWelcomeJob` in the same transaction as the account.
async fn register_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    // validate! reads from the capture_request task-local scope (body/query fields).
    if validate! { email: email, password: string.min(8) }.is_err() {
        return json(serde_json::json!({
            "error": "Validation failed",
            "details": "email is required; password must be at least 8 characters"
        }))
        .status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    let email: String = input("email").unwrap_or_default();
    let password: String = input("password").unwrap_or_default();

    // Hash the password with bcrypt via rf-auth PasswordHasher.
    let hasher = state.hasher.clone();
    let account_email = email.clone();
    let account = tokio::task::spawn_blocking(move || {
        let hash = hasher.hash(&password).map_err(|error| error.to_string())?;
        DB::transaction(|| {
            let inserted = DB::select(
                "INSERT INTO users (email, password_hash) VALUES (?, ?) \
                 ON CONFLICT (email) DO NOTHING RETURNING id",
                &[account_email.clone().into(), hash.into()],
            )?;
            let Some(row) = inserted.first() else {
                return Ok(None);
            };
            let id = row["id"]
                .as_i64()
                .ok_or("Missing account ID after registration")?;
            TransactionalQueue::enqueue(SendWelcomeJob {
                email: account_email,
                delivery_key: uuid::Uuid::new_v4().to_string(),
            })?;
            Ok(Some(id))
        })
    })
    .await;
    let user_id = match account {
        Ok(Ok(Some(id))) => id,
        Ok(Ok(None)) => {
            return json(serde_json::json!({"error": "Email already registered"}))
                .status(StatusCode::CONFLICT)
        }
        Ok(Err(e)) => return internal_error_response(e),
        Err(e) => return internal_error_response(e),
    };

    info!(user_id, "User registered");
    json(serde_json::json!({"id": user_id, "email": email})).status(StatusCode::CREATED)
}

/// POST /auth/login
///
/// Validates credentials, looks up the user via raw `DB::select`, verifies the
/// bcrypt hash with `PasswordHasher::verify_timing_safe`, and issues a JWT via
/// `JwtManager::generate_token`.
async fn login_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if validate! { email: email, password: string }.is_err() {
        return json(serde_json::json!({"error": "email and password are required"}))
            .status(StatusCode::UNPROCESSABLE_ENTITY);
    }

    let email: String = input("email").unwrap_or_default();
    let password: String = input("password").unwrap_or_default();

    // Look up user by email using the raw SQL facade.
    let rows = match DB::select(
        "SELECT id, email, password_hash FROM users WHERE email = ?",
        &[serde_json::Value::String(email.clone())],
    ) {
        Ok(r) => r,
        Err(e) => return internal_error_response(e),
    };

    let user = match rows.into_iter().next() {
        Some(u) => u,
        None => {
            return json(serde_json::json!({"error": "Invalid credentials"}))
                .status(StatusCode::UNAUTHORIZED)
        }
    };

    let Some(user_id) = user["id"].as_i64().and_then(|id| i32::try_from(id).ok()) else {
        return internal_error_response("Account ID cannot be represented by JWT claims");
    };

    // Keep password verification off Tokio's HTTP worker threads.
    let hasher = state.hasher.clone();
    let valid = tokio::task::spawn_blocking(move || {
        let hash = user["password_hash"].as_str().unwrap_or_default();
        hasher.verify_timing_safe(&password, hash)
    })
    .await;
    let valid = match valid {
        Ok(Ok(valid)) => valid,
        Ok(Err(e)) => return internal_error_response(e),
        Err(e) => return internal_error_response(e),
    };
    if !valid {
        return json(serde_json::json!({"error": "Invalid credentials"}))
            .status(StatusCode::UNAUTHORIZED);
    }

    // Issue JWT (24-hour expiry).
    let claims = Claims::new(user_id, email.clone(), vec!["user".to_string()], 24);
    let token = match state.jwt.generate_token(&claims) {
        Ok(t) => t,
        Err(e) => return internal_error_response(e),
    };

    info!(user_id, "User logged in");
    json(serde_json::json!({"token": token, "user_id": user_id, "email": email}))
}

/// GET /me — protected by `jwt_auth` route_layer; reads Claims from extensions.
async fn me_handler(Extension(claims): Extension<Claims>) -> impl IntoResponse {
    json(serde_json::json!({
        "user_id": claims.user_id,
        "email": claims.sub,
        "roles": claims.roles,
    }))
}

// ── Post CRUD Handlers ────────────────────────────────────────────────────────

fn post_database_error(error: String) -> AppError {
    tracing::error!(%error, "Post database operation failed");
    AppError::from("Post database operation failed")
}

/// GET /posts — cache the public list for 60 seconds.
#[auto_await]
async fn list_posts_handler() -> AppResult<impl IntoResponse> {
    let (generation, cached) = posts_cache::lookup().await.map_err(post_database_error)?;
    if let Some(cached) = cached {
        return Ok(json(cached));
    }

    let posts = Post::all().map_err(post_database_error)?;
    posts_cache::store(&generation, &posts).await;
    Ok(json(posts))
}

/// GET /posts/{id}
#[auto_await]
async fn show_post_handler(Path(id): Path<i64>) -> AppResult<impl IntoResponse> {
    let post = Post::find(id)
        .map_err(post_database_error)?
        .or_404_with("Post")?;
    Ok(json(post))
}

/// POST /posts — create a post owned by the authenticated user.
#[auto_await]
async fn create_post_handler(Extension(claims): Extension<Claims>) -> AppResult<impl IntoResponse> {
    let mut data = validate! { title: string.max(200), body: string }?;
    let user_id = i64::from(claims.user_id);
    data.data.insert("user_id".to_string(), user_id.into());
    let post = Post::create(data).map_err(post_database_error)?;

    info!(user_id, "Post created");
    Ok(json(post).status(StatusCode::CREATED))
}

/// PUT /posts/{id} — update a post owned by the authenticated user.
#[auto_await]
async fn update_post_handler(
    Path(id): Path<i64>,
    Extension(claims): Extension<Claims>,
) -> AppResult<impl IntoResponse> {
    let data = validate! { title: string.max(200), body: string }?;
    let post = DB::table("posts")
        .filter("id", id)
        .filter("user_id", i64::from(claims.user_id));

    if post.clone().update(data).map_err(post_database_error)? == 0 {
        return Err(AppError::NotFound {
            resource: "Post".into(),
        });
    }

    let updated = post
        .first()
        .map_err(post_database_error)?
        .or_404_with("Post")?;
    Ok(json(updated))
}

/// DELETE /posts/{id} — delete a post owned by the authenticated user.
#[auto_await]
async fn delete_post_handler(
    Path(id): Path<i64>,
    Extension(claims): Extension<Claims>,
) -> AppResult<impl IntoResponse> {
    let affected = DB::table("posts")
        .filter("id", id)
        .filter("user_id", i64::from(claims.user_id))
        .delete()
        .map_err(post_database_error)?;

    if affected == 0 {
        return Err(AppError::NotFound {
            resource: "Post".into(),
        });
    }

    Ok(Response::no_content())
}

// ── main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ── Logging (rf-logging: structured tracing via tracing-subscriber) ──────
    init_logging(LogConfig::default()).map_err(|e| anyhow::anyhow!("{e}"))?;
    info!("RustForge Reference App starting up");

    let production = std::env::var("APP_ENV").is_ok_and(|value| {
        value.trim().eq_ignore_ascii_case("production") || value.trim().eq_ignore_ascii_case("prod")
    });
    let jwt = Arc::new(configure_jwt(production)?);
    let upload_driver = uploads::driver()?;

    // ── Database ─────────────────────────────────────────────────────────────
    // DATABASE_URL selects the backend and connection target:
    //   - absent / empty     → in-memory SQLite (hermetic, data lost on exit)
    //   - SQLite path        → persistent SQLite file
    //   - postgres://...     → Postgres via rf-orm DBManager (sqlx PgPool,
    //                          AsyncBridge). Placeholders (?) are rewritten
    //                          automatically; RETURNING id is appended on INSERT.
    let worker_enabled = match std::env::var("RF_QUEUE_WORKER") {
        Err(std::env::VarError::NotPresent) => true,
        Ok(value) if value == "true" => true,
        Ok(value) if value == "false" => false,
        _ => anyhow::bail!("RF_QUEUE_WORKER must be true or false"),
    };

    // A publisher with no worker needs a database other processes can open.
    configure_database(production || !worker_enabled)?;
    run_migrations()?;
    posts_cache::configure().await?;
    info!("Schema migrations applied (CREATE TABLE IF NOT EXISTS)");

    // ── Mail ──────────────────────────────────────────────────────────────────
    // Default: FileMailer writes .eml files to $MAIL_MAILBOX (or /tmp/rustforge-mailbox).
    // SMTP: set SMTP_HOST (+ optional SMTP_PORT / SMTP_USER / SMTP_PASS).
    if std::env::var_os("SMTP_HOST").is_some() {
        let smtp_host = std::env::var("SMTP_HOST")
            .ok()
            .filter(|host| !host.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("SMTP_HOST must be a nonempty hostname"))?;
        let port = match std::env::var("SMTP_PORT") {
            Err(std::env::VarError::NotPresent) => 465,
            value => value
                .ok()
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|port| *port != 0)
                .ok_or_else(|| anyhow::anyhow!("SMTP_PORT must be between 1 and 65535"))?,
        };
        let from_address = rf_mail::MailFacade::default_from();
        if from_address.trim().is_empty()
            || (production && from_address.eq_ignore_ascii_case("noreply@rustforge.local"))
        {
            anyhow::bail!("set MAIL_FROM to a sender accepted by your SMTP relay");
        }
        let credential = |key: &str| match std::env::var(key) {
            Err(std::env::VarError::NotPresent) => Ok(String::new()),
            value => value.map_err(|_| anyhow::anyhow!("{key} must be valid UTF-8")),
        };
        let smtp_cfg = rf_mail::SmtpConfig {
            host: smtp_host,
            port,
            username: credential("SMTP_USER")?,
            password: credential("SMTP_PASS")?,
            from_address,
            from_name: Some("RustForge Reference App".to_string()),
        };
        match std::env::var_os("SMTP_CA_DER") {
            Some(path) => {
                let der =
                    std::fs::read(path).map_err(|_| anyhow::anyhow!("cannot read SMTP_CA_DER"))?;
                rf_mail::MailFacade::smtp_with_root_certificate(smtp_cfg, &der)
            }
            None => rf_mail::MailFacade::smtp(smtp_cfg),
        }
        .map_err(|_| {
            anyhow::anyhow!(
                "invalid SMTP configuration, check MAIL_FROM, SMTP_USER, SMTP_PASS and SMTP_CA_DER"
            )
        })?;
        info!("SMTP mail transport configured");
    } else {
        info!("Using the local file mailbox");
    }

    // Validate transport settings before probing the upload disk with a write.
    let state = Arc::new(AppState {
        jwt,
        hasher: Arc::new(PasswordHasher::bcrypt(12)?),
        uploads: uploads::configure(upload_driver).await?,
    });

    // ── Queue + Worker ────────────────────────────────────────────────────────
    Jobs::set_queue(Arc::new(TransactionalQueue));

    // ── Health ────────────────────────────────────────────────────────────────
    let health_checker = HealthChecker::new()
        .add_check(MemoryCheck::default())
        .add_check(state.uploads.probe())
        .add_check(DatabaseCheck {
            permit: Arc::new(Semaphore::new(1)),
        });

    // ── Router ────────────────────────────────────────────────────────────────

    // Protected routes: require_auth_with validates JWTs, sets up Auth:: scope,
    // and injects Extension<Claims> — replacing the old hand-rolled jwt_auth.
    let jwt_mw = require_auth_with(state.jwt.clone());
    let protected: Router<Arc<AppState>> = Router::new()
        .route("/me", get(me_handler))
        .route("/posts", post(create_post_handler))
        .route(
            "/posts/{id}",
            put(update_post_handler).delete(delete_post_handler),
        )
        .route_layer(middleware::from_fn(jwt_mw));

    // Main API router: capture_request buffers the body so input() / validate!
    // work in handlers (public + protected routes share the same middleware).
    let api: Router<Arc<AppState>> = Router::new()
        .route("/auth/register", post(register_handler))
        .route("/auth/login", post(login_handler))
        .route("/posts", get(list_posts_handler))
        .route("/posts/{id}", get(show_post_handler))
        .merge(protected)
        .layer(middleware::from_fn(rf::web::capture_request));

    // Upload sub-router WITHOUT capture_request: rf-request drains multipart
    // into the task-local scope and rebuilds with an empty body, so axum's own
    // Multipart extractor would see nothing. This route needs the raw body.
    let upload_router: Router<Arc<AppState>> = Router::new()
        .route("/upload", post(uploads::upload))
        .route("/storage/{id}", get(uploads::download))
        .layer(DefaultBodyLimit::max(uploads::MAX_BYTES + 64 * 1024))
        .route_layer(middleware::from_fn(require_auth_with(state.jwt.clone())));

    // Assemble: stateful routes first (with_state → Router<()>), then merge
    // the already-stateless health and metrics routers.
    let app: Router = Router::new()
        .merge(api)
        .merge(upload_router)
        .with_state(state)
        .merge(health_router(health_checker)) // GET /health, /health/live, /health/ready
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn(metrics_middleware))
        .merge(metrics_router()); // Exclude scrapes from request counts.

    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_string());
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string());
    let addr = std::net::SocketAddr::new(host.parse()?, port.parse()?);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(addr = %addr, "RustForge Reference App listening");

    if !worker_enabled {
        info!("Welcome jobs will be handled by another instance");
        return Ok(rf::serve(listener, app).await?);
    }
    // Stop taking requests first. Do not cancel an in-flight delivery.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let background = tokio::spawn(run_welcome_worker(stopped));
    let result = rf::serve(listener, app).await;
    stop.send_replace(true);
    background.await?;
    result?;
    Ok(())
}

const WELCOME_QUEUE: &str = "reference-welcome";

fn welcome_worker() -> Worker {
    Worker::new(Jobs::queue())
        .queues(vec![WELCOME_QUEUE.to_owned()])
        .register::<SendWelcomeJob>()
        .poll_interval(Duration::from_millis(250))
}

async fn run_welcome_worker(mut stopped: tokio::sync::watch::Receiver<bool>) {
    while !*stopped.borrow() {
        let outcome = welcome_worker()
            .run_until(async {
                let _ = stopped.wait_for(|stop| *stop).await;
            })
            .await;
        if let Err(error) = outcome {
            // Keep liveness available during a database outage. A failed
            // acknowledgement will be retried after the reservation expires.
            warn!(%error, "Welcome worker lost its queue, retrying");
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = stopped.changed() => break,
            }
        }
    }
    // Remaining jobs survive shutdown. Limit final polling so replicas
    // receiving new registrations cannot keep this instance alive forever.
    let worker = welcome_worker();
    for _ in 0..16 {
        if !matches!(worker.work_once().await, Ok(true)) {
            break;
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use rf_request::{with_request_context, RequestContext};
    use serde_json::json;

    async fn assert_registration_conflicts() {
        let state = Arc::new(AppState {
            uploads: uploads::Uploads::new(Storage::disk("local"), "local"),
            jwt: Arc::new(JwtManager::new("reference-app-test-key-not-for-deployment").unwrap()),
            hasher: Arc::new(PasswordHasher::bcrypt(4).unwrap()),
        });
        let queue = Arc::new(TransactionalQueue);
        Jobs::set_queue(queue.clone());
        let request = |email: &str| {
            Arc::new(RequestContext {
                fields: [
                    ("email".to_string(), json!(email)),
                    ("password".to_string(), json!("test-password")),
                ]
                .into(),
                ..Default::default()
            })
        };

        let email = "parallel@example.com";
        let (first, second) = tokio::join!(
            with_request_context(request(email), register_handler(State(state.clone()))),
            with_request_context(request(email), register_handler(State(state.clone()))),
        );
        let mut statuses = [
            first.into_response().status().as_u16(),
            second.into_response().status().as_u16(),
        ];
        statuses.sort_unstable();
        assert_eq!(statuses, [201, 409]);
        let accounts = DB::table("users")
            .filter("email", email)
            .count()
            .await
            .unwrap();
        assert_eq!(accounts, 1);
        assert_eq!(queue.size(WELCOME_QUEUE).await.unwrap(), 1);

        DB::statement(
            "CREATE TRIGGER queue_failure BEFORE INSERT ON rf_queue_jobs
             BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END",
        )
        .unwrap();
        let rejected = with_request_context(
            request("rollback@example.com"),
            register_handler(State(state.clone())),
        )
        .await
        .into_response();
        assert_eq!(rejected.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            DB::table("users")
                .filter("email", "rollback@example.com")
                .count()
                .await
                .unwrap(),
            0
        );
        DB::statement("DROP TRIGGER queue_failure").unwrap();
        DB::statement(
            "CREATE TRIGGER queue_dropped BEFORE INSERT ON rf_queue_jobs
             BEGIN SELECT RAISE(IGNORE); END",
        )
        .unwrap();
        let dropped = with_request_context(
            request("dropped@example.com"),
            register_handler(State(state.clone())),
        )
        .await
        .into_response();
        assert_eq!(dropped.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            DB::table("users")
                .filter("email", "dropped@example.com")
                .count()
                .await
                .unwrap(),
            0
        );
        DB::statement("DROP TRIGGER queue_dropped").unwrap();

        DB::statement(
            "CREATE TRIGGER registration_failure BEFORE INSERT ON users
             WHEN NEW.email = 'failure@example.com'
             BEGIN SELECT RAISE(ABORT, 'UNIQUE violation unrelated to email'); END",
        )
        .unwrap();
        let failure = with_request_context(
            request("failure@example.com"),
            register_handler(State(state)),
        )
        .await
        .into_response();
        assert_eq!(failure.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(queue.size(WELCOME_QUEUE).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn sqlite_readiness_registration_and_posts() {
        let checker = HealthChecker::new().add_check(DatabaseCheck {
            permit: Arc::new(Semaphore::new(1)),
        });

        assert_eq!(checker.check_readiness().await.readiness_http_status(), 503);
        assert_eq!(checker.check_liveness().await.http_status(), 200);

        run_migrations().unwrap();

        assert_eq!(checker.check_readiness().await.readiness_http_status(), 200);

        DB::statement(
            "INSERT INTO users (id, email, password_hash) VALUES
                (1, 'owner@example.com', 'unused'),
                (2, 'other@example.com', 'unused')",
        )
        .unwrap();
        assert_registration_conflicts().await;
        let owner = Claims::new(1, "owner@example.com".into(), vec![], 1);
        let other = Claims::new(2, "other@example.com".into(), vec![], 1);

        let request = |title: &str| {
            Arc::new(RequestContext {
                fields: [
                    ("title".to_string(), json!(title)),
                    ("body".to_string(), json!("Post body")),
                    ("user_id".to_string(), json!(2)),
                ]
                .into(),
                ..Default::default()
            })
        };

        let created = with_request_context(
            request("Original title"),
            create_post_handler(Extension(owner.clone())),
        )
        .await
        .into_response();
        assert_eq!(created.status(), StatusCode::CREATED);

        let update = with_request_context(
            request("Foreign update"),
            update_post_handler(Path(1), Extension(other.clone())),
        )
        .await
        .into_response();
        assert_eq!(update.status(), StatusCode::NOT_FOUND);

        let delete = delete_post_handler(Path(1), Extension(other))
            .await
            .into_response();
        assert_eq!(delete.status(), StatusCode::NOT_FOUND);
        let original = Post::find(1).await.unwrap().unwrap();
        assert_eq!(original["title"], "Original title");
        assert_eq!(original["user_id"], 1);

        // Simulate a cache miss paused after the query, before it can publish.
        let (old_generation, cached) = posts_cache::lookup().await.unwrap();
        assert!(cached.is_none());
        let old_posts = Post::all().await.unwrap();

        let update = with_request_context(
            request("Updated title"),
            update_post_handler(Path(1), Extension(owner.clone())),
        )
        .await
        .into_response();
        assert_eq!(update.status(), StatusCode::OK);
        let updated = Post::find(1).await.unwrap().unwrap();
        assert_eq!(updated["title"], "Updated title");
        assert_eq!(updated["user_id"], 1);

        assert_eq!(
            list_posts_handler().await.into_response().status(),
            StatusCode::OK
        );
        posts_cache::store(&old_generation, &old_posts).await;
        assert_eq!(
            posts_cache::lookup().await.unwrap().1.unwrap()[0]["title"],
            "Updated title"
        );

        let delete = delete_post_handler(Path(1), Extension(owner))
            .await
            .into_response();
        assert_eq!(delete.status(), StatusCode::NO_CONTENT);
        assert!(Post::find(1).await.unwrap().is_none());
        assert!(posts_cache::lookup().await.unwrap().1.is_none());

        DB::statement("DROP TABLE posts").unwrap();
        let response = show_post_handler(Path(1)).await.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("no such table"));
    }
}
