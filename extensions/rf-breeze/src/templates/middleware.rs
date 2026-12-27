//! Middleware generated for browser sessions.

pub const AUTH_MIDDLEWARE: &str = "pub use rf_auth_scaffolding::RequireAuth;\n";

/// Wrap with OptionalAuth::with_state to resolve browser identity first.
pub const GUEST_MIDDLEWARE: &str = r#"use axum::{extract::Request, middleware::Next, response::{IntoResponse, Redirect, Response}};
use rf_auth_scaffolding::AuthenticatedUser;

pub async fn guest_middleware(request: Request, next: Next) -> Response {
    if request.extensions().get::<AuthenticatedUser>().is_some() {
        Redirect::to("/dashboard").into_response()
    } else {
        next.run(request).await
    }
}
"#;

/// Install inside RequireAuth.
pub const VERIFIED_MIDDLEWARE: &str = r#"use axum::{extract::Request, http::StatusCode, middleware::Next, response::{IntoResponse, Response}};
use rf_auth_scaffolding::AuthenticatedUser;

pub async fn verified_middleware(request: Request, next: Next) -> Response {
    match request.extensions().get::<AuthenticatedUser>() {
        Some(user) if user.email_verified => next.run(request).await,
        Some(_) => (StatusCode::FORBIDDEN, "Verify your email to continue").into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}
"#;

/// Bind an application-owned role policy inside RequireAuth.
pub const ROLE_MIDDLEWARE: &str = r#"use axum::{extract::{Request, State}, http::StatusCode, middleware::Next, response::{IntoResponse, Response}};
use rf_auth_scaffolding::AuthenticatedUser;
use std::sync::Arc;

pub type RolePolicy = Arc<dyn Fn(&AuthenticatedUser) -> bool + Send + Sync>;

pub async fn require_role(State(policy): State<RolePolicy>, request: Request, next: Next) -> Response {
    match request.extensions().get::<AuthenticatedUser>() {
        Some(user) if policy(user) => next.run(request).await,
        Some(_) => StatusCode::FORBIDDEN.into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}
"#;
