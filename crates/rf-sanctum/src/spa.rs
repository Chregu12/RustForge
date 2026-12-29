//! SPA (Single Page Application) authentication support
//!
//! Provides CSRF-protected cookie authentication for SPAs.
//!
//! Enable `spa-session` and use `SpaSession` for server-backed authentication.

use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use axum_extra::extract::cookie::{Cookie, SameSite};
use rand::Rng;

#[cfg(feature = "spa-session")]
mod session;
#[cfg(feature = "spa-session")]
pub(crate) use session::VerifiedSessionIdentity;
#[cfg(feature = "spa-session")]
pub use session::{session_csrf_cookie, InvalidSpaOrigin, SpaSession, SpaSessionUnavailable};

/// Generate CSRF token for SPA authentication
pub fn generate_csrf_token() -> String {
    use rand::distributions::Alphanumeric;
    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect()
}

/// Legacy double-submit cookie helper.
///
/// Use `session_csrf_cookie` for a token bound to the server-side SPA session.
///
/// Laravel equivalent: `/sanctum/csrf-cookie`
///
/// # Example
///
/// ```
/// use axum::{routing::get, Router};
/// use rf_sanctum::spa::sanctum_csrf_cookie;
///
/// let app: Router = Router::new()
///     .route("/sanctum/csrf-cookie", get(sanctum_csrf_cookie));
/// ```
pub async fn sanctum_csrf_cookie() -> impl IntoResponse {
    let token = generate_csrf_token();

    // Create XSRF-TOKEN cookie (readable by JavaScript)
    let cookie = Cookie::build(("XSRF-TOKEN", token.clone()))
        .path("/")
        .http_only(false) // Must be readable by JavaScript
        .same_site(SameSite::Lax)
        .secure(true) // Should be true in production
        .to_string();

    (StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)])
}

/// Legacy double-submit CSRF check. The session-backed SPA middleware supplies
/// its own CSRF check against the server-side session.
pub async fn verify_csrf_token(
    cookies: axum_extra::extract::CookieJar,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, StatusCode> {
    // Get CSRF token from cookie
    let cookie_token = cookies
        .get("XSRF-TOKEN")
        .map(|c| c.value())
        .ok_or(StatusCode::FORBIDDEN)?;

    // Get CSRF token from header
    let header_token = headers
        .get("X-XSRF-TOKEN")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;

    // Verify tokens match (constant-time comparison to prevent timing attacks)
    let cookie_bytes = cookie_token.as_bytes();
    let header_bytes = header_token.as_bytes();
    let tokens_match = if cookie_bytes.len() != header_bytes.len() {
        false
    } else {
        let mut result = 0u8;
        for (a, b) in cookie_bytes.iter().zip(header_bytes.iter()) {
            result |= a ^ b;
        }
        result == 0
    };
    if !tokens_match {
        return Err(StatusCode::FORBIDDEN);
    }

    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_csrf_token() {
        let token = generate_csrf_token();
        assert_eq!(token.len(), 40);
    }

    #[tokio::test]
    async fn test_sanctum_csrf_cookie() {
        let response = sanctum_csrf_cookie().await.into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}
