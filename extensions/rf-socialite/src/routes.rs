//! Framework-neutral OAuth browser route helpers.

use crate::{
    account_linking::{AccountLinker, SocialAccount, SocialAccountStore},
    manager::SocialiteManager,
    state::{BrowserFlow, FlowPurpose, StateManager},
    SocialiteError, TokenResponse, User,
};
use serde::Deserialize;

/// Request to initiate OAuth flow.
#[derive(Debug, Deserialize)]
pub struct AuthRequest {
    /// OAuth provider name
    pub provider: String,
}

/// OAuth callback parameters. An error callback may omit the code.
#[derive(Deserialize)]
pub struct CallbackParams {
    /// Authorization code from provider
    #[serde(default)]
    pub code: String,
    /// State parameter received from the provider
    pub state: Option<String>,
    /// Error from provider, if any
    pub error: Option<String>,
    /// Provider description. Browser helpers do not expose it in returned errors.
    pub error_description: Option<String>,
}

impl CallbackParams {
    /// Decode the callback query, rejecting repeated OAuth parameters.
    pub fn parse_query(query: &str) -> Result<Self, SocialiteError> {
        if query.len() > 16 * 1024 {
            return Err(invalid_callback());
        }
        let mut code = None;
        let mut state = None;
        let mut error = None;
        let mut error_description = None;
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            let target = match key.as_ref() {
                "code" => &mut code,
                "state" => &mut state,
                "error" => &mut error,
                "error_description" => &mut error_description,
                _ => continue,
            };
            if target.replace(value.into_owned()).is_some() {
                return Err(invalid_callback());
            }
        }
        Ok(Self {
            code: code.unwrap_or_default(),
            state,
            error,
            error_description,
        })
    }
}

impl std::fmt::Debug for CallbackParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackParams").finish_non_exhaustive()
    }
}

/// Begin a PKCE login bound to an existing authenticated browser session identifier.
pub fn redirect_to_provider_for_session(
    manager: &SocialiteManager,
    provider: &str,
    session_id: &str,
) -> Result<String, SocialiteError> {
    redirect_to_provider(&manager.for_session(session_id)?, provider, true)
}

/// Consume the matching browser login once, including on a provider denial.
pub async fn handle_callback_for_session(
    manager: &SocialiteManager,
    provider: &str,
    session_id: &str,
    params: CallbackParams,
) -> Result<User, SocialiteError> {
    handle_callback(&manager.for_session(session_id)?, provider, params).await
}

/// Generate a redirect to sign in through a provider. Use a session-bound manager.
pub fn redirect_to_provider(
    manager: &SocialiteManager,
    provider: &str,
    use_pkce: bool,
) -> Result<String, SocialiteError> {
    redirect(manager, provider, use_pkce, FlowPurpose::SignIn)
}

/// Verify and consume a sign-in flow before exchanging its authorization code.
pub async fn handle_callback(
    manager: &SocialiteManager,
    provider: &str,
    params: CallbackParams,
) -> Result<User, SocialiteError> {
    callback(manager, provider, params, |purpose| {
        purpose == FlowPurpose::SignIn
    })
    .await
    .map(|(user, _, _)| user)
}

/// Begin an explicit account link for the currently authenticated local user.
///
/// The application authenticates this user and protects the link initiation with
/// its own CSRF defense. Never use a user ID from request parameters.
pub fn redirect_to_link_account(
    manager: &SocialiteManager,
    provider: &str,
    local_user: i64,
    use_pkce: bool,
) -> Result<String, SocialiteError> {
    check_local_user(local_user)?;
    redirect(manager, provider, use_pkce, FlowPurpose::Link(local_user))
}

/// Complete an explicit link under the same session and the same authenticated user.
pub async fn handle_link_callback(
    manager: &SocialiteManager,
    provider: &str,
    params: CallbackParams,
    local_user: i64,
    store: &(impl SocialAccountStore + ?Sized),
) -> Result<SocialAccount, SocialiteError> {
    check_local_user(local_user)?;
    let (user, token, _) = callback(manager, provider, params, |purpose| {
        purpose == FlowPurpose::Link(local_user)
    })
    .await?;
    AccountLinker::default()
        .link_with_token(store, local_user, &user, Some(token))
        .await
}

/// Start a Slack workspace installation from a validated, session-bound manager.
pub fn redirect_to_install_slack_bot(manager: &SocialiteManager) -> Result<String, SocialiteError> {
    redirect(manager, "slack-bot", false, FlowPurpose::SignIn)
}

/// Complete a Slack bot installation once for the browser that started it.
pub async fn handle_slack_bot_installation(
    manager: &SocialiteManager,
    params: CallbackParams,
) -> Result<crate::SlackBotInstallation, SocialiteError> {
    let session = manager.session_binding()?;
    let state = params
        .state
        .as_deref()
        .filter(|s| s.len() == 43)
        .ok_or_else(invalid_callback)?;
    let (driver, _) = manager
        .state_manager()
        .consume_browser_flow(state, "slack-bot", session, |purpose| {
            purpose == FlowPurpose::SignIn
        })
        .ok_or_else(invalid_callback)?;
    exchange_slack_installation(driver, params).await
}

pub(crate) async fn exchange_slack_installation(
    driver: crate::Driver,
    params: CallbackParams,
) -> Result<crate::SlackBotInstallation, SocialiteError> {
    if params.error.is_some() {
        return Err(invalid_callback());
    }
    driver.install_slack_bot(&params.code).await
}

/// The successful result of a provider callback. Local session creation remains
/// the application's responsibility.
#[derive(Debug)]
pub enum CallbackOutcome {
    ProviderIdentity(Box<User>),
    AccountLinked(SocialAccount),
}

/// Complete either browser flow on the same registered callback URI.
///
/// The pending server-side flow determines the operation. Supply the currently
/// authenticated local user for a link, or `None` for an anonymous session.
/// A link cannot complete without the same authenticated owner.
pub async fn handle_browser_callback(
    manager: &SocialiteManager,
    provider: &str,
    params: CallbackParams,
    local_user: Option<i64>,
    store: &(impl SocialAccountStore + ?Sized),
) -> Result<CallbackOutcome, SocialiteError> {
    let (user, token, purpose) = callback(manager, provider, params, |purpose| match purpose {
        FlowPurpose::SignIn => true,
        FlowPurpose::Link(owner) => local_user == Some(owner),
    })
    .await?;
    complete_browser_flow(user, token, purpose, store).await
}

pub(crate) async fn complete_browser_flow(
    user: User,
    token: TokenResponse,
    purpose: FlowPurpose,
    store: &(impl SocialAccountStore + ?Sized),
) -> Result<CallbackOutcome, SocialiteError> {
    match purpose {
        FlowPurpose::SignIn => Ok(CallbackOutcome::ProviderIdentity(Box::new(user))),
        FlowPurpose::Link(owner) => AccountLinker::default()
            .link_with_token(store, owner, &user, Some(token))
            .await
            .map(CallbackOutcome::AccountLinked),
    }
}

fn redirect(
    manager: &SocialiteManager,
    provider: &str,
    use_pkce: bool,
    purpose: FlowPurpose,
) -> Result<String, SocialiteError> {
    let (state, url, flow) = prepare_redirect(manager, provider, use_pkce, purpose)?;
    manager.state_manager().store_browser_flow(state, flow)?;
    Ok(url)
}

pub(crate) fn prepare_redirect(
    manager: &SocialiteManager,
    provider: &str,
    use_pkce: bool,
    purpose: FlowPurpose,
) -> Result<(String, String, BrowserFlow), SocialiteError> {
    let session = manager.session_binding()?;
    let state = StateManager::generate_token();
    let mut builder = manager.driver(provider)?.state(state.clone());
    if use_pkce {
        builder = builder.with_pkce();
    }
    let mut driver = builder.build()?;
    let url = driver.redirect()?;
    Ok((
        state,
        url,
        BrowserFlow {
            provider: provider.to_ascii_lowercase(),
            session,
            purpose,
            driver,
        },
    ))
}

async fn callback(
    manager: &SocialiteManager,
    provider: &str,
    params: CallbackParams,
    accepts: impl FnOnce(FlowPurpose) -> bool,
) -> Result<(User, TokenResponse, FlowPurpose), SocialiteError> {
    let (driver, purpose) = consume_callback(manager, provider, &params, accepts)?;
    let (user, token) = exchange_callback(driver, params).await?;
    Ok((user, token, purpose))
}

fn consume_callback(
    manager: &SocialiteManager,
    provider: &str,
    params: &CallbackParams,
    accepts: impl FnOnce(FlowPurpose) -> bool,
) -> Result<(crate::Driver, FlowPurpose), SocialiteError> {
    let session = manager.session_binding()?;
    let state = params
        .state
        .as_deref()
        .filter(|s| s.len() == 43)
        .ok_or_else(invalid_callback)?;
    manager
        .state_manager()
        .consume_browser_flow(state, &provider.to_ascii_lowercase(), session, accepts)
        .ok_or_else(invalid_callback)
}

pub(crate) async fn exchange_callback(
    driver: crate::Driver,
    params: CallbackParams,
) -> Result<(User, TokenResponse), SocialiteError> {
    if params.error.is_some() {
        return Err(SocialiteError::OAuthError(
            "Provider authorization did not complete".into(),
        ));
    }
    driver.user_and_token_from_code(&params.code).await
}

pub(crate) fn check_local_user(user_id: i64) -> Result<(), SocialiteError> {
    if user_id <= 0 {
        return Err(SocialiteError::InvalidConfig(
            "An authenticated local user is required".into(),
        ));
    }
    Ok(())
}

pub(crate) fn invalid_callback() -> SocialiteError {
    SocialiteError::OAuthError("Invalid, expired, or already used OAuth callback".into())
}

/// Helper to generate OAuth routes for common web frameworks.
pub struct RouteHelper;

impl RouteHelper {
    pub fn auth_path() -> &'static str {
        "/auth/{provider}"
    }

    pub fn callback_path() -> &'static str {
        "/auth/{provider}/callback"
    }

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
    use crate::{Driver, ProviderConfig, SocialiteConfig};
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
    fn callback_driver(
        manager: &SocialiteManager,
        provider: &str,
        session_id: Option<&str>,
        params: &CallbackParams,
    ) -> Result<Driver, SocialiteError> {
        let browser = match session_id {
            Some(id) => manager.for_session(id)?,
            None => manager.clone(),
        };
        consume_callback(&browser, provider, params, |p| p == FlowPurpose::SignIn)
            .map(|(driver, _)| driver)
    }

    fn assert_pkce(driver: Driver, url: &str) {
        assert_eq!(query(url, "code_challenge_method").as_deref(), Some("S256"));
        assert!(query(url, "code_verifier").is_none());
        let params = driver.code_params("test-code").unwrap();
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
        assert!(redirect_to_provider(&manager, "github", true).is_err());
        let manager = manager.for_session("trusted-session").unwrap();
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
                    .code_params("test-code")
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

        let manager = manager.for_session("trusted-session").unwrap();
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
    fn route_paths_and_url() {
        assert_eq!(RouteHelper::auth_path(), "/auth/{provider}");
        assert_eq!(RouteHelper::callback_path(), "/auth/{provider}/callback");
        assert_eq!(
            RouteHelper::callback_url("http://localhost:8000/", "google"),
            "http://localhost:8000/auth/google/callback",
        );
    }

    #[test]
    fn callback_query_rejects_ambiguity_and_accepts_denials() {
        let denied = CallbackParams::parse_query("error=access_denied&state=same-session").unwrap();
        assert_eq!(denied.state.as_deref(), Some("same-session"));
        assert!(denied.code.is_empty());
        assert!(CallbackParams::parse_query("code=a&code=b&state=same-session").is_err());
    }
}
