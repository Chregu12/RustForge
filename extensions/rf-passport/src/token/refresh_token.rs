//! OAuth Refresh Token model

use sea_orm::entity::prelude::*;
use sea_orm::ActiveValue::Set;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// OAuth Refresh Token Entity
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "oauth_refresh_tokens")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,

    /// Access token ID
    pub access_token_id: String,

    /// Stable ID of the grant across rotations.
    pub family_id: Option<String>,

    /// Is this token revoked?
    pub revoked: bool,

    /// Expiration timestamp
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,

    /// Created at timestamp
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,

    /// Updated at timestamp
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {
    fn new() -> Self {
        Self {
            created_at: Set(OffsetDateTime::now_utc()),
            updated_at: Set(OffsetDateTime::now_utc()),
            ..ActiveModelTrait::default()
        }
    }
}

impl Model {
    /// Generate a random token ID
    pub fn generate_token_id() -> String {
        use rand::Rng;
        const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::thread_rng();
        (0..80)
            .map(|_| {
                let idx = rng.gen_range(0..CHARSET.len());
                CHARSET[idx] as char
            })
            .collect()
    }

    /// Check if token is expired
    pub fn is_expired(&self) -> bool {
        self.expires_at <= OffsetDateTime::now_utc()
    }

    /// Check if token is valid (not expired and not revoked)
    pub fn is_valid(&self) -> bool {
        !self.is_expired() && !self.revoked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_token_id() {
        let id = Model::generate_token_id();
        assert_eq!(id.len(), 80);
    }

    #[test]
    fn test_token_validity() {
        let valid_token = Model {
            id: "test".to_string(),
            access_token_id: "access_test".to_string(),
            family_id: Some("family_test".to_string()),
            revoked: false,
            expires_at: OffsetDateTime::now_utc() + time::Duration::days(30),
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };

        assert!(valid_token.is_valid());
        assert!(!valid_token.is_expired());

        let expired_token = Model {
            expires_at: OffsetDateTime::now_utc() - time::Duration::days(1),
            ..valid_token.clone()
        };

        assert!(!expired_token.is_valid());
        assert!(expired_token.is_expired());

        let revoked_token = Model {
            revoked: true,
            ..valid_token.clone()
        };

        assert!(!revoked_token.is_valid());
    }
}
