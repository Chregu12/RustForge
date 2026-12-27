//! RustForge's reference API. See README.md for the development and deployment profiles.

mod config;
mod welcome;

use std::{future::Future, sync::Arc, time::Duration};

use axum::{
    extract::{DefaultBodyLimit, Extension, Multipart, Path, Query, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::{get, post, put},
    Json, Router,
};
use rf::prelude::*;
use rf_auth::{require_auth_with, Claims, JwtManager, PasswordHasher};
use rf_health::{health_router, CheckResult, HealthCheck, HealthChecker};
use rf_logging::{init_logging, LogConfig, LogFormat};
use rf_metrics::metrics_router;
use rf_ratelimit::{MemoryRateLimiter, RateLimitConfig, RateLimitLayer};
use serde::Deserialize;
use serde_json::json as value;
use tokio::sync::Semaphore;
use tracing::{error, info};
use welcome::Welcome;

Model!(User {
    email: String,
    password_hash: String,
});

Model!(Post {
    title: String,
    body: String,
    user_id: i64,
});

struct AppState {
    jwt: Arc<JwtManager>,
    hasher: PasswordHasher,
    dummy_hash: String,
    password_slots: Arc<Semaphore>,
    welcome: Welcome,
}

type SharedState = Arc<AppState>;

struct ApiError(StatusCode, &'static str);

impl ApiError {
    // A database driver or filesystem error may contain user input or credentials.
    #[track_caller]
    fn internal<E>(_error: E) -> Self {
        error!(category = std::any::type_name::<E>(), location = %std::panic::Location::caller(), "Reference API operation failed");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }

    // Keep an indeterminate session distinct from a confirmed revocation.
    // Expose no driver details or account information when reads fail.
    #[track_caller]
    fn unavailable<E>(_error: E) -> Self {
        error!(category = std::any::type_name::<E>(), location = %std::panic::Location::caller(), "Reference API database unavailable");
        Self(StatusCode::SERVICE_UNAVAILABLE, "Service unavailable")
    }

    fn registration(error: rf::data::TransactionFailure) -> Self {
        if error.phase() == rf::data::TransactionPhase::Start {
            return Self::unavailable(error);
        }
        // A failed commit acknowledgement can leave the outcome unknown.
        // Never replay a registration or enqueue a second welcome job here.
        error!(phase = ?error.phase(), "Account registration transaction failed");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> HttpResponse {
        json(value!({ "error": self.1 }))
            .status(self.0)
            .into_response()
    }
}

async fn blocking<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(work))
        .await
        .map_err(ApiError::internal)?
}

fn run_migrations(postgres: bool, welcome: Welcome) -> Result<(), String> {
    let (id, user_id) = if postgres {
        ("BIGSERIAL PRIMARY KEY", "BIGINT")
    } else {
        ("INTEGER PRIMARY KEY AUTOINCREMENT", "INTEGER")
    };
    DB::begin_transaction()?;
    let result = (|| {
        if postgres {
            DB::statement("SET LOCAL statement_timeout = '5s'")?;
            DB::statement("SELECT pg_advisory_xact_lock(726314635)")?;
        }
        DB::statement(&format!(
            "CREATE TABLE IF NOT EXISTS users (id {id}, email TEXT NOT NULL UNIQUE, password_hash TEXT NOT NULL)"
        ))?;
        DB::statement(&format!(
            "CREATE TABLE IF NOT EXISTS posts (id {id}, title TEXT NOT NULL, body TEXT NOT NULL, user_id {user_id} NOT NULL)"
        ))?;
        DB::statement(&format!(
            "CREATE TABLE IF NOT EXISTS files (id {id}, path TEXT NOT NULL, filename TEXT NOT NULL)"
        ))?;
        DB::statement(
            "CREATE TABLE IF NOT EXISTS revoked_tokens (jti TEXT PRIMARY KEY, expires_at BIGINT NOT NULL)",
        )?;
        DB::statement(
            "CREATE INDEX IF NOT EXISTS revoked_tokens_expiry ON revoked_tokens(expires_at)",
        )?;
        welcome.migrate(postgres)
    })();

    match result {
        Ok(()) => DB::commit(),
        Err(error) => {
            if let Err(rollback) = DB::rollback() {
                error!(
                    category = std::any::type_name_of_val(&rollback),
                    "Reference schema rollback failed"
                );
            }
            Err(error)
        }
    }
}

struct DatabaseReady;

#[async_trait::async_trait]
impl HealthCheck for DatabaseReady {
    fn name(&self) -> &str {
        "database"
    }

    async fn check(&self) -> CheckResult {
        let probe = tokio::task::spawn_blocking(|| DB::select("SELECT 1 FROM posts LIMIT 1", &[]));
        match tokio::time::timeout(Duration::from_secs(2), probe).await {
            Ok(Ok(Ok(_))) => CheckResult::healthy(self.name()),
            _ => CheckResult::unhealthy(self.name(), "Database unavailable"),
        }
    }
}

#[derive(Deserialize)]
struct Credentials {
    email: String,
    password: String,
}

impl Credentials {
    async fn validate(&self, min_length: usize) -> Result<(), ApiError> {
        if self.email.len() > 254
            || self.password.len() > 72
            || self.password.chars().count() < min_length
            || validate! { email: email }.is_err()
        {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid email or password length",
            ));
        }
        Ok(())
    }
}

fn password_busy() -> ApiError {
    ApiError(
        StatusCode::TOO_MANY_REQUESTS,
        "Authentication is busy. Try again shortly.",
    )
}

async fn register_handler(
    State(state): State<SharedState>,
    Json(credentials): Json<Credentials>,
) -> Result<impl IntoResponse, ApiError> {
    credentials.validate(12).await?;
    let permit = state
        .password_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| password_busy())?;
    let Credentials { email, password } = credentials;
    let user = blocking(async move {
        let _permit = permit;
        let hash = state.hasher.hash(&password).map_err(ApiError::internal)?;
        let user_id = DB::transaction_detailed(|| async {
            let result = User::create_or_first_with_status(
                value!({"email": email}),
                value!({"password_hash": hash}),
            )
            .await?;
            let rf::data::Creation::Inserted(row) = result else {
                return Ok(None);
            };
            let id = row["id"].as_i64().ok_or("Invalid user ID")?;
            state.welcome.enqueue(id)?;
            Ok(Some(id))
        })
        .await
        .map_err(ApiError::registration)?
        .ok_or(ApiError(StatusCode::CONFLICT, "Email already registered"))?;
        Ok(value!({ "id": user_id, "email": email }))
    })
    .await?;
    Ok(json(user).status(StatusCode::CREATED))
}

async fn login_handler(
    State(state): State<SharedState>,
    Json(credentials): Json<Credentials>,
) -> Result<impl IntoResponse, ApiError> {
    credentials.validate(1).await?;
    let permit = state
        .password_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| password_busy())?;
    let response = blocking(async move {
        let _permit = permit;
        let Credentials { email, password } = credentials;
        let mut rows = DB::select(
            "SELECT id, password_hash FROM users WHERE email = ?",
            &[email.clone().into()],
        )
        .map_err(ApiError::unavailable)?;
        let user = rows.pop();
        let hash = user
            .as_ref()
            .and_then(|row| row["password_hash"].as_str())
            .unwrap_or(&state.dummy_hash);
        let verified = state
            .hasher
            .verify_timing_safe(&password, hash)
            .map_err(ApiError::internal)?;
        let user = user
            .filter(|_| verified)
            .ok_or(ApiError(StatusCode::UNAUTHORIZED, "Invalid credentials"))?;
        let user_id = user["id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .ok_or_else(|| ApiError::internal("Invalid account ID"))?;
        let claims = Claims::new(user_id, email.clone(), vec!["user".to_string()], 1);
        let token = state
            .jwt
            .generate_token(&claims)
            .map_err(ApiError::internal)?;
        Ok(value!({ "token": token, "user_id": user_id, "email": email }))
    })
    .await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], json(response)))
}

async fn me_handler(Extension(claims): Extension<Claims>) -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store")],
        json(value!({
            "user_id": claims.user_id,
            "email": claims.sub,
            "roles": claims.roles,
        })),
    )
}

fn now() -> Result<i64, ApiError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(ApiError::internal)
}

fn invalid_session() -> ApiError {
    ApiError(StatusCode::UNAUTHORIZED, "Invalid or expired session")
}

/// Run after signature validation. An unavailable database must never turn
/// an unknown revocation status into an authenticated request.
async fn active_session(
    Extension(claims): Extension<Claims>,
    request: axum::extract::Request,
    next: Next,
) -> Result<HttpResponse, ApiError> {
    if claims.exp <= now()? {
        return Err(invalid_session());
    }
    let jti = claims
        .jti
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid_session)?;
    blocking(async move {
        let rows = DB::select(
            "SELECT id FROM users WHERE id = ? AND email = ? AND NOT EXISTS (SELECT 1 FROM revoked_tokens WHERE jti = ?)",
            &[i64::from(claims.user_id).into(), claims.sub.into(), jti.into()],
        )
        .map_err(ApiError::unavailable)?;
        if rows.is_empty() {
            return Err(invalid_session());
        }
        Ok(())
    })
    .await?;
    Ok(next.run(request).await)
}

async fn logout_handler(Extension(claims): Extension<Claims>) -> Result<StatusCode, ApiError> {
    let jti = claims.jti.ok_or_else(invalid_session)?;
    blocking(async move {
        // Retain a margin for clocks on other replicas. Revoke only this
        // login so that a second browser remains signed in.
        DB::delete("DELETE FROM revoked_tokens WHERE expires_at < ?", &[(now()? - 300).into()])
            .map_err(ApiError::internal)?;
        DB::update(
            "INSERT INTO revoked_tokens (jti, expires_at) VALUES (?, ?) ON CONFLICT (jti) DO NOTHING",
            &[jti.into(), claims.exp.into()],
        )
        .map_err(ApiError::internal)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

#[derive(Deserialize)]
struct PostsQuery {
    #[serde(default)]
    after: i64,
}

async fn list_posts_handler(Query(page): Query<PostsQuery>) -> Result<impl IntoResponse, ApiError> {
    let posts = blocking(async move {
        DB::select(
            "SELECT id, title, body, user_id FROM posts WHERE id > ? ORDER BY id LIMIT 100",
            &[page.after.into()],
        )
        .map_err(ApiError::unavailable)
    })
    .await?;
    Ok(json(posts))
}

fn post_not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "Post not found")
}

async fn show_post_handler(Path(id): Path<i64>) -> Result<impl IntoResponse, ApiError> {
    let post = blocking(async move { find!(Post, id).map_err(ApiError::unavailable) }).await?;
    Ok(json(post.ok_or_else(post_not_found)?))
}

#[derive(Deserialize)]
struct PostInput {
    title: String,
    body: String,
}

async fn validate_post() -> Result<(), ApiError> {
    if validate! { title: string.min(1).max(200), body: string.min(1).max(16_000) }.is_err() {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid title or body",
        ));
    }
    Ok(())
}

async fn create_post_handler(
    Extension(claims): Extension<Claims>,
    Json(PostInput { title, body }): Json<PostInput>,
) -> Result<impl IntoResponse, ApiError> {
    validate_post().await?;
    let user_id = i64::from(claims.user_id);
    let post = blocking(async move {
        create!(Post, title = title, body = body, user_id = user_id).map_err(ApiError::internal)
    })
    .await?;
    Ok(json(post).status(StatusCode::CREATED))
}

async fn update_post_handler(
    Extension(claims): Extension<Claims>,
    Path(id): Path<i64>,
    Json(PostInput { title, body }): Json<PostInput>,
) -> Result<impl IntoResponse, ApiError> {
    validate_post().await?;
    let post = blocking(async move {
        // The owner predicate and the update run in a single database statement.
        let mut rows = DB::select(
            "UPDATE posts SET title = ?, body = ? WHERE id = ? AND user_id = ? RETURNING id, title, body, user_id",
            &[title.into(), body.into(), id.into(), i64::from(claims.user_id).into()],
        ).map_err(ApiError::internal)?;
        rows.pop().ok_or_else(post_not_found)
    }).await?;
    Ok(json(post))
}

async fn delete_post_handler(
    Extension(claims): Extension<Claims>,
    Path(id): Path<i64>,
) -> Result<impl IntoResponse, ApiError> {
    let affected = blocking(async move {
        DB::delete(
            "DELETE FROM posts WHERE id = ? AND user_id = ?",
            &[id.into(), i64::from(claims.user_id).into()],
        )
        .map_err(ApiError::internal)
    })
    .await?;
    if affected == 0 {
        return Err(post_not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn upload_handler(
    Extension(claims): Extension<Claims>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, ApiError> {
    fn invalid_multipart(error: axum::extract::multipart::MultipartError) -> ApiError {
        ApiError(error.status(), "Invalid multipart upload")
    }

    while let Some(field) = multipart.next_field().await.map_err(invalid_multipart)? {
        if field.name() != Some("file") {
            continue;
        }
        let filename = field.file_name().unwrap_or("upload.bin").to_owned();
        if filename.len() > 255 || filename.chars().any(char::is_control) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid filename"));
        }

        let data = field.bytes().await.map_err(invalid_multipart)?;
        let path = format!("uploads/{}/{}", claims.user_id, rf_logging::Uuid::new_v4());
        let upload = blocking(async move {
            Storage::put(&path, data.to_vec()).map_err(ApiError::internal)?;
            if let Err(error) = DB::insert(
                "INSERT INTO files (path, filename) VALUES (?, ?)",
                &[path.clone().into(), filename.clone().into()],
            ) {
                if let Err(cleanup) = Storage::delete(&path) {
                    error!(
                        category = std::any::type_name_of_val(&cleanup),
                        "Could not clean up an unrecorded upload"
                    );
                }
                return Err(ApiError::internal(error));
            }
            Ok(value!({ "path": path, "filename": filename }))
        })
        .await?;
        return Ok(json(upload).status(StatusCode::CREATED));
    }

    Err(ApiError(
        StatusCode::BAD_REQUEST,
        "Missing multipart file field",
    ))
}

async fn private_file_handler(
    Extension(claims): Extension<Claims>,
    Path(file): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let missing = || ApiError(StatusCode::NOT_FOUND, "File not found");
    let id = rf_logging::Uuid::parse_str(&file).map_err(|_| missing())?;
    let key = format!("uploads/{}/{id}", claims.user_id);
    let bytes = blocking(async move {
        if DB::select("SELECT id FROM files WHERE path = ?", &[key.clone().into()])
            .map_err(ApiError::internal)?
            .is_empty()
        {
            return Err(missing());
        }
        Storage::get(&key).map_err(ApiError::internal)
    })
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    ))
}

fn routes(state: SharedState) -> Router {
    let auth_limit = RateLimitLayer::new(Arc::new(MemoryRateLimiter::new(
        RateLimitConfig::per_minute(120),
    )))
    .fail_closed();
    let auth = Router::new()
        .route("/auth/register", post(register_handler))
        .route("/auth/login", post(login_handler))
        .layer(middleware::from_fn(rf::web::capture_request))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .route_layer(middleware::from_fn(move |req, next| {
            auth_limit.clone().handle(req, next)
        }));

    let writes = Router::new()
        .route("/posts", post(create_post_handler))
        .route("/posts/{id}", put(update_post_handler))
        .route_layer(middleware::from_fn(rf::web::capture_request));
    let protected = Router::new()
        .route("/me", get(me_handler))
        .route("/auth/logout", post(logout_handler))
        .route("/files/{file}", get(private_file_handler))
        .route("/posts/{id}", axum::routing::delete(delete_post_handler))
        .route(
            "/upload",
            post(upload_handler).layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .merge(writes)
        .route_layer(middleware::from_fn(active_session))
        .route_layer(middleware::from_fn(require_auth_with(state.jwt.clone())));

    Router::new()
        .route("/posts", get(list_posts_handler))
        .route("/posts/{id}", get(show_post_handler))
        .merge(auth)
        .merge(protected)
        .with_state(state)
        .layer(middleware::from_fn(rf_metrics::metrics_middleware))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = config::Config::load()?;
    let tls = rf::tls::Https::from_env()?;
    if !config.address.ip().is_loopback() && tls.is_none() {
        anyhow::bail!("Binding outside loopback requires RF_TLS_CERT_FILE and RF_TLS_KEY_FILE");
    }
    let format = if config.production {
        LogFormat::Json
    } else {
        LogFormat::Pretty
    };
    init_logging(LogConfig {
        format,
        ..LogConfig::default()
    })?;
    let jwt = JwtManager::new(&config.jwt_secret)?;
    let postgres = config.database_url.starts_with("postgres://")
        || config.database_url.starts_with("postgresql://");
    DB::connection(&config.database_url)
        .map_err(|_| anyhow::anyhow!("Could not connect to DATABASE_URL"))?;
    let welcome = Welcome::configure(&config)?;
    run_migrations(postgres, welcome)
        .map_err(|error| anyhow::anyhow!("Could not apply reference schema: {error}"))?;

    if let Some(path) = config.storage_root {
        Storage::set_root(path);
    }
    let probe = format!(".write-probe-{}", rf_logging::Uuid::new_v4());
    Storage::put(&probe, Vec::new())
        .and_then(|_| Storage::delete(&probe))
        .map_err(|error| anyhow::anyhow!("Storage is not writable: {error}"))?;

    let hasher = PasswordHasher::bcrypt(12)?;
    let dummy_hash = hasher.hash("unused credential for timing-safe login")?;
    let state = Arc::new(AppState {
        jwt: Arc::new(jwt),
        hasher,
        dummy_hash,
        password_slots: Arc::new(Semaphore::new(4)),
        welcome,
    });

    let listener = tokio::net::TcpListener::bind(config.address).await?;
    let mail_worker = welcome.start(&config.database_url, postgres).await?;
    info!(address = %listener.local_addr()?, postgres, https = tls.is_some(), "RustForge reference API listening");
    let served = Application::from_router(routes(state))
        .merge(health_router(HealthChecker::new().add_check(DatabaseReady)))
        .merge(metrics_router())
        .serve_configured(listener, tls)
        .await;
    if let Some(worker) = mail_worker {
        worker.shutdown().await?;
    }
    served?;
    Ok(())
}
