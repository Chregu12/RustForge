//! Refresh Token Grant implementation

use crate::{
    client::ClientRepository,
    config::PassportConfig,
    credential::{credential_id, expires_at},
    errors::{PassportError, PassportResult},
    grants::authorization_code::TokenResponse,
    token::TokenRepository,
};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde::Deserialize;

/// Refresh token grant request
#[derive(Deserialize)]
pub struct RefreshTokenRequest {
    pub grant_type: String,
    pub refresh_token: String,
    pub client_id: i64,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
}

/// Refresh Token Grant handler
pub struct RefreshTokenGrant<'a> {
    db: &'a DatabaseConnection,
    config: &'a PassportConfig,
}

impl<'a> RefreshTokenGrant<'a> {
    pub fn new(db: &'a DatabaseConnection, config: &'a PassportConfig) -> Self {
        Self { db, config }
    }

    /// Issue new access token using refresh token
    pub async fn refresh(&self, request: RefreshTokenRequest) -> PassportResult<TokenResponse> {
        // Validate grant is enabled
        if !self.config.enable_refresh_token_grant {
            return Err(PassportError::UnsupportedGrantType(
                "Refresh token grant is disabled".to_string(),
            ));
        }

        // Validate grant type
        if request.grant_type != "refresh_token" {
            return Err(PassportError::InvalidRequest(
                "Invalid grant_type".to_string(),
            ));
        }

        let tx = self.db.begin().await?;
        let client = ClientRepository::from_connection(&tx)
            .authenticate_locked(request.client_id, request.client_secret.as_deref())
            .await?;
        let token_repo = TokenRepository::from_connection(&tx);

        let id = credential_id(&request.refresh_token).ok_or_else(invalid_refresh)?;
        let refresh = token_repo
            .find_refresh_token(&id)
            .await?
            .ok_or_else(invalid_refresh)?;
        let family_id = refresh.family_id.clone().ok_or_else(invalid_refresh)?;
        let original = token_repo
            .find_access_token(&refresh.access_token_id)
            .await?
            .ok_or_else(invalid_refresh)?;

        if original.client_id != client.id || refresh.is_expired() {
            return Err(invalid_refresh());
        }
        if refresh.revoked || original.revoked {
            token_repo.revoke_family(&family_id).await?;
            tx.commit().await?;
            return Err(invalid_refresh());
        }

        let original_scopes = original.get_scopes();
        let scopes = if let Some(scope_str) = request.scope {
            let requested: Vec<String> = scope_str.split_whitespace().map(str::to_owned).collect();
            if !requested
                .iter()
                .all(|scope| original_scopes.contains(scope))
            {
                return Err(PassportError::InvalidScope(
                    "Scope exceeds the authorization grant".into(),
                ));
            }
            requested
        } else {
            original_scopes
        };

        token_repo.invalidate_refresh(&refresh.id).await?;
        token_repo.invalidate_access(&original.id).await?;

        let access_token = token_repo
            .create_access_token(
                original.user_id,
                client.id,
                scopes,
                expires_at(self.config.access_token_lifetime)?,
                original.name,
            )
            .await?;
        let new_refresh_token = token_repo
            .create_refresh_in_family(
                access_token.id.clone(),
                refresh
                    .expires_at
                    .min(expires_at(self.config.refresh_token_lifetime)?),
                Some(family_id),
            )
            .await?;
        tx.commit().await?;

        let scopes = access_token.get_scopes().join(" ");
        let token_id = access_token.id;

        Ok(TokenResponse {
            token_type: "Bearer".to_string(),
            expires_in: self.config.access_token_lifetime,
            access_token: token_id,
            refresh_token: Some(new_refresh_token.id),
            scope: Some(scopes),
        })
    }
}

// Grant logic requires a live token store and an HTTP client; covered by
// integration tests.

fn invalid_refresh() -> PassportError {
    PassportError::InvalidGrant("Invalid refresh token".into())
}

impl std::fmt::Debug for RefreshTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshTokenRequest")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}
