//! OAuth Authorization Code with PKCE support

pub mod model;
pub mod pkce;

pub use model::{ActiveModel, Column, Entity, Model, Relation};
pub use pkce::{
    generate_code_challenge, generate_code_verifier, verify_code_challenge, CodeChallengeMethod,
};

use crate::credential::{credential_id, digest, management_id};
use crate::errors::{PassportError, PassportResult};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    Set,
};
use serde_json::json;
use time::OffsetDateTime;

/// Repository for OAuth Authorization Code operations
pub struct AuthCodeRepository<'a, C = DatabaseConnection> {
    db: &'a C,
}

impl<'a> AuthCodeRepository<'a> {
    pub fn new(db: &'a DatabaseConnection) -> Self {
        Self { db }
    }
}

impl<'a, C: ConnectionTrait> AuthCodeRepository<'a, C> {
    pub(crate) fn from_connection(db: &'a C) -> Self {
        Self { db }
    }

    /// Create a new authorization code and return its plaintext only to the caller.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        user_id: i64,
        client_id: i64,
        scopes: Vec<String>,
        redirect_uri: String,
        expires_at: OffsetDateTime,
        code_challenge: Option<String>,
        code_challenge_method: Option<CodeChallengeMethod>,
    ) -> PassportResult<Model> {
        let code = Model::generate_code();

        let active_model = ActiveModel {
            id: Set(digest(&code)),
            user_id: Set(user_id),
            client_id: Set(client_id),
            scopes: Set(json!(scopes)),
            revoked: Set(false),
            expires_at: Set(expires_at),
            code_challenge: Set(code_challenge),
            code_challenge_method: Set(code_challenge_method.map(|m| m.to_string())),
            redirect_uri: Set(redirect_uri),
            ..Default::default()
        };

        let mut model = active_model.insert(self.db).await?;
        model.id = code;
        Ok(model)
    }

    /// Find authorization code by ID
    pub async fn find(&self, code: &str) -> PassportResult<Option<Model>> {
        let Some(id) = credential_id(code) else {
            return Ok(None);
        };
        Ok(Entity::find_by_id(id).one(self.db).await?)
    }

    /// Find and validate authorization code
    pub async fn find_valid(&self, code: &str) -> PassportResult<Model> {
        self.find(code)
            .await?
            .filter(Model::is_valid)
            .ok_or_else(|| PassportError::InvalidGrant("Invalid authorization code".into()))
    }

    /// Revoke an authorization code.
    pub async fn revoke(&self, code: &str) -> PassportResult<()> {
        let count = Entity::update_many()
            .set(ActiveModel {
                revoked: Set(true),
                updated_at: Set(OffsetDateTime::now_utc()),
                ..Default::default()
            })
            .filter(Column::Id.eq(management_id(code)))
            .exec(self.db)
            .await?
            .rows_affected;
        if count == 0 {
            return Err(PassportError::InvalidGrant(
                "Invalid authorization code".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn consume(&self, stored_id: &str) -> PassportResult<bool> {
        let now = OffsetDateTime::now_utc();
        let result = Entity::update_many()
            .set(ActiveModel {
                revoked: Set(true),
                updated_at: Set(now),
                ..Default::default()
            })
            .filter(Column::Id.eq(stored_id))
            .filter(Column::Revoked.eq(false))
            .filter(Column::ExpiresAt.gt(now))
            .exec(self.db)
            .await?;
        Ok(result.rows_affected == 1)
    }

    /// Delete an authorization code
    pub async fn delete(&self, code: &str) -> PassportResult<()> {
        Entity::delete_by_id(management_id(code))
            .exec(self.db)
            .await?;
        Ok(())
    }

    /// Clean up expired authorization codes
    pub async fn cleanup_expired(&self) -> PassportResult<u64> {
        let result = Entity::delete_many()
            .filter(Column::ExpiresAt.lt(OffsetDateTime::now_utc()))
            .exec(self.db)
            .await?;

        Ok(result.rows_affected)
    }
}

// Auth-code flow requires a full grant pipeline with token storage;
// covered by integration tests.
