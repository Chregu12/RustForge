//! GitHub OAuth identity verification for public issue-comment account linking.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{Method, Url};
use sha2::{Digest, Sha256};

use super::{bounded_json, valid_github_segment, AdapterError, PlatformHttp};

/// Application-owned GitHub OAuth configuration. The OAuth access token is
/// used only to read the user's immutable numeric ID.
pub struct GitHubIdentity {
    pub(in crate::conversation::converse) repository: String,
    pub(in crate::conversation::converse) client_id: String,
    client_secret: String,
    pub(in crate::conversation::converse) redirect_uri: Url,
    oauth: PlatformHttp,
    api: PlatformHttp,
}

impl GitHubIdentity {
    pub fn new(
        repository: &str,
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
    ) -> Result<Self, AdapterError> {
        if !repository
            .split_once('/')
            .is_some_and(|(owner, repo)| valid_github_segment(owner) && valid_github_segment(repo))
            || client_id.is_empty()
            || client_id.len() > 256
            || client_secret.is_empty()
            || client_secret.len() > 4096
        {
            return Err(AdapterError::Invalid);
        }
        let redirect_uri = PlatformHttp::parse_url(redirect_uri)?;
        if redirect_uri.scheme() != "https" {
            return Err(AdapterError::Invalid);
        }
        Ok(Self {
            repository: repository.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            redirect_uri,
            oauth: PlatformHttp::new("https://github.com/login/oauth")?,
            api: PlatformHttp::new("https://api.github.com")?,
        })
    }

    /// Replace the OAuth and REST origins using explicit loopback test servers.
    pub fn with_loopback_fixture(mut self, oauth: &str, api: &str) -> Result<Self, AdapterError> {
        let oauth = PlatformHttp::new(oauth)?;
        let api = PlatformHttp::new(api)?;
        if ![&oauth.base, &api.base]
            .into_iter()
            .all(|url| url.scheme() == "http")
        {
            return Err(AdapterError::Invalid);
        }
        self.oauth = oauth;
        self.api = api;
        Ok(self)
    }

    pub(in crate::conversation::converse) fn authorization_url(
        &self,
        state: &str,
        verifier: &str,
    ) -> Result<Url, AdapterError> {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = self
            .oauth
            .request(Method::GET, &["authorize"])?
            .build()
            .map_err(|_| AdapterError::Invalid)?
            .url()
            .clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", self.redirect_uri.as_str())
            .append_pair("state", state)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge);
        Ok(url)
    }

    pub(in crate::conversation::converse) async fn identify(
        &self,
        code: &str,
        verifier: &str,
    ) -> Result<u64, AdapterError> {
        let token = bounded_json(
            self.oauth
                .post(&["access_token"])?
                .header("accept", "application/json")
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("client_secret", self.client_secret.as_str()),
                    ("redirect_uri", self.redirect_uri.as_str()),
                    ("code", code),
                    ("code_verifier", verifier),
                ]),
            32 * 1024,
        )
        .await?;
        if !token["token_type"]
            .as_str()
            .is_some_and(|value| value.eq_ignore_ascii_case("bearer"))
        {
            return Err(AdapterError::Delivery);
        }
        let token = token["access_token"]
            .as_str()
            .filter(|value| !value.is_empty() && value.len() <= 4096)
            .ok_or(AdapterError::Delivery)?;
        bounded_json(
            self.api
                .request(Method::GET, &["user"])?
                .header("accept", "application/vnd.github+json")
                .header("user-agent", "RustForge-Converse")
                .bearer_auth(token),
            64 * 1024,
        )
        .await?["id"]
            .as_u64()
            .filter(|id| *id != 0)
            .ok_or(AdapterError::Delivery)
    }
}
