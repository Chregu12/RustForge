//! Resolve the authenticated account from the browser session for each request.
//! Install with `axum::middleware::from_fn_with_state` and `RequireAuth::with_state`,
//! or use the layer entry point under an `Extension<Arc<AuthState>>`.
use crate::auth::AuthError;
use crate::handlers::{password_is_confirmed, principal, AuthState};
use crate::AuthenticatedUser;
use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

async fn authorize(
    state: &AuthState,
    mut request: Request,
    next: Next,
    required: bool,
) -> Response {
    request.extensions_mut().remove::<AuthenticatedUser>();
    match principal(state, request.headers()).await {
        Ok(Some(user)) => {
            request.extensions_mut().insert(user);
        }
        Ok(None) if required => return AuthError::SessionNotFound.into_response(),
        Ok(None) => {}
        Err(error) => return error.into_response(),
    }
    next.run(request).await
}

async fn from_extension(request: Request, next: Next, required: bool) -> Response {
    let Some(state) = request.extensions().get::<Arc<AuthState>>().cloned() else {
        return AuthError::InvalidConfiguration.into_response();
    };
    authorize(&state, request, next, required).await
}

/// Deny anonymous requests and fail closed on backend errors.
pub struct RequireAuth;

impl RequireAuth {
    pub async fn layer(request: Request, next: Next) -> Response {
        from_extension(request, next, true).await
    }

    pub async fn with_state(
        State(state): State<Arc<AuthState>>,
        request: Request,
        next: Next,
    ) -> Response {
        authorize(&state, request, next, true).await
    }
}

/// Add a verified principal when a session exists. Backend errors remain errors.
pub struct OptionalAuth;

impl OptionalAuth {
    pub async fn layer(request: Request, next: Next) -> Response {
        from_extension(request, next, false).await
    }

    pub async fn with_state(
        State(state): State<Arc<AuthState>>,
        request: Request,
        next: Next,
    ) -> Response {
        authorize(&state, request, next, false).await
    }
}

/// Require a current password confirmation on this session for sensitive routes.
pub struct RequireConfirmedPassword;

impl RequireConfirmedPassword {
    pub async fn with_state(
        State(state): State<Arc<AuthState>>,
        mut request: Request,
        next: Next,
    ) -> Response {
        request.extensions_mut().remove::<AuthenticatedUser>();
        let user = match principal(&state, request.headers()).await {
            Ok(Some(user)) => user,
            Ok(None) => return AuthError::SessionNotFound.into_response(),
            Err(error) => return error.into_response(),
        };
        match password_is_confirmed(&state, request.headers(), &user).await {
            Ok(true) => {
                request.extensions_mut().insert(user);
                next.run(request).await
            }
            Ok(false) => (StatusCode::LOCKED, "Password confirmation required").into_response(),
            Err(error) => error.into_response(),
        }
    }
}
