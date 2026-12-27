//! Socialite manager for provider registration and management
//!
//! This module provides a centralized manager for OAuth2 providers,
//! similar to Laravel's Socialite facade.

use crate::config::{ProviderConfig, SocialiteConfig};
use crate::driver::{Driver, DriverBuilder, SocialiteError};
use crate::providers::{GenericProvider, Provider};
use crate::state::{SessionBinding, StateManager};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

/// Socialite manager
///
/// Keep a manager or its clones across redirect and callback requests.
/// Each new manager has an independent, bounded state store.
#[derive(Clone)]
pub struct SocialiteManager {
    config: Arc<SocialiteConfig>,
    state_manager: StateManager,
    generic: Arc<HashMap<String, (GenericProvider, ProviderConfig)>>,
    endpoints: Arc<HashMap<String, [String; 3]>>,
    registrations: Arc<HashMap<String, ProviderConfig>>,
    oidc: Arc<HashMap<String, crate::OpenIdValidation>>,
    session: Option<SessionBinding>,
}

impl SocialiteManager {
    /// Create a new Socialite manager
    pub fn new(config: SocialiteConfig) -> Self {
        Self {
            config: Arc::new(config),
            state_manager: StateManager::new(),
            generic: Arc::new(HashMap::new()),
            endpoints: Arc::new(HashMap::new()),
            registrations: Arc::new(HashMap::new()),
            oidc: Arc::new(HashMap::new()),
            session: None,
        }
    }

    /// Create from environment variables
    pub fn from_env() -> Self {
        let mut manager = Self::new(SocialiteConfig::from_env());
        for (provider, prefix) in [
            ("gitlab", "GITLAB"),
            ("bitbucket", "BITBUCKET"),
            ("linkedin-openid", "LINKEDIN_OPENID"),
            ("slack-openid", "SLACK_OPENID"),
            ("slack-bot", "SLACK_BOT"),
        ] {
            if let Ok(config) = ProviderConfig::from_env(prefix) {
                Arc::make_mut(&mut manager.registrations).insert(provider.into(), config);
            }
        }
        manager
    }

    /// Obtain a request-local view of a shared manager for a server-validated session.
    ///
    /// Pass the application's opaque session identifier after validating its cookie
    /// or session record. Reuse the same application manager at redirect and callback.
    pub fn for_session(&self, session_id: &str) -> Result<Self, SocialiteError> {
        if session_id.trim().is_empty() || session_id.len() > 1024 {
            return Err(SocialiteError::InvalidConfig(
                "A browser session is required".into(),
            ));
        }
        let mut manager = self.clone();
        manager.session = Some(Sha256::digest(session_id.as_bytes()).into());
        Ok(manager)
    }

    /// Use an explicitly configured in-process state store, for example with a shorter TTL.
    pub fn with_state_manager(mut self, state_manager: StateManager) -> Self {
        self.state_manager = state_manager;
        self
    }

    /// Register a trusted, application-configured Generic OAuth2 driver by name.
    pub fn with_generic_provider(
        mut self,
        mut provider: GenericProvider,
        config: ProviderConfig,
    ) -> Result<Self, SocialiteError> {
        let name = provider.name.to_ascii_lowercase();
        if name.is_empty()
            || name.len() > 50
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            || self.name_to_provider(&name).is_ok()
            || self.generic.contains_key(&name)
        {
            return Err(SocialiteError::InvalidConfig(
                "Invalid or duplicate provider name".into(),
            ));
        }
        provider.name = name.clone();
        Arc::make_mut(&mut self.generic).insert(name, (provider, config));
        Ok(self)
    }

    /// Install a registration for a built-in adapter, including adapters that
    /// are loaded from environment by `Self::from_env`.
    pub fn with_provider_config(
        mut self,
        provider: &str,
        config: ProviderConfig,
    ) -> Result<Self, SocialiteError> {
        let provider = provider.to_ascii_lowercase();
        self.name_to_provider(&provider)?;
        Arc::make_mut(&mut self.registrations).insert(provider, config);
        Ok(self)
    }

    pub fn with_openid_validation(
        mut self,
        provider: &str,
        config: crate::OpenIdValidation,
    ) -> Result<Self, SocialiteError> {
        self.driver(provider)?;
        Arc::make_mut(&mut self.oidc).insert(provider.to_ascii_lowercase(), config);
        Ok(self)
    }

    /// Override trusted endpoint URLs while retaining the built-in adapter.
    /// Useful for a self-hosted provider or a local test fixture.
    pub fn with_provider_endpoints(
        mut self,
        provider: &str,
        authorize: impl Into<String>,
        token: impl Into<String>,
        user_info: impl Into<String>,
    ) -> Result<Self, SocialiteError> {
        let provider = provider.to_ascii_lowercase();
        let endpoints = [authorize.into(), token.into(), user_info.into()];
        let [authorize, token, user_info] = &endpoints;
        self.driver(&provider)?
            .endpoints(authorize, token, user_info)
            .build()?;
        Arc::make_mut(&mut self.endpoints).insert(provider, endpoints);
        Ok(self)
    }

    pub(crate) fn session_binding(&self) -> Result<SessionBinding, SocialiteError> {
        self.session.ok_or_else(|| {
            SocialiteError::InvalidConfig(
                "Browser OAuth routes require a session-bound manager".into(),
            )
        })
    }

    /// Get a driver for the specified provider
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_socialite::manager::SocialiteManager;
    ///
    /// let manager = SocialiteManager::from_env();
    /// let driver = manager.driver("github").unwrap();
    /// ```
    pub fn driver(&self, name: &str) -> Result<DriverBuilder, SocialiteError> {
        let (provider, config) =
            if let Some((provider, config)) = self.generic.get(&name.to_ascii_lowercase()) {
                (Provider::Generic(provider.clone()), config)
            } else {
                let config = self
                    .registrations
                    .get(&name.to_ascii_lowercase())
                    .or_else(|| self.config.get_provider(name))
                    .ok_or_else(|| {
                        SocialiteError::InvalidConfig("OAuth provider is not configured".into())
                    })?;
                (self.name_to_provider(name)?, config)
            };

        let mut builder = Driver::new(provider)
            .client_id(&config.client_id)
            .client_secret(&config.client_secret)
            .redirect_url(&config.redirect_uri);

        if !config.scopes.is_empty() {
            builder = builder.scopes(config.scopes.clone());
        }
        if let Some([authorize, token, user_info]) = self.endpoints.get(&name.to_ascii_lowercase())
        {
            builder = builder.endpoints(authorize, token, user_info);
        }

        if let Some(oidc) = self.oidc.get(&name.to_ascii_lowercase()) {
            builder = builder.with_openid_validation(oidc.clone());
        }
        Ok(builder)
    }

    /// Get Google driver
    pub fn google(&self) -> Result<DriverBuilder, SocialiteError> {
        self.driver("google")
    }

    /// Get GitHub driver
    pub fn github(&self) -> Result<DriverBuilder, SocialiteError> {
        self.driver("github")
    }

    /// Get Facebook driver
    pub fn facebook(&self) -> Result<DriverBuilder, SocialiteError> {
        self.driver("facebook")
    }

    /// Get Twitter driver
    pub fn twitter(&self) -> Result<DriverBuilder, SocialiteError> {
        self.driver("twitter")
    }

    /// Get state manager
    pub fn state_manager(&self) -> &StateManager {
        &self.state_manager
    }

    /// Generate standalone state. Route callbacks require a provider-bound login.
    pub fn generate_state(&self) -> String {
        self.state_manager.generate()
    }

    /// Consume standalone state. This cannot consume state owned by route helpers.
    pub fn verify_state(&self, state: &str) -> bool {
        self.state_manager.verify(state)
    }

    /// Convert provider name to Provider enum
    fn name_to_provider(&self, name: &str) -> Result<Provider, SocialiteError> {
        match name.to_lowercase().as_str() {
            "google" => Ok(Provider::Google),
            "github" => Ok(Provider::GitHub),
            "facebook" => Ok(Provider::Facebook),
            "twitter" => Ok(Provider::Twitter),
            "gitlab" => Ok(Provider::GitLab),
            "bitbucket" => Ok(Provider::Bitbucket),
            "linkedin-openid" => Ok(Provider::LinkedInOpenId),
            "slack-openid" => Ok(Provider::SlackOpenId),
            "slack-bot" => Ok(Provider::SlackBot),
            _ => Err(SocialiteError::InvalidConfig(format!(
                "Unknown provider: {}",
                name
            ))),
        }
    }

    /// Get configuration
    pub fn config(&self) -> &SocialiteConfig {
        &self.config
    }
}

impl Default for SocialiteManager {
    fn default() -> Self {
        Self::from_env()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderConfig;

    #[test]
    fn test_manager_creation() {
        let config = SocialiteConfig::new();
        let manager = SocialiteManager::new(config);
        assert!(manager.config().google.is_none());
    }

    #[test]
    fn test_name_to_provider() {
        let manager = SocialiteManager::new(SocialiteConfig::new());
        assert!(manager.name_to_provider("google").is_ok());
        assert!(manager.name_to_provider("github").is_ok());
        assert!(manager.name_to_provider("invalid").is_err());
    }

    #[test]
    fn test_state_generation() {
        let manager = SocialiteManager::new(SocialiteConfig::new());
        let state = manager.generate_state();
        assert!(!state.is_empty());
    }

    #[test]
    fn test_state_verification() {
        let manager = SocialiteManager::new(SocialiteConfig::new());
        let state = manager.generate_state();
        assert!(manager.verify_state(&state));
        // Should be one-time use
        assert!(!manager.verify_state(&state));
    }

    #[test]
    fn test_driver_without_config() {
        let manager = SocialiteManager::new(SocialiteConfig::new());
        let result = manager.driver("google");
        assert!(result.is_err());
    }

    #[test]
    fn test_driver_with_config() {
        let config = SocialiteConfig::new().with_google(ProviderConfig::new("id", "secret", "uri"));
        let manager = SocialiteManager::new(config);
        let result = manager.driver("google");
        assert!(result.is_ok());
    }
}
