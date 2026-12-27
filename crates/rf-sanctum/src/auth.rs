//! Sanctum authentication extractor for Axum

use crate::{
    guard::{authenticate_bearer, extract_bearer_token},
    PersonalAccessToken, SanctumError,
};
use async_trait::async_trait;
use axum::extract::FromRequestParts;
use sea_orm::DatabaseConnection;

/// Extractor for Sanctum-authenticated users
///
/// # Example
///
/// ```no_run
/// use rf_sanctum::{LoadFromToken, SanctumAuth};
///
/// async fn token_name<T: LoadFromToken>(SanctumAuth(_user, token): SanctumAuth<T>) -> String {
///     token.name
/// }
/// ```
#[derive(Debug)]
pub struct SanctumAuth<T>(pub T, pub PersonalAccessToken);

/// Trait for loading a user from a token
#[async_trait]
pub trait LoadFromToken: Send + Sync + Sized {
    /// The stored owner type accepted by this loader. Match the value used by
    /// the application's token issuer when it differs from the default "User".
    fn expected_tokenable_type() -> &'static str {
        "User"
    }

    /// Load user by tokenable_id from the database (persistent path).
    async fn load_from_token(
        tokenable_id: i64,
        db: &DatabaseConnection,
    ) -> Result<Self, SanctumError>;

    /// Load user from a transient (in-memory) token without database access.
    ///
    /// Override this to support DB-free deployments, tests, or any scenario where
    /// [`crate::SanctumConfig::allow_transient_tokens`] is `true` and a [`crate::TransientTokenStore`]
    /// is present in request extensions instead of a [`DatabaseConnection`].
    ///
    /// The default implementation returns [`SanctumError::DatabaseNotConfigured`], which
    /// causes the extractor to fall through to `Unauthenticated` — i.e., transient auth
    /// is an opt-in: implement this method to enable it for your user type.
    async fn load_from_transient_token(_token: &PersonalAccessToken) -> Result<Self, SanctumError> {
        Err(SanctumError::DatabaseNotConfigured)
    }
}

impl<T, S> FromRequestParts<S> for SanctumAuth<T>
where
    T: LoadFromToken + 'static,
    S: Send + Sync,
{
    type Rejection = SanctumError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let bearer = extract_bearer_token(parts)?.ok_or(SanctumError::MissingToken)?;
        let (user, token) = authenticate_bearer(bearer, parts).await?;
        Ok(SanctumAuth(user, token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::SanctumConfig,
        transient::{TransientTokenBuilder, TransientTokenStore},
    };
    use axum::http::Request;

    /// Minimal in-test user type used to drive the transient auth path.
    struct TestUser {
        pub id: i64,
    }

    #[async_trait::async_trait]
    impl LoadFromToken for TestUser {
        async fn load_from_token(
            tokenable_id: i64,
            _db: &sea_orm::DatabaseConnection,
        ) -> Result<Self, SanctumError> {
            Ok(TestUser { id: tokenable_id })
        }

        /// DB-free override: construct the user from the token's tokenable_id.
        async fn load_from_transient_token(
            token: &PersonalAccessToken,
        ) -> Result<Self, SanctumError> {
            Ok(TestUser {
                id: token.tokenable_id,
            })
        }
    }

    // -----------------------------------------------------------------------
    // Transient auth: valid token, no DatabaseConnection → 200-equivalent
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_transient_auth_valid_token_no_db() {
        let store = TransientTokenStore::new();
        let (plain_token, token_data) = TransientTokenBuilder::new("User", 42, "api-key")
            .with_abilities(vec!["read:*".to_string()])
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

        let result = SanctumAuth::<TestUser>::from_request_parts(&mut parts, &()).await;
        assert!(
            result.is_ok(),
            "valid transient token must succeed: {:?}",
            result.err()
        );
        let auth = result.unwrap();
        assert_eq!(
            auth.0.id, 42,
            "loaded user id must match token's tokenable_id"
        );
    }

    // -----------------------------------------------------------------------
    // Transient auth: invalid / unknown bearer → InvalidToken
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_transient_auth_invalid_token_no_db() {
        let store = TransientTokenStore::new(); // empty — no tokens registered

        let req = Request::builder()
            .uri("/")
            .header("Authorization", "Bearer not_a_real_token_xyz")
            .body(())
            .unwrap();

        let (mut parts, _) = req.into_parts();
        parts.extensions.insert(store.clone());
        parts.extensions.insert(SanctumConfig::default());

        let result = SanctumAuth::<TestUser>::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(
            matches!(err, SanctumError::InvalidToken),
            "unknown bearer token must yield InvalidToken, got: {:?}",
            err
        );
    }

    // -----------------------------------------------------------------------
    // Transient auth: missing Authorization header → MissingToken
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_transient_auth_missing_header_no_db() {
        let store = TransientTokenStore::new();

        let req = Request::builder().uri("/").body(()).unwrap();

        let (mut parts, _) = req.into_parts();
        parts.extensions.insert(store.clone());
        parts.extensions.insert(SanctumConfig::default());

        let result = SanctumAuth::<TestUser>::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(
            matches!(err, SanctumError::MissingToken),
            "absent Authorization header must yield MissingToken, got: {:?}",
            err
        );
    }

    // -----------------------------------------------------------------------
    // Transient auth: expired token → TokenExpired
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_transient_auth_expired_token_no_db() {
        use time::{Duration, OffsetDateTime};

        let store = TransientTokenStore::new();
        let (plain_token, token_data) = TransientTokenBuilder::new("User", 1, "old-key")
            .with_expiration(OffsetDateTime::now_utc() - Duration::hours(1))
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

        let result = SanctumAuth::<TestUser>::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(
            matches!(err, SanctumError::TokenExpired),
            "expired transient token must yield TokenExpired, got: {:?}",
            err
        );
    }

    // -----------------------------------------------------------------------
    // No transient store and no DB → Unauthenticated
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_no_db_no_transient_store_yields_unauthenticated() {
        let req = Request::builder()
            .uri("/")
            .header("Authorization", "Bearer some_token")
            .body(())
            .unwrap();

        let (mut parts, _) = req.into_parts();
        // Neither DatabaseConnection nor TransientTokenStore in extensions

        let result = SanctumAuth::<TestUser>::from_request_parts(&mut parts, &()).await;
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert!(
            matches!(err, SanctumError::Unauthenticated),
            "no auth backend must yield Unauthenticated, got: {:?}",
            err
        );
    }
}
