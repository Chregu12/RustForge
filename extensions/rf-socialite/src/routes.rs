//! OAuth2 route handlers
//!
//! For browser sign-in use [`redirect_to_provider_for_session`] and
//! [`handle_callback_for_session`] with the same server-side session ID.
//! Reuse one manager or its clones across requests.

use crate::manager::SocialiteManager;
use crate::state::{LoginBinding, StateManager};
use crate::{Driver, SocialiteError, User};
use serde::Deserialize;

/// Request to initiate OAuth flow
#[derive(Debug, Deserialize)]
pub struct AuthRequest {
    /// OAuth provider name
    pub provider: String,
}

/// OAuth callback parameters
#[derive(Deserialize)]
pub struct CallbackParams {
    /// A provider error response can omit the code.
    #[serde(default)]
    pub code: String,

    /// Optional on the wire. Both callback helpers reject missing state.
    pub state: Option<String>,

    /// Error from provider (if any)
    pub error: Option<String>,

    /// Error description
    pub error_description: Option<String>,
}

impl std::fmt::Debug for CallbackParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackParams").finish_non_exhaustive()
    }
}

/// Start a browser login with S256 PKCE. Supply the current session's
/// server-validated, unpredictable ID. Never read the binding from the
/// authorization response or send it as part of the redirect URL.
pub fn redirect_to_provider_for_session(
    manager: &SocialiteManager,
    provider: &str,
    session_id: &str,
) -> Result<String, SocialiteError> {
    start_login(manager, provider, Some(session_id), true)
}

/// Finish the matching browser login. A matching callback consumes its state
/// before code exchange, including on provider denial or a missing code.
pub async fn handle_callback_for_session(
    manager: &SocialiteManager,
    provider: &str,
    session_id: &str,
    params: CallbackParams,
) -> Result<User, SocialiteError> {
    let driver = callback_driver(manager, provider, Some(session_id), &params)?;
    driver.user_from_code(&params.code).await
}

/// Start a login without browser-session binding. Existing integrations must
/// independently bind the attempt to the browser. For new routes use
/// [`redirect_to_provider_for_session`].
pub fn redirect_to_provider(
    manager: &SocialiteManager,
    provider: &str,
    use_pkce: bool,
) -> Result<String, SocialiteError> {
    start_login(manager, provider, None, use_pkce)
}

/// Finish a login started by [`redirect_to_provider`]. This checks state
/// and provider only. Use [`handle_callback_for_session`] for a browser login.
pub async fn handle_callback(
    manager: &SocialiteManager,
    provider: &str,
    params: CallbackParams,
) -> Result<User, SocialiteError> {
    let driver = callback_driver(manager, provider, None, &params)?;
    driver.user_from_code(&params.code).await
}

fn start_login(
    manager: &SocialiteManager,
    provider: &str,
    session_id: Option<&str>,
    use_pkce: bool,
) -> Result<String, SocialiteError> {
    let builder = manager.driver(provider)?;
    let binding = LoginBinding::new(provider, session_id)?;
    let state = StateManager::generate_token();
    let builder = builder.state(state.clone());
    let builder = if use_pkce {
        builder.with_pkce()
    } else {
        builder
    };
    let (redirect, pkce) = builder.build()?.begin_login()?;
    manager.state_manager().store_login(state, binding, pkce)?;
    Ok(redirect)
}

fn callback_driver(
    manager: &SocialiteManager,
    provider: &str,
    session_id: Option<&str>,
    params: &CallbackParams,
) -> Result<Driver, SocialiteError> {
    // A 32-byte nonce without Base64 padding has 43 characters. Reject
    // missing or oversized input before looking up state under the lock.
    let state = params
        .state
        .as_deref()
        .filter(|value| value.len() == 43)
        .ok_or_else(|| SocialiteError::OAuthError("Invalid or expired OAuth state".into()))?;
    let binding = LoginBinding::new(provider, session_id)?;
    let pkce = manager.state_manager().take_login(state, &binding)?;
    if params.error.is_some() {
        return Err(SocialiteError::OAuthError(
            "Provider declined authorization".into(),
        ));
    }
    if params.code.trim().is_empty() {
        return Err(SocialiteError::OAuthError(
            "Missing authorization code".into(),
        ));
    }
    Ok(manager.driver(provider)?.build()?.resume_login(pkce))
}

/// Helper to generate OAuth routes for common web frameworks
pub struct RouteHelper;

impl RouteHelper {
    /// Get the authorization route path
    pub fn auth_path() -> &'static str {
        "/auth/{provider}"
    }

    /// Get the callback route path
    pub fn callback_path() -> &'static str {
        "/auth/{provider}/callback"
    }

    /// Generate callback URL for a provider
    pub fn callback_url(base_url: &str, provider: &str) -> String {
        format!(
            "{}/auth/{}/callback",
            base_url.trim_end_matches('/'),
            provider
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderConfig, SocialiteConfig};
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use sha2::{Digest, Sha256};
    use url::Url;

    fn manager() -> SocialiteManager {
        let config = SocialiteConfig::new()
            .with_github(ProviderConfig::new(
                "id",
                "secret",
                "https://app.invalid/github",
            ))
            .with_google(ProviderConfig::new(
                "id",
                "secret",
                "https://app.invalid/google",
            ));
        SocialiteManager::new(config)
    }

    fn query(url: &str, name: &str) -> Option<String> {
        Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    fn callback(url: &str) -> CallbackParams {
        CallbackParams {
            code: "test-code".into(),
            state: Some(query(url, "state").unwrap()),
            error: None,
            error_description: None,
        }
    }

    // Exercise the production code up to the exact form parameters used by
    // get_access_token. Never send the request to a provider.
    fn assert_pkce(driver: Driver, url: &str) {
        assert_eq!(query(url, "code_challenge_method").as_deref(), Some("S256"));
        assert!(query(url, "code_verifier").is_none());
        let params = driver.token_params("test-code").unwrap();
        let (_, verifier) = params
            .iter()
            .find(|(key, _)| *key == "code_verifier")
            .unwrap();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(query(url, "code_challenge"), Some(challenge));
    }

    #[test]
    fn overlapping_logins_keep_distinct_verifiers_in_reverse_callback_order() {
        let manager = manager();
        let first = redirect_to_provider_for_session(&manager, "github", "session-a").unwrap();
        let second = redirect_to_provider_for_session(&manager, "github", "session-a").unwrap();
        assert_ne!(query(&first, "state"), query(&second, "state"));
        assert_ne!(
            query(&first, "code_challenge"),
            query(&second, "code_challenge")
        );
        for url in [second, first] {
            assert!(!url.contains("session-a"));
            let params = callback(&url);
            let driver =
                callback_driver(&manager.clone(), "github", Some("session-a"), &params).unwrap();
            assert_pkce(driver, &url);
            assert!(callback_driver(&manager, "github", Some("session-a"), &params).is_err());
        }
    }

    #[test]
    fn callback_requires_the_original_manager_provider_and_browser() {
        let original = manager();
        assert!(redirect_to_provider_for_session(&original, "github", "  ").is_err());
        let url = redirect_to_provider_for_session(&original, "github", "browser-one").unwrap();
        let mut params = callback(&url);
        let state = params.state.take();
        assert!(callback_driver(&original, "github", Some("browser-one"), &params).is_err());
        params.state = Some("x".repeat(1024));
        assert!(callback_driver(&original, "github", Some("browser-one"), &params).is_err());
        params.state = state;
        assert!(!original.verify_state(params.state.as_deref().unwrap()));
        assert!(callback_driver(&manager(), "github", Some("browser-one"), &params).is_err());
        assert!(callback_driver(&original, "google", Some("browser-one"), &params).is_err());
        for session in [None, Some(""), Some("browser-two")] {
            assert!(callback_driver(&original, "github", session, &params).is_err());
        }
        let driver = callback_driver(&original, "github", Some("browser-one"), &params).unwrap();
        assert_pkce(driver, &url);
    }

    #[test]
    fn legacy_helpers_require_provider_state_and_preserve_the_pkce_setting() {
        let manager = manager();
        for use_pkce in [true, false] {
            let url = redirect_to_provider(&manager, "github", use_pkce).unwrap();
            let mut params = callback(&url);
            let state = params.state.take();
            for invalid in [None, Some(String::new()), Some(manager.generate_state())] {
                params.state = invalid;
                assert!(callback_driver(&manager, "github", None, &params).is_err());
            }
            params.state = state;
            assert!(callback_driver(&manager, "github", Some("browser"), &params).is_err());
            assert!(callback_driver(&manager, "google", None, &params).is_err());
            let driver = callback_driver(&manager, "github", None, &params).unwrap();
            if use_pkce {
                assert_pkce(driver, &url);
            } else {
                assert!(query(&url, "code_challenge").is_none());
                assert!(!driver
                    .token_params("test-code")
                    .unwrap()
                    .iter()
                    .any(|(key, _)| *key == "code_verifier"));
            }
            assert!(callback_driver(&manager, "github", None, &params).is_err());
        }
    }

    #[tokio::test]
    async fn provider_denial_and_missing_code_consume_the_attempt() {
        let manager = manager();
        let url = redirect_to_provider_for_session(&manager, "github", "session").unwrap();
        let params = callback(&url);
        let denial = serde_json::from_value(serde_json::json!({
            "error": "access_denied",
            "error_description": "untrusted message",
            "state": params.state,
        }))
        .unwrap();
        let error = handle_callback_for_session(&manager, "github", "session", denial)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("untrusted message"));
        assert!(callback_driver(&manager, "github", Some("session"), &params).is_err());

        let url = redirect_to_provider(&manager, "github", true).unwrap();
        let mut no_code = callback(&url);
        no_code.code.clear();
        assert!(handle_callback(&manager, "github", no_code).await.is_err());
        assert!(callback_driver(&manager, "github", None, &callback(&url)).is_err());
    }

    #[test]
    fn concurrent_callbacks_only_release_one_verifier() {
        let manager = manager();
        let url = redirect_to_provider_for_session(&manager, "github", "browser").unwrap();
        let params = callback(&url);
        let start = std::sync::Barrier::new(2);
        let claim = || {
            start.wait();
            callback_driver(&manager, "github", Some("browser"), &params).is_ok()
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(claim);
            let second = claim();
            assert_ne!(first.join().unwrap(), second);
        });
    }

    #[test]
    fn test_route_paths() {
        assert_eq!(RouteHelper::auth_path(), "/auth/{provider}");
        assert_eq!(RouteHelper::callback_path(), "/auth/{provider}/callback");
    }

    #[test]
    fn test_callback_url() {
        let url = RouteHelper::callback_url("http://localhost:8000", "github");
        assert_eq!(url, "http://localhost:8000/auth/github/callback");
    }

    #[test]
    fn test_callback_url_with_trailing_slash() {
        let url = RouteHelper::callback_url("http://localhost:8000/", "google");
        assert_eq!(url, "http://localhost:8000/auth/google/callback");
    }
}
