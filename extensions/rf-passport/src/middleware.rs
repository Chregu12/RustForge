//! Passport middleware and extractors for Axum

use crate::{errors::PassportError, token::TokenRepository};
use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    RequestPartsExt,
};
use axum_extra::{
    headers::{authorization::Bearer, Authorization},
    TypedHeader,
};
use sea_orm::DatabaseConnection;
use std::sync::Arc;

/// Extension for database connection
#[derive(Clone)]
pub struct DatabaseExtension(pub Arc<DatabaseConnection>);

/// Passport authentication extractor
///
/// Usage:
/// ```rust,ignore
/// async fn handler(PassportAuth(user_id, token): PassportAuth) -> impl IntoResponse {
///     // user_id: Option<i64> - User ID if present, None for client credentials
///     // token: OAuthAccessToken - The validated access token
/// }
/// ```
pub struct PassportAuth(pub Option<i64>, pub crate::token::OAuthAccessToken);

impl<S> FromRequestParts<S> for PassportAuth
where
    S: Send + Sync,
{
    type Rejection = PassportAuthError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Extract bearer token from Authorization header
        let TypedHeader(Authorization(bearer)) = parts
            .extract::<TypedHeader<Authorization<Bearer>>>()
            .await
            .map_err(|_| PassportAuthError::MissingToken)?;

        if parts.headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
            return Err(PassportAuthError::InvalidToken);
        }
        let token_id = bearer.token();

        // Get database connection from extensions
        let db = parts
            .extensions
            .get::<DatabaseExtension>()
            .ok_or(PassportAuthError::MissingDatabase)?;

        // Validate token
        let token_repo = TokenRepository::new(&db.0);
        let token =
            token_repo
                .find_valid_access_token(token_id)
                .await
                .map_err(|error| match error {
                    PassportError::DatabaseError(_) => PassportAuthError::MissingDatabase,
                    _ => PassportAuthError::InvalidToken,
                })?;

        Ok(PassportAuth(token.user_id, token))
    }
}

/// A bearer credential issued for a machine client, with no user identity.
pub struct PassportClientAuth(pub crate::token::OAuthAccessToken);

impl<S: Send + Sync> FromRequestParts<S> for PassportClientAuth {
    type Rejection = PassportAuthError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let PassportAuth(user, token) = PassportAuth::from_request_parts(parts, state).await?;
        if user.is_some() {
            return Err(PassportAuthError::InvalidToken);
        }
        Ok(Self(token))
    }
}

/// A bearer credential issued for a user. Machine credentials cannot extract this type.
pub struct PassportUserAuth(pub i64, pub crate::token::OAuthAccessToken);

impl<S: Send + Sync> FromRequestParts<S> for PassportUserAuth {
    type Rejection = PassportAuthError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let PassportAuth(user, token) = PassportAuth::from_request_parts(parts, state).await?;
        Ok(Self(user.ok_or(PassportAuthError::InvalidToken)?, token))
    }
}

/// Passport authentication with scope checking
///
/// Usage:
/// ```rust,ignore
/// async fn handler(
///     PassportAuthWithScopes(user_id, token): PassportAuthWithScopes<["read:posts"]>
/// ) -> impl IntoResponse {
///     // Token must have "read:posts" scope
/// }
/// ```
pub struct PassportAuthWithScopes<const N: usize>(
    pub Option<i64>,
    pub crate::token::OAuthAccessToken,
);

impl<const N: usize> PassportAuthWithScopes<N> {
    /// Create with required scopes (not directly usable as extractor)
    pub fn new(user_id: Option<i64>, token: crate::token::OAuthAccessToken) -> Self {
        Self(user_id, token)
    }
}

/// Passport authentication errors
#[derive(Debug)]
pub enum PassportAuthError {
    MissingToken,
    InvalidToken,
    MissingDatabase,
    InsufficientScopes,
}

impl IntoResponse for PassportAuthError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::MissingToken => (StatusCode::UNAUTHORIZED, "Missing authorization token"),
            Self::InvalidToken => (StatusCode::UNAUTHORIZED, "Invalid or expired token"),
            Self::MissingDatabase => (StatusCode::INTERNAL_SERVER_ERROR, "Database not configured"),
            Self::InsufficientScopes => (StatusCode::FORBIDDEN, "Insufficient token scopes"),
        };

        let mut response = (status, crate::oauth::no_store(), message).into_response();
        let challenge = match self {
            Self::MissingToken => Some("Bearer"),
            Self::InvalidToken => Some(r#"Bearer error="invalid_token""#),
            _ => None,
        };
        if let Some(challenge) = challenge {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(challenge),
            );
        }
        response
    }
}

/// Middleware to check token scopes
pub async fn check_scopes(
    token: &crate::token::OAuthAccessToken,
    required_scopes: &[&str],
) -> Result<(), PassportError> {
    if !token.has_all_scopes(required_scopes) {
        return Err(PassportError::InvalidScope(
            "Token does not have required scopes".to_string(),
        ));
    }
    Ok(())
}

/// Middleware to check if token has any of the scopes
pub async fn check_any_scope(
    token: &crate::token::OAuthAccessToken,
    scopes: &[&str],
) -> Result<(), PassportError> {
    if !token.has_any_scope(scopes) {
        return Err(PassportError::InvalidScope(
            "Token does not have any of the required scopes".to_string(),
        ));
    }
    Ok(())
}

// Middleware requires a live token repository; covered by integration tests.
