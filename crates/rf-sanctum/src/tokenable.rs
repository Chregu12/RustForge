//! Tokenable trait for models that can have tokens

use crate::{repository::TokenRepository, NewToken, PersonalAccessToken, SanctumError};
use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use time::{Duration, OffsetDateTime};

/// Trait for models that can issue personal access tokens
#[async_trait]
pub trait Tokenable: Send + Sync + Sized {
    /// Get the tokenable type name (e.g., "User")
    fn tokenable_type() -> &'static str;

    /// Get the tokenable ID
    fn tokenable_id(&self) -> i64;

    /// Get the current access token (must be set in request context)
    /// This is typically set by the authentication middleware
    fn current_access_token(&self) -> Option<&PersonalAccessToken> {
        None // Default implementation - override if needed
    }

    /// Set the current access token (internal use)
    fn set_current_access_token(&mut self, _token: PersonalAccessToken) {
        // Default implementation does nothing
        // Override if you want to store the token in your model
    }

    /// Create a new personal access token
    async fn create_token(
        &self,
        name: &str,
        abilities: Vec<&str>,
        expires_at: Option<OffsetDateTime>,
        db: &DatabaseConnection,
    ) -> Result<NewToken, SanctumError> {
        let repo = TokenRepository::new(db);
        repo.create(
            Self::tokenable_type(),
            self.tokenable_id(),
            name,
            abilities.iter().map(|s| s.to_string()).collect(),
            expires_at,
        )
        .await
    }

    /// Create a token with device information
    async fn create_token_with_device(
        &self,
        name: &str,
        abilities: Vec<&str>,
        expires_at: Option<OffsetDateTime>,
        user_agent: Option<String>,
        ip_address: Option<String>,
        db: &DatabaseConnection,
    ) -> Result<NewToken, SanctumError> {
        let repo = TokenRepository::new(db);
        repo.create_with_device(
            Self::tokenable_type(),
            self.tokenable_id(),
            name,
            abilities.iter().map(|s| s.to_string()).collect(),
            expires_at,
            user_agent,
            ip_address,
        )
        .await
    }

    /// Create a token with expiration in hours
    async fn create_token_with_expiry(
        &self,
        name: &str,
        abilities: Vec<&str>,
        hours: i64,
        db: &DatabaseConnection,
    ) -> Result<NewToken, SanctumError> {
        let expires_at = hours
            .checked_mul(3600)
            .and_then(|seconds| OffsetDateTime::now_utc().checked_add(Duration::seconds(seconds)))
            .ok_or(SanctumError::InvalidToken)?;
        self.create_token(name, abilities, Some(expires_at), db)
            .await
    }

    /// Get all tokens for this model
    async fn tokens(
        &self,
        db: &DatabaseConnection,
    ) -> Result<Vec<PersonalAccessToken>, SanctumError> {
        let repo = TokenRepository::new(db);
        let models = repo
            .find_by_tokenable(Self::tokenable_type(), self.tokenable_id())
            .await?;

        Ok(models
            .into_iter()
            .map(PersonalAccessToken::from_model)
            .collect())
    }

    /// Revoke all tokens
    async fn revoke_all_tokens(&self, db: &DatabaseConnection) -> Result<(), SanctumError> {
        let repo = TokenRepository::new(db);
        repo.revoke_all(Self::tokenable_type(), self.tokenable_id())
            .await
    }

    /// Revoke a specific token belonging to this account
    async fn revoke_token(
        &self,
        token_id: i64,
        db: &DatabaseConnection,
    ) -> Result<(), SanctumError> {
        let repo = TokenRepository::new(db);
        repo.revoke_for(Self::tokenable_type(), self.tokenable_id(), token_id)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestUser {
        id: i64,
    }

    #[async_trait]
    impl Tokenable for TestUser {
        fn tokenable_type() -> &'static str {
            "User"
        }

        fn tokenable_id(&self) -> i64 {
            self.id
        }
    }

    #[tokio::test]
    async fn test_tokenable_type() {
        assert_eq!(TestUser::tokenable_type(), "User");
    }
}
