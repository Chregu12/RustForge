//! OAuth2 driver implementation

use crate::pkce::Pkce;
use crate::providers::Provider;
use crate::user::{User, UserData};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, time::Duration};
use thiserror::Error;
use url::{Host, Url};

#[derive(Debug, Error)]
pub enum SocialiteError {
    #[error("HTTP request failed: {0}")]
    RequestFailed(#[from] reqwest::Error),

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("OAuth error: {0}")]
    OAuthError(String),

    #[error("URL parse error: {0}")]
    UrlParseError(#[from] url::ParseError),

    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, SocialiteError>;

/// OAuth2 token response
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: Option<u64>,
    pub refresh_token: Option<String>,
    pub scope: Option<String>,
}

/// OAuth2 driver
pub struct Driver {
    provider: Provider,
    authorize_url: Url,
    token_url: Url,
    user_url: Url,
    authorization_params: BTreeMap<String, String>,
    oidc: Option<crate::OpenIdValidation>,
    client_id: String,
    client_secret: String,
    redirect_url: String,
    scopes: Vec<String>,
    state: Option<String>,
    pkce: Option<Pkce>,
    use_pkce: bool,
    client: reqwest::Client,
}

impl Driver {
    /// Create a new driver for the given provider
    #[expect(
        clippy::new_ret_no_self,
        reason = "Preserve the public constructor that starts a fluent DriverBuilder"
    )]
    pub fn new(provider: Provider) -> DriverBuilder {
        DriverBuilder::new(provider)
    }

    /// Get the authorization URL to redirect users to
    pub fn redirect(&mut self) -> Result<String> {
        let mut url = self.authorize_url.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect_url)
            .append_pair("response_type", "code");
        if !self.scopes.is_empty() {
            url.query_pairs_mut().append_pair(
                "scope",
                &self
                    .scopes
                    .join(if matches!(self.provider, Provider::SlackBot) {
                        ","
                    } else {
                        " "
                    }),
            );
        }
        url.query_pairs_mut()
            .extend_pairs(&self.authorization_params);

        if let Some(state) = &self.state {
            url.query_pairs_mut().append_pair("state", state);
        }

        if self.oidc.is_some() {
            let state = self.state.as_deref().ok_or_else(|| {
                SocialiteError::InvalidConfig("OIDC requires a bound state".into())
            })?;
            url.query_pairs_mut()
                .append_pair("nonce", &crate::oidc::nonce(state));
        }

        // Add PKCE parameters if enabled
        if self.use_pkce {
            let pkce = Pkce::generate();
            url.query_pairs_mut()
                .append_pair("code_challenge", &pkce.code_challenge)
                .append_pair("code_challenge_method", &pkce.code_challenge_method);
            self.pkce = Some(pkce);
        }

        Ok(url.to_string())
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn registration_digest(&self) -> Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let fields = (
            self.provider.name(),
            self.authorize_url.as_str(),
            self.token_url.as_str(),
            self.user_url.as_str(),
            &self.client_id,
            &self.redirect_url,
            &self.scopes,
        );
        let registration = if let Some(oidc) = &self.oidc {
            serde_json::to_vec(&(fields, &self.authorization_params, oidc.registration()))
        } else if self.authorization_params.is_empty() {
            serde_json::to_vec(&fields)
        } else {
            serde_json::to_vec(&(fields, &self.authorization_params))
        }
        .map_err(|_| SocialiteError::InvalidConfig("Invalid OAuth provider registration".into()))?;
        Ok(Sha256::digest(registration).into())
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn stored_verifier(&self) -> Option<&str> {
        self.pkce.as_ref().map(|pkce| pkce.code_verifier.as_str())
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn restore_verifier(&mut self, verifier: Option<String>) -> Result<()> {
        self.pkce = match verifier {
            Some(verifier) => Some(Pkce::from_verifier(verifier).ok_or_else(|| {
                SocialiteError::OAuthError("Invalid stored OAuth verifier".into())
            })?),
            None => None,
        };
        self.use_pkce |= self.pkce.is_some();
        Ok(())
    }

    /// Exchange an authorization code for an access token.
    pub async fn get_access_token(&self, code: &str) -> Result<TokenResponse> {
        self.exchange_code(code).await.map(|(token, _)| token)
    }

    pub(crate) fn code_params<'a>(&'a self, code: &'a str) -> Result<Vec<(&'static str, &'a str)>> {
        if code.trim().is_empty() {
            return Err(SocialiteError::OAuthError(
                "Missing authorization code".into(),
            ));
        }
        if self.use_pkce && self.pkce.is_none() {
            return Err(SocialiteError::OAuthError("Missing PKCE verifier".into()));
        }

        let mut params = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.redirect_url.as_str()),
        ];
        if let Some(pkce) = &self.pkce {
            params.push(("code_verifier", &pkce.code_verifier));
        }

        Ok(params)
    }

    async fn exchange_code(&self, code: &str) -> Result<(TokenResponse, Option<String>)> {
        if matches!(self.provider, Provider::SlackBot) {
            return Err(SocialiteError::OAuthError(
                "Use the Slack bot installation callback".into(),
            ));
        }
        let (token, id_token) = self.request_token(&self.code_params(code)?).await?;
        let subject = if let Some(oidc) = &self.oidc {
            let state = self
                .state
                .as_deref()
                .ok_or_else(|| SocialiteError::OAuthError("Missing OpenID state".into()))?;
            let id_token = id_token
                .as_deref()
                .ok_or_else(|| SocialiteError::OAuthError("Missing OpenID ID token".into()))?;
            Some(
                oidc.verify(
                    &self.client,
                    &self.client_id,
                    &crate::oidc::nonce(state),
                    &token.access_token,
                    id_token,
                )
                .await?,
            )
        } else {
            None
        };
        Ok((token, subject))
    }

    pub(crate) async fn install_slack_bot(
        &self,
        code: &str,
    ) -> Result<crate::SlackBotInstallation> {
        let response = self
            .request_token_document(&self.code_params(code)?)
            .await?;
        crate::SlackBotInstallation::parse(response)
    }

    /// Get user information from an authorization code.
    pub async fn user_from_code(&self, code: &str) -> Result<User> {
        self.user_and_token_from_code(code)
            .await
            .map(|(user, _)| user)
    }

    pub(crate) async fn user_and_token_from_code(
        &self,
        code: &str,
    ) -> Result<(User, TokenResponse)> {
        let (token, subject) = self.exchange_code(code).await?;
        let user = self.user_from_token(&token.access_token).await?;
        let userinfo_subject = if matches!(self.provider, Provider::SlackOpenId) {
            user.id
                .split_once('/')
                .map_or(user.id.as_str(), |(_, subject)| subject)
        } else {
            &user.id
        };
        if subject.is_some_and(|subject| subject != userinfo_subject) {
            return Err(SocialiteError::OAuthError(
                "OpenID UserInfo subject mismatch".into(),
            ));
        }
        Ok((user, token))
    }

    /// Get user information using an access token.
    pub async fn user_from_token(&self, access_token: &str) -> Result<User> {
        let response = self
            .client
            .get(self.user_url.clone())
            .bearer_auth(access_token)
            .header("Accept", "application/json");
        let response = if matches!(self.provider, Provider::LinkedInOpenId) {
            response.header("X-RestLi-Protocol-Version", "2.0.0")
        } else {
            response
        };
        let mut data: Value = provider_json(response).await?;
        if data.get("ok") == Some(&Value::Bool(false)) {
            return Err(SocialiteError::OAuthError(
                "Provider returned no identity".into(),
            ));
        }
        if matches!(self.provider, Provider::Twitter) {
            data = data.get_mut("data").map(Value::take).unwrap_or(Value::Null);
            if let Some(profile) = data.as_object_mut() {
                if let Some(avatar) = profile.remove("profile_image_url") {
                    profile.insert("avatar_url".into(), avatar);
                }
            }
        }
        if matches!(self.provider, Provider::Bitbucket) {
            let stable = data
                .get("uuid")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    SocialiteError::OAuthError("Provider returned no Bitbucket user ID".into())
                })?
                .to_owned();
            let avatar = data
                .pointer("/links/avatar/href")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let name = data
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            data["id"] = Value::String(stable);
            data["name"] = name.map_or(Value::Null, Value::String);
            data["avatar_url"] = avatar.map_or(Value::Null, Value::String);
        }

        if matches!(self.provider, Provider::GitHub)
            && data.is_object()
            && data.get("email").is_none_or(Value::is_null)
            && self
                .scopes
                .iter()
                .any(|scope| matches!(scope.as_str(), "user" | "user:email"))
        {
            if let Some(email) = self.github_email(access_token).await {
                data["email"] = Value::String(email);
                data["verified_email"] = Value::Bool(true);
            }
        }

        if let Some(picture) = data.get_mut("picture") {
            if picture.is_object() {
                *picture = picture
                    .pointer("/data/url")
                    .filter(|value| value.is_string())
                    .cloned()
                    .unwrap_or(Value::Null);
            }
        }
        let subject_field = if self.oidc.is_some()
            || matches!(
                self.provider,
                Provider::LinkedInOpenId | Provider::SlackOpenId
            ) {
            data.get("sub")
        } else {
            data.get("id")
                .filter(|id| !id.is_null())
                .or_else(|| data.get("sub"))
        };
        let mut identifier = subject_field
            .and_then(|id| match id {
                Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
                Value::Number(id) => id.as_u64().map(|id| id.to_string()),
                _ => None,
            })
            .ok_or_else(|| {
                SocialiteError::OAuthError("Provider returned no stable user ID".into())
            })?;
        if matches!(self.provider, Provider::SlackOpenId) {
            let workspace = data
                .get("https://slack.com/team_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
                .ok_or_else(|| {
                    SocialiteError::OAuthError("Provider returned no Slack workspace ID".into())
                })?;
            identifier = format!("{workspace}/{identifier}");
        }
        if let Some(verified) = data.get("email_verified").and_then(Value::as_bool) {
            data["verified_email"] = Value::Bool(verified);
        }
        data["id"] = Value::String(identifier.clone());
        let user_data: UserData = serde_json::from_value(data)
            .map_err(|_| SocialiteError::OAuthError("Invalid provider identity response".into()))?;

        Ok(User {
            id: identifier,
            name: user_data
                .name
                .clone()
                .or_else(|| user_data.login.clone())
                .unwrap_or_default(),
            email: user_data.email.clone(),
            avatar: user_data
                .avatar_url
                .clone()
                .or_else(|| user_data.picture.clone()),
            provider: self.provider.name().to_ascii_lowercase(),
            token: access_token.to_string(),
            raw: user_data,
        })
    }

    async fn github_email(&self, access_token: &str) -> Option<String> {
        #[derive(Deserialize)]
        struct Email {
            email: String,
            primary: bool,
            verified: bool,
        }
        let mut url = self.user_url.clone();
        url.set_query(None);
        url.path_segments_mut().ok()?.pop_if_empty().push("emails");
        let emails: Vec<Email> = provider_json(
            self.client
                .get(url)
                .bearer_auth(access_token)
                .header("Accept", "application/vnd.github+json"),
        )
        .await
        .ok()?;
        emails
            .into_iter()
            .find(|email| email.primary && email.verified && !email.email.is_empty())
            .map(|email| email.email)
    }

    /// Refresh an access token.
    pub async fn refresh_token(&self, refresh_token: &str) -> Result<TokenResponse> {
        if refresh_token.trim().is_empty() {
            return Err(SocialiteError::OAuthError("Missing refresh token".into()));
        }
        let mut params = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        if matches!(self.provider, Provider::GitLab) {
            params.push(("redirect_uri", &self.redirect_url));
        }
        self.request_token(&params).await.map(|(token, _)| token)
    }

    async fn request_token(
        &self,
        params: &[(&str, &str)],
    ) -> Result<(TokenResponse, Option<String>)> {
        let mut value = self.request_token_document(params).await?;
        if matches!(self.provider, Provider::LinkedInOpenId)
            && value.is_object()
            && value.get("token_type").is_none()
        {
            value["token_type"] = Value::String("Bearer".into());
        }
        let id_token = value
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let token: TokenResponse = serde_json::from_value(value)
            .map_err(|_| SocialiteError::OAuthError("Invalid provider token response".into()))?;
        if token.access_token.is_empty()
            || token
                .access_token
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
            || !token.token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(SocialiteError::OAuthError(
                "Invalid provider token response".into(),
            ));
        }
        Ok((token, id_token))
    }
    async fn request_token_document(&self, params: &[(&str, &str)]) -> Result<Value> {
        let mut params = params.to_vec();
        let mut request = self
            .client
            .post(self.token_url.clone())
            .header("Accept", "application/json");
        if !self.client_secret.is_empty()
            && matches!(self.provider, Provider::Twitter | Provider::Bitbucket)
        {
            let encode =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            request =
                request.basic_auth(encode(&self.client_id), Some(encode(&self.client_secret)));
        } else {
            params.push(("client_id", &self.client_id));
            if !self.client_secret.is_empty() {
                params.push(("client_secret", &self.client_secret));
            }
        }
        let value: Value = provider_json(request.form(&params)).await?;
        if value.get("ok") == Some(&Value::Bool(false)) {
            return Err(SocialiteError::OAuthError(
                "Provider rejected token exchange".into(),
            ));
        }
        Ok(value)
    }
}

pub(crate) async fn provider_json<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T> {
    const MAX_BODY: usize = 1024 * 1024;
    let mut response = request
        .send()
        .await
        .map_err(|_| SocialiteError::OAuthError("Provider request failed".into()))?;
    if !response.status().is_success() {
        return Err(SocialiteError::OAuthError(format!(
            "Provider rejected the request with HTTP {}",
            response.status().as_u16()
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SocialiteError::OAuthError("Provider response could not be read".into()))?
    {
        if chunk.len() > MAX_BODY.saturating_sub(body.len()) {
            return Err(SocialiteError::OAuthError(
                "Provider response exceeded the size limit".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| SocialiteError::OAuthError("Invalid JSON from provider".into()))
}

pub(crate) fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    let loopback = match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if url.host().is_none()
        || !(url.scheme() == "https" || loopback && url.scheme() == "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(SocialiteError::InvalidConfig(
            "OAuth endpoints require HTTPS or loopback HTTP".into(),
        ));
    }
    Ok(url)
}

impl fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenResponse")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// Builder for OAuth2 driver
pub struct DriverBuilder {
    provider: Provider,
    endpoints: Option<[String; 3]>,
    authorization_params: BTreeMap<String, String>,
    oidc: Option<crate::OpenIdValidation>,
    client_id: Option<String>,
    client_secret: Option<String>,
    redirect_url: Option<String>,
    scopes: Vec<String>,
    state: Option<String>,
    use_pkce: bool,
}

impl DriverBuilder {
    pub fn new(provider: Provider) -> Self {
        Self {
            scopes: provider.default_scopes(),
            provider,
            endpoints: None,
            authorization_params: BTreeMap::new(),
            oidc: None,
            client_id: None,
            client_secret: None,
            redirect_url: None,
            state: None,
            use_pkce: false,
        }
    }

    /// Override provider endpoints for a trusted self-hosted deployment or a local fixture.
    pub fn endpoints(
        mut self,
        authorize: impl Into<String>,
        token: impl Into<String>,
        user_info: impl Into<String>,
    ) -> Self {
        self.endpoints = Some([authorize.into(), token.into(), user_info.into()]);
        self
    }

    /// Add a provider authorization parameter such as `prompt` or `login_hint`.
    pub fn authorization_parameter(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.authorization_params.insert(name.into(), value.into());
        self
    }

    pub fn with_openid_validation(mut self, registration: crate::OpenIdValidation) -> Self {
        self.oidc = Some(registration);
        if !self.scopes.iter().any(|scope| scope == "openid") {
            self.scopes.insert(0, "openid".into());
        }
        self.with_pkce()
    }

    pub fn client_id(mut self, client_id: impl Into<String>) -> Self {
        self.client_id = Some(client_id.into());
        self
    }

    pub fn client_secret(mut self, client_secret: impl Into<String>) -> Self {
        self.client_secret = Some(client_secret.into());
        self
    }

    pub fn redirect_url(mut self, redirect_url: impl Into<String>) -> Self {
        self.redirect_url = Some(redirect_url.into());
        self
    }

    pub fn scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }

    pub fn scope(mut self, scope: impl Into<String>) -> Self {
        self.scopes.push(scope.into());
        self
    }

    pub fn state(mut self, state: impl Into<String>) -> Self {
        self.state = Some(state.into());
        self
    }

    /// Enable PKCE (Proof Key for Code Exchange)
    pub fn with_pkce(mut self) -> Self {
        self.use_pkce = true;
        self
    }

    pub fn build(self) -> Result<Driver> {
        let client_id = self
            .client_id
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| SocialiteError::InvalidConfig("client_id is required".to_string()))?;
        let client_secret = self.client_secret.ok_or_else(|| {
            SocialiteError::InvalidConfig("client_secret is required".to_string())
        })?;
        let redirect_url = self
            .redirect_url
            .ok_or_else(|| SocialiteError::InvalidConfig("redirect_url is required".to_string()))?;

        endpoint(&redirect_url)?;
        let [authorize, token, user] = self.endpoints.unwrap_or_else(|| {
            [
                self.provider.authorize_url(),
                self.provider.token_url(),
                self.provider.user_url(),
            ]
        });
        let authorize_url = endpoint(&authorize)?;
        let token_url = endpoint(&token)?;
        let user_url = endpoint(&user)?;
        let reserved = |key: &str| {
            matches!(
                key,
                "client_id"
                    | "redirect_uri"
                    | "response_type"
                    | "scope"
                    | "state"
                    | "code_challenge"
                    | "code_challenge_method"
                    | "request"
                    | "request_uri"
                    | "nonce"
            )
        };
        if authorize_url.query_pairs().any(|(name, _)| reserved(&name))
            || self.authorization_params.keys().any(|name| {
                name.is_empty()
                    || reserved(name)
                    || authorize_url
                        .query_pairs()
                        .any(|(existing, _)| existing == *name)
            })
        {
            return Err(SocialiteError::InvalidConfig(
                "Authorization endpoint or parameters override an OAuth field".into(),
            ));
        }
        if matches!(self.provider, Provider::Bitbucket | Provider::SlackBot)
            && client_secret.is_empty()
        {
            return Err(SocialiteError::InvalidConfig(
                "This provider requires a client secret".into(),
            ));
        }
        let use_pkce =
            self.use_pkce || matches!(self.provider, Provider::Twitter) || client_secret.is_empty();
        let uses_loopback = token_url.scheme() == "http"
            || user_url.scheme() == "http"
            || self
                .oidc
                .as_ref()
                .is_some_and(|oidc| oidc.registration().1.starts_with("http:"));
        let builder = rf_tls::http_client_builder()
            .map_err(|e| SocialiteError::InvalidConfig(e.to_string()))?;
        let builder = if uses_loopback {
            builder.no_proxy()
        } else {
            builder.https_only(true)
        };
        let client = builder
            .user_agent(concat!("rf-socialite/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| {
                SocialiteError::InvalidConfig("Could not configure OAuth transport".into())
            })?;

        Ok(Driver {
            provider: self.provider,
            authorize_url,
            token_url,
            user_url,
            authorization_params: self.authorization_params,
            oidc: self.oidc,
            client_id,
            client_secret,
            redirect_url,
            scopes: self.scopes,
            state: self.state,
            pkce: None,
            use_pkce,
            client,
        })
    }
}

/// Main Socialite facade
pub struct Socialite;

impl Socialite {
    /// Create a driver for the given provider
    pub fn driver(provider: Provider) -> DriverBuilder {
        Driver::new(provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_driver_builder() {
        let driver = Socialite::driver(Provider::GitHub)
            .client_id("test-id")
            .client_secret("test-secret")
            .redirect_url("http://localhost/callback")
            .build()
            .unwrap();

        assert_eq!(driver.client_id, "test-id");
        assert_eq!(driver.client_secret, "test-secret");
        assert_eq!(driver.redirect_url, "http://localhost/callback");
    }

    #[test]
    fn test_driver_builder_missing_config() {
        let result = Socialite::driver(Provider::GitHub)
            .client_id("test-id")
            .build();

        assert!(result.is_err());
    }

    #[test]
    fn test_redirect_url() {
        let mut driver = Socialite::driver(Provider::GitHub)
            .client_id("test-id")
            .client_secret("test-secret")
            .redirect_url("http://localhost/callback")
            .build()
            .unwrap();

        let url = driver.redirect().unwrap();
        assert!(url.contains("client_id=test-id"));
        assert!(url.contains("redirect_uri=http"));
    }

    #[test]
    fn test_custom_scopes() {
        let mut driver = Socialite::driver(Provider::GitHub)
            .client_id("test-id")
            .client_secret("test-secret")
            .redirect_url("http://localhost/callback")
            .scope("user:email")
            .scope("repo")
            .build()
            .unwrap();

        let url = driver.redirect().unwrap();
        assert!(url.contains("scope="));
    }
}
