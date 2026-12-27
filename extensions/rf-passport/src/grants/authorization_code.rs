//! Authorization Code Grant implementation

use crate::{
    auth_code::{verify_code_challenge, AuthCodeRepository, CodeChallengeMethod},
    client::ClientRepository,
    config::PassportConfig,
    credential::expires_at,
    errors::{PassportError, PassportResult},
    scope::ScopeRepository,
    token::TokenRepository,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sea_orm::{DatabaseConnection, TransactionTrait};
use serde::{Deserialize, Serialize};

/// Authorization request parameters
#[derive(Clone, Deserialize)]
pub struct AuthorizationRequest {
    pub response_type: String,
    pub client_id: i64,
    pub redirect_uri: String,
    pub scope: Option<String>,
    pub state: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
}

/// Authorization response
#[derive(Serialize)]
pub struct AuthorizationResponse {
    pub code: String,
    pub state: Option<String>,
}

/// Token request for authorization code grant
#[derive(Deserialize)]
pub struct AuthorizationCodeTokenRequest {
    pub grant_type: String,
    pub code: String,
    pub redirect_uri: String,
    pub client_id: i64,
    pub client_secret: Option<String>,
    pub code_verifier: Option<String>,
}

/// Token response
#[derive(Serialize)]
pub struct TokenResponse {
    pub token_type: String,
    pub expires_in: i64,
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub scope: Option<String>,
}

/// Authorization Code Grant handler
pub struct AuthorizationCodeGrant<'a> {
    db: &'a DatabaseConnection,
    config: &'a PassportConfig,
}

impl<'a> AuthorizationCodeGrant<'a> {
    pub fn new(db: &'a DatabaseConnection, config: &'a PassportConfig) -> Self {
        Self { db, config }
    }

    /// Handle authorization request
    pub async fn authorize(
        &self,
        user_id: i64,
        request: AuthorizationRequest,
    ) -> PassportResult<AuthorizationResponse> {
        // Validate grant is enabled
        if !self.config.enable_authorization_code_grant {
            return Err(PassportError::UnsupportedGrantType(
                "Authorization code grant is disabled".to_string(),
            ));
        }

        // Validate response type
        if request.response_type != "code" {
            return Err(PassportError::InvalidRequest(
                "Invalid response_type, expected 'code'".to_string(),
            ));
        }

        // Find and validate client
        let client_repo = ClientRepository::new(self.db);
        let client = client_repo.find_active(request.client_id).await?;
        if client.personal_access_client || client.password_client {
            return Err(PassportError::UnauthorizedClient(
                "Client is not registered for authorization codes".into(),
            ));
        }

        crate::oauth::validate_redirect(&request.redirect_uri)?;
        if request
            .state
            .as_ref()
            .is_some_and(|state| state.len() > 1024)
        {
            return Err(PassportError::InvalidRequest("State is too long".into()));
        }
        if !client.is_redirect_uri_valid(&request.redirect_uri) {
            return Err(PassportError::InvalidRedirectUri);
        }

        // Parse and validate scopes
        let scopes = self.parse_scopes(&request.scope)?;

        let (code_challenge, code_challenge_method) = match request.code_challenge {
            Some(challenge) => {
                let method = CodeChallengeMethod::from_str(
                    request.code_challenge_method.as_deref().unwrap_or("plain"),
                )?;
                let valid = match method {
                    CodeChallengeMethod::Plain => {
                        !client.is_public()
                            && self.config.allow_plain_pkce
                            && crate::auth_code::generate_code_challenge(
                                &challenge,
                                &CodeChallengeMethod::Plain,
                            )
                            .is_ok()
                    }
                    CodeChallengeMethod::S256 => URL_SAFE_NO_PAD
                        .decode(&challenge)
                        .is_ok_and(|decoded| decoded.len() == 32),
                };
                if !valid {
                    return Err(PassportError::InvalidRequest(
                        "Invalid PKCE challenge".into(),
                    ));
                }
                (Some(challenge), Some(method))
            }
            None if self.config.enforce_pkce
                || client.is_public()
                || request.code_challenge_method.is_some() =>
            {
                return Err(PassportError::InvalidRequest(
                    "PKCE challenge is required".into(),
                ));
            }
            None => (None, None),
        };

        let auth_code_repo = AuthCodeRepository::new(self.db);
        let expires_at = expires_at(self.config.auth_code_lifetime)?;

        let auth_code = auth_code_repo
            .create(
                user_id,
                client.id,
                scopes,
                request.redirect_uri.clone(),
                expires_at,
                code_challenge,
                code_challenge_method,
            )
            .await?;

        Ok(AuthorizationResponse {
            code: auth_code.id,
            state: request.state,
        })
    }

    /// Exchange authorization code for access token
    pub async fn exchange_token(
        &self,
        request: AuthorizationCodeTokenRequest,
    ) -> PassportResult<TokenResponse> {
        // Validate grant type
        if request.grant_type != "authorization_code" {
            return Err(PassportError::InvalidRequest(
                "Invalid grant_type".to_string(),
            ));
        }

        let tx = self.db.begin().await?;
        let client = ClientRepository::from_connection(&tx)
            .authenticate_locked(request.client_id, request.client_secret.as_deref())
            .await?;
        let auth_code_repo = AuthCodeRepository::from_connection(&tx);
        let auth_code = auth_code_repo
            .find(&request.code)
            .await?
            .ok_or_else(invalid_code)?;

        if client.personal_access_client
            || client.password_client
            || auth_code.client_id != client.id
            || auth_code.redirect_uri != request.redirect_uri
            || !client.is_redirect_uri_valid(&request.redirect_uri)
            || auth_code.is_expired()
        {
            return Err(invalid_code());
        }

        match (
            &auth_code.code_challenge,
            auth_code.code_challenge_method.as_deref(),
            request.code_verifier,
        ) {
            (Some(challenge), Some(method), Some(verifier)) => {
                let method = CodeChallengeMethod::from_str(method).map_err(|_| invalid_code())?;
                if (method == CodeChallengeMethod::Plain
                    && (client.is_public() || !self.config.allow_plain_pkce))
                    || !verify_code_challenge(&verifier, challenge, &method).unwrap_or(false)
                {
                    return Err(invalid_code());
                }
            }
            (None, None, None) if client.is_confidential() && !self.config.enforce_pkce => {}
            _ => return Err(invalid_code()),
        }

        let token_repo = TokenRepository::from_connection(&tx);
        if auth_code.revoked || !auth_code_repo.consume(&auth_code.id).await? {
            // Only a correctly bound, authenticated replay can revoke an issued family.
            token_repo.revoke_family(&auth_code.id).await?;
            tx.commit().await?;
            return Err(invalid_code());
        }

        let access_token = token_repo
            .create_access_token(
                Some(auth_code.user_id),
                client.id,
                auth_code.get_scopes(),
                expires_at(self.config.access_token_lifetime)?,
                None,
            )
            .await?;

        let refresh_token = if self.config.enable_refresh_token_grant {
            let refresh = token_repo
                .create_refresh_in_family(
                    access_token.id.clone(),
                    expires_at(self.config.refresh_token_lifetime)?,
                    Some(auth_code.id),
                )
                .await?;
            Some(refresh.id)
        } else {
            None
        };
        tx.commit().await?;

        let scopes = access_token.get_scopes().join(" ");
        let token_id = access_token.id;

        Ok(TokenResponse {
            token_type: "Bearer".to_string(),
            expires_in: self.config.access_token_lifetime,
            access_token: token_id,
            refresh_token,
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

        if ScopeRepository::validate(&scopes).is_err() {
            return Err(PassportError::InvalidScope("Unknown scope".into()));
        }

        Ok(scopes)
    }
}

// Grant logic requires a live token store; covered by integration tests.

fn invalid_code() -> PassportError {
    PassportError::InvalidGrant("Invalid authorization code".into())
}

impl std::fmt::Debug for AuthorizationResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationResponse")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AuthorizationRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationRequest")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AuthorizationCodeTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizationCodeTokenRequest")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}
