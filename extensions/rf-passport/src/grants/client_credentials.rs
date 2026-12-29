//! Client Credentials Grant implementation

use crate::{
    client::ClientRepository,
    config::PassportConfig,
    credential::expires_at,
    errors::{PassportError, PassportResult},
    grants::authorization_code::TokenResponse,
    scope::ScopeRepository,
    token::TokenRepository,
};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde::Deserialize;
use std::collections::HashSet;

/// Client credentials grant token request
#[derive(Debug, Deserialize)]
pub struct ClientCredentialsRequest {
    pub grant_type: String,
    pub client_id: i64,
    pub client_secret: String,
    pub scope: Option<String>,
}

/// Client Credentials Grant handler
pub struct ClientCredentialsGrant<'a> {
    db: &'a DatabaseConnection,
    config: &'a PassportConfig,
}

impl<'a> ClientCredentialsGrant<'a> {
    pub fn new(db: &'a DatabaseConnection, config: &'a PassportConfig) -> Self {
        Self { db, config }
    }

    /// Issue token using client credentials
    pub async fn issue_token(
        &self,
        request: ClientCredentialsRequest,
    ) -> PassportResult<TokenResponse> {
        self.issue_scoped_token(request, None).await
    }

    pub(crate) async fn issue_scoped_token(
        &self,
        request: ClientCredentialsRequest,
        allowed_scopes: Option<&HashSet<String>>,
    ) -> PassportResult<TokenResponse> {
        // Validate grant is enabled
        if !self.config.enable_client_credentials_grant {
            return Err(PassportError::UnsupportedGrantType(
                "Client credentials grant is disabled".to_string(),
            ));
        }

        // Validate grant type
        if request.grant_type != "client_credentials" {
            return Err(PassportError::InvalidRequest(
                "Invalid grant_type".to_string(),
            ));
        }

        // Verify client credentials
        let tx = self.db.begin().await?;
        let client_repo = ClientRepository::from_connection(&tx);
        let client = client_repo
            .authenticate_locked(request.client_id, Some(&request.client_secret))
            .await?;

        // Client credentials grant should use confidential clients
        if !client.is_confidential() {
            return Err(PassportError::UnauthorizedClient(
                "Public clients cannot use client credentials grant".to_string(),
            ));
        }

        // Parse and validate scopes
        let scopes = self.parse_scopes(&request.scope)?;
        if let Some(allowed) = allowed_scopes {
            if scopes.iter().any(|scope| !allowed.contains(scope)) {
                return Err(PassportError::InvalidScope(
                    "Scope is not granted to this client".into(),
                ));
            }
        }

        // Create access token (no user_id for client credentials)
        let token_repo = TokenRepository::from_connection(&tx);
        let access_expires_at = expires_at(self.config.access_token_lifetime)?;

        let access_token = token_repo
            .create_access_token(None, client.id, scopes, access_expires_at, None)
            .await?;

        tx.commit().await?;

        // Client credentials grant does not issue refresh tokens
        let scopes = access_token.get_scopes().join(" ");
        let token_id = access_token.id;

        Ok(TokenResponse {
            token_type: "Bearer".to_string(),
            expires_in: self.config.access_token_lifetime,
            access_token: token_id,
            refresh_token: None,
            scope: Some(scopes),
        })
    }

    /// Parse scope string into Vec<String>
    fn parse_scopes(&self, scope_str: &Option<String>) -> PassportResult<Vec<String>> {
        let scopes = if let Some(s) = scope_str {
            s.split_whitespace().map(|s| s.to_string()).collect()
        } else {
            self.config.default_scopes.clone()
        };

        if let Err(invalid) = ScopeRepository::validate(&scopes) {
            return Err(PassportError::InvalidScope(format!(
                "Invalid scopes: {}",
                invalid.join(", ")
            )));
        }

        Ok(scopes)
    }
}

// Grant logic requires a live token store; covered by integration tests.
