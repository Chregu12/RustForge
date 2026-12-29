//! # rf-web: Web Layer for RustForge Framework
//!
//! This crate provides the web layer with Axum integration:
//! - RFC 7807 HTTP error responses
//! - Production-ready middleware stack
//! - Request context extraction
//! - Router builder for ergonomic setup
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_web::RouterBuilder;
//! use rf_core::{AppError, AppResult, RequestContext};
//! use axum::{extract::Path, Extension, Json, routing::get};
//!
//! #[derive(serde::Serialize)]
//! struct User {
//!     id: i32,
//!     name: String,
//! }
//!
//! async fn get_user(
//!     Extension(ctx): Extension<RequestContext>,
//!     Path(id): Path<i32>,
//! ) -> AppResult<Json<User>> {
//!     tracing::info!(trace_id = %ctx.trace_id(), "Fetching user {}", id);
//!
//!     Ok(Json(User {
//!         id,
//!         name: "John Doe".to_string(),
//!     }))
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let app = RouterBuilder::new()
//!         .route("/users/:id", get(get_user))
//!         .build();
//!
//!     let listener = tokio::net::TcpListener::bind("0.0.0.0:3000")
//!         .await
//!         .unwrap();
//!     axum::serve(listener, app).await.unwrap();
//! }
//! ```

pub mod csrf;
pub mod extractors;
pub mod method_override;
pub mod middleware;
pub mod response;
pub mod router;
pub mod session;
pub mod session_facade;
pub mod versioning;

// Re-exports for convenience
pub use csrf::{
    csrf_field, csrf_meta, csrf_token, current_csrf_token, CsrfConfig, CsrfLayer, CsrfMiddleware,
    CsrfOriginPolicy, CsrfToken, CsrfTokenStore, InvalidCsrfOrigin,
};
pub use method_override::{method_field, MethodOverride, OriginalMethod};
pub use middleware::{
    compression_layer, cors_layer, default_security_headers_layer, security_headers_layer,
    streaming_compression_layer, timeout_layer, tracing_layer, CorsConfig, HstsConfig,
    SecurityHeadersConfig, SecurityHeadersLayer, SecurityHeadersService,
};
pub use router::RouterBuilder;
pub use session::{SameSite, Session, SessionConfig, SessionDriver, SessionMiddleware};
#[cfg(feature = "session-postgres")]
pub use session_facade::PostgresSessionBlocking;
pub use session_facade::{in_session_scope, session_scope, session_scope_with, SessionFacade};
pub use versioning::{ApiVersion, VersionedRouter};
