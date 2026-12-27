//! Repository for managing Personal Access Tokens

use crate::{models, NewToken, PersonalAccessToken, SanctumError};
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::{Duration, OffsetDateTime};

/// Repository for Personal Access Token operations
pub struct TokenRepository<'a> {
    db: &'a DatabaseConnection,
}

/// Token statistics for a tokenable
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenStats {
    pub total: usize,
    pub active: usize,
    pub expired: usize,
    #[serde(default)]
    pub last_used_at: Option<OffsetDateTime>,
}

impl<'a> TokenRepository<'a> {
    pub fn new(db: &'a DatabaseConnection) -> Self {
        Self { db }
    }

    /// Create a new personal access token
    pub async fn create(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
        name: &str,
        abilities: Vec<String>,
        expires_at: Option<OffsetDateTime>,
    ) -> Result<NewToken, SanctumError> {
        self.create_with_device(
            tokenable_type,
            tokenable_id,
            name,
            abilities,
            expires_at,
            None,
            None,
        )
        .await
    }

    /// Create a new personal access token with device information
    pub async fn create_with_device(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
        name: &str,
        abilities: Vec<String>,
        expires_at: Option<OffsetDateTime>,
        user_agent: Option<String>,
        ip_address: Option<String>,
    ) -> Result<NewToken, SanctumError> {
        let plain_token = PersonalAccessToken::generate_token();
        let hashed_token = PersonalAccessToken::hash_token(&plain_token);

        let active_model = models::ActiveModel {
            tokenable_type: Set(tokenable_type.to_string()),
            tokenable_id: Set(tokenable_id),
            name: Set(name.to_string()),
            token: Set(hashed_token.clone()),
            abilities: Set(json!(abilities)),
            expires_at: Set(expires_at),
            user_agent: Set(user_agent),
            last_used_ip: Set(ip_address),
            ..Default::default()
        };

        let model = active_model.insert(self.db).await?;

        Ok(NewToken {
            access_token: plain_token,
            token: PersonalAccessToken::from_model(model),
        })
    }

    /// Find a token by its hashed value
    pub async fn find_by_token(
        &self,
        hashed_token: &str,
    ) -> Result<Option<models::Model>, SanctumError> {
        let token = models::Entity::find()
            .filter(models::Column::Token.eq(hashed_token))
            .one(self.db)
            .await?;

        Ok(token)
    }

    pub(crate) async fn find_id_and_token(
        &self,
        id: i64,
        hashed_token: &str,
    ) -> Result<Option<models::Model>, SanctumError> {
        Ok(models::Entity::find_by_id(id)
            .filter(models::Column::Token.eq(hashed_token))
            .one(self.db)
            .await?)
    }

    pub(crate) async fn touch_active(
        &self,
        token: &PersonalAccessToken,
        cutoff: Option<OffsetDateTime>,
        ip: Option<String>,
    ) -> Result<OffsetDateTime, SanctumError> {
        let now = OffsetDateTime::now_utc();
        let mut update = models::Entity::update_many()
            .filter(models::Column::Id.eq(token.id))
            .filter(models::Column::Token.eq(&token.token))
            .filter(models::Column::TokenableType.eq(&token.tokenable_type))
            .filter(models::Column::TokenableId.eq(token.tokenable_id))
            .filter(
                models::Column::ExpiresAt
                    .is_null()
                    .or(models::Column::ExpiresAt.gt(now)),
            )
            .col_expr(models::Column::LastUsedAt, Expr::value(now));
        if let Some(cutoff) = cutoff {
            update = update.filter(models::Column::CreatedAt.gt(cutoff));
        }
        if let Some(ip) = ip {
            update = update.col_expr(models::Column::LastUsedIp, Expr::value(ip));
        }
        if update.exec(self.db).await?.rows_affected != 1 {
            return Err(SanctumError::InvalidToken);
        }
        Ok(now)
    }

    /// Find all tokens for a tokenable
    pub async fn find_by_tokenable(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
    ) -> Result<Vec<models::Model>, SanctumError> {
        let tokens = models::Entity::find()
            .filter(models::Column::TokenableType.eq(tokenable_type))
            .filter(models::Column::TokenableId.eq(tokenable_id))
            .all(self.db)
            .await?;

        Ok(tokens)
    }

    /// Revoke a token by ID
    pub async fn revoke(&self, token_id: i64) -> Result<(), SanctumError> {
        models::Entity::delete_by_id(token_id).exec(self.db).await?;
        Ok(())
    }

    /// Revoke one token only when it belongs to the named owner.
    pub async fn revoke_for(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
        token_id: i64,
    ) -> Result<(), SanctumError> {
        models::Entity::delete_by_id(token_id)
            .filter(models::Column::TokenableType.eq(tokenable_type))
            .filter(models::Column::TokenableId.eq(tokenable_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Revoke all tokens for a tokenable
    pub async fn revoke_all(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
    ) -> Result<(), SanctumError> {
        models::Entity::delete_many()
            .filter(models::Column::TokenableType.eq(tokenable_type))
            .filter(models::Column::TokenableId.eq(tokenable_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Update last_used_at timestamp
    pub async fn touch(&self, token_id: i64) -> Result<(), SanctumError> {
        let token = models::Entity::find_by_id(token_id)
            .one(self.db)
            .await?
            .ok_or(SanctumError::InvalidToken)?;

        let mut active: models::ActiveModel = token.into();
        active.last_used_at = Set(Some(OffsetDateTime::now_utc()));
        active.update(self.db).await?;

        Ok(())
    }

    /// Update last_used_at timestamp and IP address
    pub async fn touch_with_ip(
        &self,
        token_id: i64,
        ip: Option<String>,
    ) -> Result<(), SanctumError> {
        let token = models::Entity::find_by_id(token_id)
            .one(self.db)
            .await?
            .ok_or(SanctumError::InvalidToken)?;

        let mut active: models::ActiveModel = token.into();
        active.last_used_at = Set(Some(OffsetDateTime::now_utc()));
        active.last_used_ip = Set(ip);
        active.update(self.db).await?;

        Ok(())
    }

    /// Clean up expired tokens
    pub async fn cleanup_expired(&self) -> Result<u64, SanctumError> {
        let result = models::Entity::delete_many()
            .filter(models::Column::ExpiresAt.lt(OffsetDateTime::now_utc()))
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }

    /// Prune expired tokens (alias for cleanup_expired)
    pub async fn prune_expired_tokens(&self) -> Result<u64, SanctumError> {
        self.cleanup_expired().await
    }

    /// Prune tokens after their effective expiry and the configured retention grace.
    /// This includes tokens expired by the router's maximum token age.
    pub async fn prune_expired_with_config(
        &self,
        config: &crate::SanctumConfig,
        grace: Duration,
    ) -> Result<u64, SanctumError> {
        if !config.enable_pruning {
            return Ok(0);
        }
        let cutoff = OffsetDateTime::now_utc()
            .checked_sub(grace)
            .filter(|_| grace >= Duration::ZERO)
            .ok_or(SanctumError::InvalidToken)?;
        let mut expired = models::Column::ExpiresAt.lte(cutoff);
        if let Some(age) = config.default_expiration {
            let by_age = cutoff
                .checked_sub(age)
                .filter(|_| age > Duration::ZERO)
                .ok_or(SanctumError::InvalidToken)?;
            expired = expired.or(models::Column::CreatedAt.lte(by_age));
        }
        Ok(models::Entity::delete_many()
            .filter(expired)
            .exec(self.db)
            .await?
            .rows_affected)
    }

    /// Prune tokens older than specified days
    pub async fn prune_tokens_older_than(&self, days: u32) -> Result<u64, SanctumError> {
        let cutoff = OffsetDateTime::now_utc()
            .checked_sub(Duration::days(i64::from(days)))
            .ok_or(SanctumError::InvalidToken)?;

        let result = models::Entity::delete_many()
            .filter(models::Column::CreatedAt.lt(cutoff))
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }

    /// Prune tokens not used in the last N days
    pub async fn prune_unused_tokens(&self, days: u32) -> Result<u64, SanctumError> {
        let cutoff = OffsetDateTime::now_utc()
            .checked_sub(Duration::days(i64::from(days)))
            .ok_or(SanctumError::InvalidToken)?;

        let result = models::Entity::delete_many()
            .filter(
                models::Column::LastUsedAt
                    .lt(cutoff)
                    .or(models::Column::LastUsedAt
                        .is_null()
                        .and(models::Column::CreatedAt.lt(cutoff))),
            )
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }

    /// Get tokens by IP address (for security audits)
    pub async fn find_by_ip(&self, ip: &str) -> Result<Vec<models::Model>, SanctumError> {
        let tokens = models::Entity::find()
            .filter(models::Column::LastUsedIp.eq(ip))
            .all(self.db)
            .await?;

        Ok(tokens)
    }

    /// Get token statistics for a tokenable
    pub async fn get_token_stats(
        &self,
        tokenable_type: &str,
        tokenable_id: i64,
    ) -> Result<TokenStats, SanctumError> {
        let all_tokens = self.find_by_tokenable(tokenable_type, tokenable_id).await?;

        let total = all_tokens.len();
        let expired = all_tokens.iter().filter(|t| t.is_expired()).count();
        let active = total - expired;

        let last_used = all_tokens.iter().filter_map(|t| t.last_used_at).max();

        Ok(TokenStats {
            total,
            active,
            expired,
            last_used_at: last_used,
        })
    }
}

// Repository requires a live database connection; covered by integration tests.
