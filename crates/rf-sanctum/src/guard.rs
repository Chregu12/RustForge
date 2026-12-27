//! Sanctum Guard for authentication
//!
//! Provides a unified interface for both API token authentication
//! and SPA cookie-based authentication.

use crate::{
    config::SanctumConfig, repository::TokenRepository, transient::TransientTokenStore,
    LoadFromToken, PersonalAccessToken, SanctumError,
};
use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{header, request::Parts},
};
use sea_orm::DatabaseConnection;
use std::sync::Arc;

/// Sanctum Guard for authenticating requests
///
/// Supports both:
/// - API Token authentication (Bearer tokens)
/// - SPA cookie authentication with the `spa-session` feature and [`crate::spa`] middleware
///
/// # Example
///
/// ```no_run
/// use rf_sanctum::{LoadFromToken, SanctumGuard};
///
/// async fn session_origin<T: LoadFromToken>(guard: SanctumGuard<T>) -> &'static str {
///     if guard.is_cookie_auth() { "browser" } else { "bearer" }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct SanctumGuard<T> {
    /// The authenticated user
    pub user: T,
    /// The access token (if using API token auth)
    pub token: Option<PersonalAccessToken>,
    /// Authentication method used
    pub auth_method: AuthMethod,
}

/// Authentication method used
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethod {
    /// Bearer token authentication
    Token,
    /// SPA cookie/session authentication
    Cookie,
}

impl<T> SanctumGuard<T> {
    /// Check if the guard has a specific ability
    pub fn can(&self, ability: &str) -> bool {
        match &self.token {
            Some(token) => token.can(ability),
            None => false, // SPA auth has no token abilities
        }
    }

    /// Check if the guard has any of the abilities
    pub fn can_any(&self, abilities: &[&str]) -> bool {
        match &self.token {
            Some(token) => token.can_any(abilities),
            None => false,
        }
    }

    /// Check if the guard has all abilities
    pub fn can_all(&self, abilities: &[&str]) -> bool {
        match &self.token {
            Some(token) => token.can_all(abilities),
            None => false,
        }
    }

    /// Get the current access token (if using token auth)
    pub fn current_access_token(&self) -> Option<&PersonalAccessToken> {
        self.token.as_ref()
    }

    /// Check if authenticated via token
    pub fn is_token_auth(&self) -> bool {
        self.auth_method == AuthMethod::Token
    }

    /// Check if authenticated via cookie/session
    pub fn is_cookie_auth(&self) -> bool {
        self.auth_method == AuthMethod::Cookie
    }
}

impl<T, S> FromRequestParts<S> for SanctumGuard<T>
where
    T: LoadFromToken + 'static,
    S: Send + Sync,
{
    type Rejection = SanctumError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(bearer) = extract_bearer_token(parts)? {
            let (user, token) = authenticate_bearer(bearer, parts).await?;
            return Ok(SanctumGuard {
                user,
                token: Some(token),
                auth_method: AuthMethod::Token,
            });
        }

        #[cfg(feature = "spa-session")]
        if let (Some(db), Some(identity)) = (
            database(parts),
            parts
                .extensions
                .get::<crate::spa::VerifiedSessionIdentity>(),
        ) {
            let user = T::load_from_token(identity.account_id(), &db).await?;
            return Ok(SanctumGuard {
                user,
                token: None,
                auth_method: AuthMethod::Cookie,
            });
        }

        Err(SanctumError::Unauthenticated)
    }
}

fn database(parts: &Parts) -> Option<DatabaseConnection> {
    parts
        .extensions
        .get::<Arc<DatabaseConnection>>()
        .map(|db| db.as_ref().clone())
        .or_else(|| parts.extensions.get::<DatabaseConnection>().cloned())
}

/// An invalid Authorization header cannot fall back to a cookie.
pub(crate) fn extract_bearer_token(parts: &Parts) -> Result<Option<String>, SanctumError> {
    let mut values = parts.headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let (scheme, credentials) = value
        .to_str()
        .ok()
        .and_then(|value| value.split_once(' '))
        .ok_or(SanctumError::InvalidToken)?;
    if values.next().is_some()
        || !scheme.eq_ignore_ascii_case("Bearer")
        || credentials.is_empty()
        || credentials.len() > 4096
        || credentials
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte == b',')
    {
        return Err(SanctumError::InvalidToken);
    }
    Ok(Some(credentials.to_owned()))
}

pub(crate) async fn authenticate_bearer<T: LoadFromToken>(
    bearer: String,
    parts: &mut Parts,
) -> Result<(T, PersonalAccessToken), SanctumError> {
    let config = parts
        .extensions
        .get::<SanctumConfig>()
        .cloned()
        .unwrap_or_default();
    let (id, secret) = match bearer.split_once('|') {
        Some((id, secret)) if !secret.is_empty() && !secret.contains('|') => {
            let id = id
                .parse::<i64>()
                .ok()
                .filter(|&id| id > 0)
                .ok_or(SanctumError::InvalidToken)?;
            (Some(id), secret)
        }
        Some(_) => return Err(SanctumError::InvalidToken),
        None => (None, bearer.as_str()),
    };
    let hash = PersonalAccessToken::hash_token(config.strip_prefix(secret));
    let cutoff = config
        .default_expiration
        .map(|age| {
            if age <= chrono::Duration::zero() {
                return Err(SanctumError::TokenExpired);
            }
            chrono::Utc::now()
                .checked_sub_signed(age)
                .ok_or(SanctumError::TokenExpired)
        })
        .transpose()?;

    let (user, token) = if let Some(db) = database(parts) {
        let repo = TokenRepository::new(&db);
        let model = match id {
            Some(id) => repo.find_id_and_token(id, &hash).await?,
            None => repo.find_by_token(&hash).await?,
        }
        .ok_or(SanctumError::InvalidToken)?;
        let mut token = PersonalAccessToken::from_model(model);
        validate_scope::<T>(&token, cutoff)?;
        let user = T::load_from_token(token.tokenable_id, &db).await?;
        let ip = config
            .track_devices
            .then(|| extract_client_ip(parts))
            .flatten();
        let used_at = repo.touch_active(&token, cutoff, ip.clone()).await?;
        token.last_used_at = Some(used_at);
        if ip.is_some() {
            token.last_used_ip = ip;
        }
        (user, token)
    } else {
        if !config.allow_transient_tokens || id.is_some() {
            return Err(SanctumError::Unauthenticated);
        }
        let store = parts
            .extensions
            .get::<TransientTokenStore>()
            .cloned()
            .ok_or(SanctumError::Unauthenticated)?;
        let token = store.find(&hash)?.ok_or(SanctumError::InvalidToken)?;
        validate_scope::<T>(&token, cutoff)?;
        let user = T::load_from_transient_token(&token).await?;
        store.touch(&hash)?;
        (user, token)
    };
    parts.extensions.insert(token.clone());
    Ok((user, token))
}

fn validate_scope<T: LoadFromToken>(
    token: &PersonalAccessToken,
    cutoff: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), SanctumError> {
    if token.tokenable_type != T::expected_tokenable_type() {
        return Err(SanctumError::InvalidToken);
    }
    if token.is_expired() || cutoff.is_some_and(|cutoff| token.created_at <= cutoff) {
        return Err(SanctumError::TokenExpired);
    }
    Ok(())
}

fn extract_client_ip(parts: &Parts) -> Option<String> {
    parts
        .extensions
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ConnectInfo(addr)| addr)
        .or_else(|| parts.extensions.get::<std::net::SocketAddr>())
        .map(|address| address.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::SanctumConfig,
        transient::{TransientTokenBuilder, TransientTokenStore},
    };
    use axum::http::Request;

    #[test]
    fn test_auth_method() {
        assert_eq!(AuthMethod::Token, AuthMethod::Token);
        assert_ne!(AuthMethod::Token, AuthMethod::Cookie);
    }

    #[test]
    fn test_extract_bearer_token() {
        let req = Request::builder()
            .uri("/")
            .header("Authorization", "Bearer test_token_123")
            .body(())
            .unwrap();

        let (parts, _) = req.into_parts();

        let token = extract_bearer_token(&parts).unwrap();
        assert_eq!(token, Some("test_token_123".to_string()));
    }

    #[test]
    fn test_extract_bearer_token_missing() {
        let req = Request::builder().uri("/").body(()).unwrap();

        let (parts, _) = req.into_parts();

        let token = extract_bearer_token(&parts).unwrap();
        assert_eq!(token, None);
    }

    // -----------------------------------------------------------------------
    // Minimal user type for transient guard tests
    // -----------------------------------------------------------------------
    struct GuardTestUser {
        pub id: i64,
    }

    #[async_trait::async_trait]
    impl LoadFromToken for GuardTestUser {
        async fn load_from_token(
            tokenable_id: i64,
            _db: &sea_orm::DatabaseConnection,
        ) -> Result<Self, SanctumError> {
            Ok(GuardTestUser { id: tokenable_id })
        }

        async fn load_from_transient_token(
            token: &PersonalAccessToken,
        ) -> Result<Self, SanctumError> {
            Ok(GuardTestUser {
                id: token.tokenable_id,
            })
        }
    }

    // -----------------------------------------------------------------------
    // SanctumGuard: valid transient token, no DatabaseConnection → success
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_guard_transient_valid_token_no_db() {
        let store = TransientTokenStore::new();
        let (plain_token, token_data) = TransientTokenBuilder::new("User", 99, "guard-key")
            .with_abilities(vec!["*".to_string()])
            .build();
        store.store(token_data).unwrap();

        let req = Request::builder()
            .uri("/")
            .header("Authorization", format!("Bearer {}", plain_token))
            .body(())
            .unwrap();

        let (mut parts, _) = req.into_parts();
        parts.extensions.insert(store.clone());
        parts.extensions.insert(SanctumConfig::default());

        let result = SanctumGuard::<GuardTestUser>::from_request_parts(&mut parts, &()).await;
        assert!(
            result.is_ok(),
            "valid transient bearer must succeed: {:?}",
            result.err()
        );
        let guard = result.unwrap();
        assert_eq!(guard.user.id, 99);
        assert_eq!(guard.auth_method, AuthMethod::Token);
        assert!(guard.token.is_some());
    }

    // -----------------------------------------------------------------------
    // SanctumGuard: invalid bearer, no DB → InvalidToken
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_guard_transient_invalid_token_no_db() {
        let store = TransientTokenStore::new();

        let req = Request::builder()
            .uri("/")
            .header("Authorization", "Bearer totally_wrong")
            .body(())
            .unwrap();

        let (mut parts, _) = req.into_parts();
        parts.extensions.insert(store.clone());
        parts.extensions.insert(SanctumConfig::default());

        let result = SanctumGuard::<GuardTestUser>::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(
            matches!(err, SanctumError::InvalidToken),
            "unknown bearer must yield InvalidToken, got: {:?}",
            err
        );
    }
}
