//! Repository for OAuth Token operations

use super::access_token::{self, Entity as OAuthAccessToken};
use super::refresh_token::{self, Entity as OAuthRefreshToken};
use crate::client::ClientRepository;
use crate::credential::{credential_id, digest, management_id};
use crate::errors::{PassportError, PassportResult};
use sea_orm::{
    sea_query::Query, ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, QueryFilter, Set, TransactionSession, TransactionTrait,
};
use serde_json::json;
use time::OffsetDateTime;

/// Repository for OAuth Token operations
pub struct TokenRepository<'a, C = DatabaseConnection> {
    db: &'a C,
}

impl<'a> TokenRepository<'a> {
    pub fn new(db: &'a DatabaseConnection) -> Self {
        Self { db }
    }
}

impl<'a, C: ConnectionTrait + TransactionTrait> TokenRepository<'a, C> {
    pub(crate) fn from_connection(db: &'a C) -> Self {
        Self { db }
    }

    /// Create a new access token
    pub async fn create_access_token(
        &self,
        user_id: Option<i64>,
        client_id: i64,
        scopes: Vec<String>,
        expires_at: OffsetDateTime,
        name: Option<String>,
    ) -> PassportResult<access_token::Model> {
        let token_id = access_token::Model::generate_token_id();

        let active_model = access_token::ActiveModel {
            id: Set(digest(&token_id)),
            user_id: Set(user_id),
            client_id: Set(client_id),
            name: Set(name),
            scopes: Set(json!(scopes)),
            revoked: Set(false),
            expires_at: Set(expires_at),
            ..Default::default()
        };

        let mut model = active_model.insert(self.db).await?;
        model.id = token_id;
        Ok(model)
    }

    /// Create a new refresh token
    pub async fn create_refresh_token(
        &self,
        access_token_id: String,
        expires_at: OffsetDateTime,
    ) -> PassportResult<refresh_token::Model> {
        self.create_refresh_in_family(access_token_id, expires_at, None)
            .await
    }

    pub(crate) async fn create_refresh_in_family(
        &self,
        access_token_id: String,
        expires_at: OffsetDateTime,
        family_id: Option<String>,
    ) -> PassportResult<refresh_token::Model> {
        let token_id = refresh_token::Model::generate_token_id();
        let id = digest(&token_id);
        let active_model = refresh_token::ActiveModel {
            id: Set(id.clone()),
            access_token_id: Set(management_id(&access_token_id)),
            family_id: Set(Some(family_id.unwrap_or(id))),
            revoked: Set(false),
            expires_at: Set(expires_at),
            ..Default::default()
        };
        let mut model = active_model.insert(self.db).await?;
        model.id = token_id;

        Ok(model)
    }

    /// Find access token by ID
    pub async fn find_access_token(
        &self,
        token_id: &str,
    ) -> PassportResult<Option<access_token::Model>> {
        let token = OAuthAccessToken::find_by_id(management_id(token_id))
            .one(self.db)
            .await?;
        Ok(token)
    }

    /// Find and validate access token
    pub async fn find_valid_access_token(
        &self,
        token_id: &str,
    ) -> PassportResult<access_token::Model> {
        let id = credential_id(token_id).ok_or(PassportError::InvalidToken)?;
        let token = OAuthAccessToken::find_by_id(id)
            .one(self.db)
            .await?
            .ok_or(PassportError::InvalidToken)?;

        if token.revoked {
            return Err(PassportError::TokenRevoked);
        }

        if token.is_expired() {
            return Err(PassportError::TokenExpired);
        }

        ClientRepository::from_connection(self.db)
            .find_active(token.client_id)
            .await
            .map_err(|error| match error {
                PassportError::DatabaseError(_) => error,
                _ => PassportError::InvalidToken,
            })?;
        Ok(token)
    }

    /// Find refresh token by ID
    pub async fn find_refresh_token(
        &self,
        token_id: &str,
    ) -> PassportResult<Option<refresh_token::Model>> {
        let token = OAuthRefreshToken::find_by_id(management_id(token_id))
            .one(self.db)
            .await?;
        Ok(token)
    }

    /// Find and validate refresh token
    pub async fn find_valid_refresh_token(
        &self,
        token_id: &str,
    ) -> PassportResult<refresh_token::Model> {
        let id = credential_id(token_id).ok_or(PassportError::InvalidToken)?;
        let token = OAuthRefreshToken::find_by_id(id)
            .one(self.db)
            .await?
            .ok_or(PassportError::InvalidToken)?;

        if token.revoked {
            return Err(PassportError::TokenRevoked);
        }

        if token.is_expired() {
            return Err(PassportError::TokenExpired);
        }

        Ok(token)
    }

    /// Find all access tokens for a user
    pub async fn find_tokens_by_user(
        &self,
        user_id: i64,
    ) -> PassportResult<Vec<access_token::Model>> {
        let tokens = OAuthAccessToken::find()
            .filter(access_token::Column::UserId.eq(user_id))
            .all(self.db)
            .await?;

        Ok(tokens)
    }

    /// Find all access tokens for a client
    pub async fn find_tokens_by_client(
        &self,
        client_id: i64,
    ) -> PassportResult<Vec<access_token::Model>> {
        let tokens = OAuthAccessToken::find()
            .filter(access_token::Column::ClientId.eq(client_id))
            .all(self.db)
            .await?;

        Ok(tokens)
    }

    /// Revoke an access token and its refresh family, when present.
    pub async fn revoke_access_token(&self, token_id: &str) -> PassportResult<()> {
        let tx = self.db.begin().await?;
        let repo = TokenRepository::from_connection(&tx);
        let token = repo
            .find_access_token(token_id)
            .await?
            .ok_or(PassportError::InvalidToken)?;
        ClientRepository::from_connection(&tx)
            .lock(token.client_id)
            .await?;
        repo.revoke_access_and_family(&token.id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Revoke a refresh token and its family, when present.
    pub async fn revoke_refresh_token(&self, token_id: &str) -> PassportResult<()> {
        let tx = self.db.begin().await?;
        let repo = TokenRepository::from_connection(&tx);
        let refresh = repo
            .find_refresh_token(token_id)
            .await?
            .ok_or(PassportError::InvalidToken)?;
        let access = repo
            .find_access_token(&refresh.access_token_id)
            .await?
            .ok_or(PassportError::InvalidToken)?;
        ClientRepository::from_connection(&tx)
            .lock(access.client_id)
            .await?;
        repo.revoke_access_and_family(&access.id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn revoke_access_and_family(&self, access_id: &str) -> PassportResult<()> {
        let refreshes = OAuthRefreshToken::find()
            .filter(refresh_token::Column::AccessTokenId.eq(access_id))
            .all(self.db)
            .await?;
        for refresh in refreshes {
            if let Some(family_id) = refresh.family_id {
                self.revoke_family(&family_id).await?;
            } else {
                self.invalidate_refresh(&refresh.id).await?;
            }
        }
        self.invalidate_access(access_id).await
    }

    pub(crate) async fn revoke_family(&self, family_id: &str) -> PassportResult<()> {
        let access_ids = Query::select()
            .column(refresh_token::Column::AccessTokenId)
            .from(OAuthRefreshToken)
            .and_where(refresh_token::Column::FamilyId.eq(family_id))
            .to_owned();
        OAuthAccessToken::update_many()
            .set(revoked_access())
            .filter(access_token::Column::Id.in_subquery(access_ids))
            .exec(self.db)
            .await?;
        OAuthRefreshToken::update_many()
            .set(revoked_refresh())
            .filter(refresh_token::Column::FamilyId.eq(family_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn invalidate_access(&self, stored_id: &str) -> PassportResult<()> {
        OAuthAccessToken::update_many()
            .set(revoked_access())
            .filter(access_token::Column::Id.eq(stored_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn invalidate_refresh(&self, stored_id: &str) -> PassportResult<()> {
        OAuthRefreshToken::update_many()
            .set(revoked_refresh())
            .filter(refresh_token::Column::Id.eq(stored_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Revoke all tokens for a user.
    pub async fn revoke_all_user_tokens(&self, user_id: i64) -> PassportResult<u64> {
        let tokens = self.find_tokens_by_user(user_id).await?;
        let mut count = 0;
        for token in tokens.into_iter().filter(|token| token.id.len() == 64) {
            self.revoke_access_token(&token.id).await?;
            count += 1;
        }
        Ok(count)
    }

    /// Revoke all tokens for a client.
    pub async fn revoke_all_client_tokens(&self, client_id: i64) -> PassportResult<u64> {
        let tokens = self.find_tokens_by_client(client_id).await?;
        let mut count = 0;
        for token in tokens.into_iter().filter(|token| token.id.len() == 64) {
            self.revoke_access_token(&token.id).await?;
            count += 1;
        }
        Ok(count)
    }

    /// Delete an access token
    pub async fn delete_access_token(&self, token_id: &str) -> PassportResult<()> {
        OAuthAccessToken::delete_by_id(management_id(token_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Delete a refresh token
    pub async fn delete_refresh_token(&self, token_id: &str) -> PassportResult<()> {
        OAuthRefreshToken::delete_by_id(management_id(token_id))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Clean up expired access tokens
    pub async fn cleanup_expired_access_tokens(&self) -> PassportResult<u64> {
        let referenced = Query::select()
            .column(refresh_token::Column::AccessTokenId)
            .from(OAuthRefreshToken)
            .to_owned();
        let result = OAuthAccessToken::delete_many()
            .filter(access_token::Column::ExpiresAt.lt(OffsetDateTime::now_utc()))
            .filter(access_token::Column::Id.not_in_subquery(referenced))
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }

    /// Clean up expired refresh tokens
    pub async fn cleanup_expired_refresh_tokens(&self) -> PassportResult<u64> {
        let result = OAuthRefreshToken::delete_many()
            .filter(refresh_token::Column::ExpiresAt.lt(OffsetDateTime::now_utc()))
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }
}

// Repository requires a live database connection; covered by integration tests.

fn revoked_access() -> access_token::ActiveModel {
    access_token::ActiveModel {
        revoked: Set(true),
        updated_at: Set(OffsetDateTime::now_utc()),
        ..Default::default()
    }
}

fn revoked_refresh() -> refresh_token::ActiveModel {
    refresh_token::ActiveModel {
        revoked: Set(true),
        updated_at: Set(OffsetDateTime::now_utc()),
        ..Default::default()
    }
}
