//! Route templates backed by the persistent browser auth service.

/// Basic authentication.
pub const AUTH_ROUTES: &str = concat!(
    "const PASSWORD_RESET: bool = false;\npub(super) const EMAIL_VERIFICATION: bool = false;\n",
    include_str!("starter/auth_routes.rs.in")
);
/// Authentication with password recovery.
pub const AUTH_ROUTES_WITH_PASSWORD_RESET: &str = concat!(
    "const PASSWORD_RESET: bool = true;\npub(super) const EMAIL_VERIFICATION: bool = false;\n",
    include_str!("starter/auth_routes.rs.in")
);
/// Authentication with email verification.
pub const AUTH_ROUTES_WITH_EMAIL_VERIFICATION: &str = concat!(
    "const PASSWORD_RESET: bool = false;\npub(super) const EMAIL_VERIFICATION: bool = true;\n",
    include_str!("starter/auth_routes.rs.in")
);
/// Authentication with both optional flows.
pub const AUTH_ROUTES_FULL: &str = concat!(
    "const PASSWORD_RESET: bool = true;\npub(super) const EMAIL_VERIFICATION: bool = true;\n",
    include_str!("starter/auth_routes.rs.in")
);

/// JSON profile using the same browser session.
pub const API_AUTH_ROUTES: &str = r#"use axum::{http::StatusCode, middleware, routing::get, Extension, Json, Router};
use rf_auth_scaffolding::{handlers::AuthState, AuthenticatedUser, RequireAuth};
use std::sync::Arc;

pub fn api_auth_routes(state: Arc<AuthState>) -> Router {
    Router::new()
        .route("/api/user", get(profile))
        .route_layer(middleware::from_fn_with_state(state, RequireAuth::with_state))
        .layer(middleware::map_response(crate::controllers::dashboard::private_response))
}

async fn profile(Extension(user): Extension<AuthenticatedUser>) -> Result<Json<AuthenticatedUser>, StatusCode> {
    if super::auth::EMAIL_VERIFICATION && !user.email_verified {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Json(user))
}
"#;
