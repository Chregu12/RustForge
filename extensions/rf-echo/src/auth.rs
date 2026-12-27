//! Authentication for private and presence channels

use crate::{EchoError, EchoResult};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{collections::HashMap, time::Duration};

/// Authentication provider trait
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Authenticate a channel subscription
    async fn authenticate(&self, channel: &str, socket_id: &str) -> EchoResult<String>;

    /// Request the signature and channel-specific SecretBox key for an encrypted
    /// private subscription. The key remains on the HTTP authorization leg.
    #[cfg(feature = "encrypted-channels")]
    async fn authenticate_encrypted(
        &self,
        _channel: &str,
        _socket_id: &str,
    ) -> EchoResult<EncryptedAuth> {
        Err(EchoError::AuthError(
            "Encrypted channel authorization is unavailable".into(),
        ))
    }

    /// Authenticate with user data (for presence channels)
    async fn authenticate_presence(
        &self,
        channel: &str,
        socket_id: &str,
        user_info: &PresenceUserInfo,
    ) -> EchoResult<PresenceAuth>;
}

/// User info for presence channels
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PresenceUserInfo {
    pub user_id: String,
    pub user_info: serde_json::Value,
}

/// Authentication response for presence channels
#[derive(Debug, Clone)]
pub struct PresenceAuth {
    pub auth: String,
    pub channel_data: String,
}

#[cfg(feature = "encrypted-channels")]
pub struct EncryptedAuth {
    pub auth: String,
    pub key: rf_broadcast::pusher_crypto::ChannelKey,
}

/// Default HTTP-based authentication provider
pub struct DefaultAuthProvider {
    auth_endpoint: Option<String>,
    headers: HashMap<String, String>,
    csrf_token: Option<String>,
    client: reqwest::Client,
}

impl DefaultAuthProvider {
    pub fn new(
        auth_endpoint: Option<String>,
        headers: HashMap<String, String>,
        csrf_token: Option<String>,
    ) -> Self {
        Self::with_roots(auth_endpoint, headers, csrf_token, rf_tls::webpki_roots())
            .expect("initialize Echo authorization transport")
    }

    pub(crate) fn with_roots(
        auth_endpoint: Option<String>,
        headers: HashMap<String, String>,
        csrf_token: Option<String>,
        roots: rf_tls::rustls::RootCertStore,
    ) -> EchoResult<Self> {
        let builder = rf_tls::http_client_builder_with_roots(roots)
            .map_err(|_| {
                EchoError::ConfigError(
                    "Could not configure pure ML-KEM for Echo authorization".into(),
                )
            })?
            .timeout(Duration::from_secs(10))
            .no_proxy();
        let client = builder.build().map_err(|_| {
            EchoError::ConfigError("Could not initialize Echo authorization transport".into())
        })?;
        Ok(Self {
            auth_endpoint,
            headers,
            csrf_token,
            client,
        })
    }
    async fn proof(&self, channel: &str, socket_id: &str) -> EchoResult<AuthResponse> {
        let endpoint = self
            .auth_endpoint
            .as_ref()
            .ok_or_else(|| EchoError::AuthError("No auth endpoint configured".into()))?;
        let endpoint = reqwest::Url::parse(endpoint)
            .map_err(|_| EchoError::AuthError("Invalid Echo authorization endpoint".into()))?;
        if !rf_tls::allows_http_endpoint(&endpoint)
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(EchoError::AuthError(
                "Echo authorization requires HTTPS".into(),
            ));
        }
        let mut request = self
            .client
            .post(endpoint)
            .form(&[("socket_id", socket_id), ("channel_name", channel)]);
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if let Some(token) = &self.csrf_token {
            request = request.header("X-CSRF-TOKEN", token);
        }

        let mut response = request
            .send()
            .await
            .map_err(|_| EchoError::AuthError("Authorization request failed".into()))?;
        if !response.status().is_success() {
            return Err(EchoError::AuthError(format!(
                "Authorization HTTP status {}",
                response.status()
            )));
        }

        let mut body = Vec::new();
        const LIMIT: usize = 32 * 1024;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| EchoError::AuthError("Could not read authorization response".into()))?
        {
            if chunk.len() > LIMIT - body.len() {
                return Err(EchoError::AuthError(
                    "Authorization response exceeds size limit".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| EchoError::AuthError("Invalid authorization response".into()))
    }
}

#[derive(serde::Deserialize)]
struct AuthResponse {
    auth: String,
    channel_data: Option<String>,
    #[cfg(feature = "encrypted-channels")]
    shared_secret: Option<String>,
}

#[async_trait]
impl AuthProvider for DefaultAuthProvider {
    async fn authenticate(&self, channel: &str, socket_id: &str) -> EchoResult<String> {
        self.proof(channel, socket_id)
            .await
            .map(|response| response.auth)
    }

    #[cfg(feature = "encrypted-channels")]
    async fn authenticate_encrypted(
        &self,
        channel: &str,
        socket_id: &str,
    ) -> EchoResult<EncryptedAuth> {
        let response = self.proof(channel, socket_id).await?;
        let secret = response.shared_secret.ok_or_else(|| {
            EchoError::AuthError("Authorization omitted the encrypted channel key".into())
        })?;
        let key =
            rf_broadcast::pusher_crypto::ChannelKey::from_base64_owned(secret).map_err(|_| {
                EchoError::AuthError("Authorization returned an invalid channel key".into())
            })?;
        Ok(EncryptedAuth {
            auth: response.auth,
            key,
        })
    }

    async fn authenticate_presence(
        &self,
        channel: &str,
        socket_id: &str,
        _user_info: &PresenceUserInfo,
    ) -> EchoResult<PresenceAuth> {
        let response = self.proof(channel, socket_id).await?;
        let channel_data = response.channel_data.ok_or_else(|| {
            EchoError::AuthError("Presence authorization omitted the channel identity".into())
        })?;
        Ok(PresenceAuth {
            auth: response.auth,
            channel_data,
        })
    }
}

/// Local authentication provider (for testing or self-hosted)
pub struct LocalAuthProvider {
    app_key: String,
    app_secret: String,
    #[cfg(feature = "encrypted-channels")]
    encryption_key: Option<rf_broadcast::pusher_crypto::EncryptedChannelsKey>,
}

impl LocalAuthProvider {
    pub fn new(app_key: impl Into<String>, app_secret: impl Into<String>) -> Self {
        Self {
            app_key: app_key.into(),
            app_secret: app_secret.into(),
            #[cfg(feature = "encrypted-channels")]
            encryption_key: None,
        }
    }

    /// Configure local fixtures with the same publisher encryption key.
    #[cfg(feature = "encrypted-channels")]
    pub fn with_encryption_key(mut self, key: &str) -> EchoResult<Self> {
        self.encryption_key = Some(
            rf_broadcast::pusher_crypto::EncryptedChannelsKey::from_base64(key)
                .map_err(|_| EchoError::ConfigError("Invalid Pusher encryption key".into()))?,
        );
        Ok(self)
    }

    /// Generate auth signature for private channel
    pub fn sign(&self, socket_id: &str, channel: &str) -> String {
        let string_to_sign = format!("{}:{}", socket_id, channel);

        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(self.app_secret.as_bytes())
            .expect("HMAC can take key of any size");
        mac.update(string_to_sign.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());

        format!("{}:{}", self.app_key, signature)
    }

    /// Generate auth signature for presence channel
    pub fn sign_presence(&self, socket_id: &str, channel: &str, channel_data: &str) -> String {
        let string_to_sign = format!("{}:{}:{}", socket_id, channel, channel_data);

        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(self.app_secret.as_bytes())
            .expect("HMAC can take key of any size");
        mac.update(string_to_sign.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());

        format!("{}:{}", self.app_key, signature)
    }
}

#[async_trait]
impl AuthProvider for LocalAuthProvider {
    async fn authenticate(&self, channel: &str, socket_id: &str) -> EchoResult<String> {
        Ok(self.sign(socket_id, channel))
    }

    #[cfg(feature = "encrypted-channels")]
    async fn authenticate_encrypted(
        &self,
        channel: &str,
        socket_id: &str,
    ) -> EchoResult<EncryptedAuth> {
        let key = self
            .encryption_key
            .as_ref()
            .ok_or_else(|| EchoError::AuthError("Missing local encryption key".into()))?
            .channel_key(channel)
            .map_err(|_| EchoError::AuthError("Invalid encrypted channel".into()))?;
        Ok(EncryptedAuth {
            auth: self.sign(socket_id, channel),
            key,
        })
    }

    async fn authenticate_presence(
        &self,
        channel: &str,
        socket_id: &str,
        user_info: &PresenceUserInfo,
    ) -> EchoResult<PresenceAuth> {
        let channel_data = serde_json::json!({
            "user_id": user_info.user_id,
            "user_info": user_info.user_info,
        })
        .to_string();

        let auth = self.sign_presence(socket_id, channel, &channel_data);

        Ok(PresenceAuth { auth, channel_data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_auth_provider_sign() {
        let provider = LocalAuthProvider::new("app-key", "secret");
        let auth = provider.sign("socket-id", "private-channel");
        assert!(auth.starts_with("app-key:"));
    }

    #[test]
    fn test_local_auth_provider_sign_presence() {
        let provider = LocalAuthProvider::new("app-key", "secret");
        let auth = provider.sign_presence("socket-id", "presence-channel", r#"{"user_id":"1"}"#);
        assert!(auth.starts_with("app-key:"));
    }
}
