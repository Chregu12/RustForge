//! Pusher broadcasting backend
//!
//! Pusher Channels is a hosted real-time messaging service with excellent scalability
//! and reliability. This backend integrates RustForge broadcasting with Pusher.
//!
//! # Features
//! - Pusher Channels HTTP API integration
//! - HMAC-SHA256 authentication
//! - Batch event sending
//! - Webhook verification
//! - Presence channel support
//! - Private channel authorization
//!
//! # Configuration
//!
//! ```toml
//! [broadcast.pusher]
//! app_id = "your-app-id"
//! key = "your-key"
//! secret = "your-secret"
//! cluster = "mt1"  # or your cluster
//! use_tls = true
//! ```
//!
//! # Usage
//!
//! ```no_run
//! use rf_broadcast::pusher::{PusherBroadcaster, PusherConfig};
//! use rf_broadcast::{Broadcaster, Channel, SimpleEvent};
//! use serde_json::json;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = PusherConfig {
//!     app_id: "123456".to_string(),
//!     key: "your-key".to_string(),
//!     secret: "your-secret".to_string(),
//!     cluster: "mt1".to_string(),
//!     use_tls: true,
//!     host: None,
//! };
//!
//! let broadcaster = PusherBroadcaster::new(config);
//!
//! let event = SimpleEvent::new(
//!     "user.created",
//!     json!({"name": "John", "email": "john@example.com"}),
//!     vec![Channel::public("users")],
//! );
//!
//! broadcaster.broadcast(&Channel::public("users"), &event).await?;
//! # Ok(())
//! # }
//! ```

use crate::pusher_signature::{channel_input, rest_input, sign, verify};
use crate::{
    BroadcastError, BroadcastResult, Broadcaster, Channel, ConnectionId, Event, PresenceInfo,
    UserId,
};
use async_trait::async_trait;
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// Pusher configuration
#[derive(Clone, Serialize, Deserialize)]
pub struct PusherConfig {
    /// Pusher app ID
    pub app_id: String,

    /// Pusher app key
    pub key: String,

    /// Pusher app secret
    pub secret: String,

    /// Pusher cluster (e.g., "mt1", "eu", "ap1")
    pub cluster: String,

    /// Use TLS (default: true)
    #[serde(default = "default_true")]
    pub use_tls: bool,

    /// Custom host (optional, overrides cluster)
    pub host: Option<String>,
}

fn default_true() -> bool {
    true
}

impl PusherConfig {
    /// Get API base URL
    pub fn base_url(&self) -> String {
        if let Some(host) = &self.host {
            format!("{}://{}", if self.use_tls { "https" } else { "http" }, host)
        } else {
            format!(
                "{}://api-{}.pusher.com",
                if self.use_tls { "https" } else { "http" },
                self.cluster
            )
        }
    }

    /// Get WebSocket base URL
    pub fn ws_url(&self) -> String {
        if let Some(host) = &self.host {
            format!("{}://{}", if self.use_tls { "wss" } else { "ws" }, host)
        } else {
            format!(
                "{}://ws-{}.pusher.com",
                if self.use_tls { "wss" } else { "ws" },
                self.cluster
            )
        }
    }
}

/// Pusher broadcaster
pub struct PusherBroadcaster {
    config: PusherConfig,
    client: reqwest::Client,
    #[cfg(feature = "encrypted-channels")]
    encryption_key: Option<crate::pusher_crypto::EncryptedChannelsKey>,
}

#[derive(Debug, Deserialize)]
pub struct PusherChannelListing {
    pub subscription_count: Option<u64>,
    pub user_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct PusherChannelInfo {
    pub occupied: bool,
    pub subscription_count: Option<u64>,
    pub user_count: Option<u64>,
}

impl std::fmt::Debug for PusherConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PusherConfig")
            .field("app_id", &self.app_id)
            .field("cluster", &self.cluster)
            .field("use_tls", &self.use_tls)
            .finish_non_exhaustive()
    }
}

impl PusherBroadcaster {
    /// Create a Pusher broadcaster with a reusable HTTPS-capable pool.
    pub fn new(config: PusherConfig) -> Self {
        Self::build(config, rf_tls::webpki_roots())
            .expect("initialize Pusher pure ML-KEM transport")
    }

    /// Use a private CA with a self-hosted Pusher/Reverb endpoint.
    pub fn with_private_roots(config: PusherConfig, pem: &[u8]) -> BroadcastResult<Self> {
        let roots = rf_tls::roots_from_pem(pem).map_err(|_| {
            BroadcastError::BackendError("Invalid Pusher private trust roots".into())
        })?;
        Self::build(config, roots)
    }

    fn build(config: PusherConfig, roots: rf_tls::rustls::RootCertStore) -> BroadcastResult<Self> {
        let builder = rf_tls::http_client_builder_with_roots(roots)
            .map_err(|_| {
                BroadcastError::BackendError("Could not configure pure ML-KEM for Pusher".into())
            })?
            .timeout(Duration::from_secs(10))
            .no_proxy()
            .retry(reqwest::retry::never());
        let client = builder.build().map_err(|_| {
            BroadcastError::BackendError("Could not initialize the Pusher transport".into())
        })?;
        Ok(Self {
            config,
            client,
            #[cfg(feature = "encrypted-channels")]
            encryption_key: None,
        })
    }

    /// Configure Pusher encrypted private channels with a base64 master key.
    #[cfg(feature = "encrypted-channels")]
    pub fn with_encryption_key(mut self, key: &str) -> BroadcastResult<Self> {
        self.encryption_key = Some(crate::pusher_crypto::EncryptedChannelsKey::from_base64(
            key,
        )?);
        Ok(self)
    }

    fn prepare_data(&self, channels: &[&str], data: String) -> BroadcastResult<String> {
        let Some(_channel) = channels
            .iter()
            .find(|channel| channel.starts_with("private-encrypted-"))
        else {
            return Ok(data);
        };
        if channels.len() != 1 {
            return Err(BroadcastError::InvalidChannel(
                "Encrypted events require exactly one channel".into(),
            ));
        }

        #[cfg(feature = "encrypted-channels")]
        if let Some(key) = &self.encryption_key {
            return key.channel_key(_channel)?.encrypt(&data);
        }
        Err(BroadcastError::AuthorizationFailed(
            "Encrypted Pusher publishing requires a channel key".into(),
        ))
    }

    /// Sign an encrypted private channel after validating app access.
    #[cfg(feature = "encrypted-channels")]
    pub fn authorize_encrypted_channel(
        &self,
        socket_id: &str,
        channel: &str,
    ) -> BroadcastResult<crate::reverb::ChannelAuthorization> {
        let key = self
            .encryption_key
            .as_ref()
            .ok_or_else(|| {
                BroadcastError::AuthorizationFailed(
                    "Encrypted Pusher authorization requires a channel key".into(),
                )
            })?
            .channel_key(channel)?;
        Ok(crate::reverb::ChannelAuthorization {
            auth: self.authorize_channel_data(socket_id, channel, None),
            channel_data: None,
            shared_secret: Some(key.to_base64()),
        })
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        mut params: BTreeMap<String, String>,
        body: Option<String>,
    ) -> BroadcastResult<T> {
        let mut url = Url::parse(&self.config.base_url())
            .map_err(|_| BroadcastError::BackendError("Invalid Pusher endpoint".into()))?;
        if !rf_tls::allows_http_endpoint(&url)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(BroadcastError::BackendError(
                "Pusher endpoint requires HTTPS".into(),
            ));
        }
        url.path_segments_mut()
            .map_err(|_| BroadcastError::BackendError("Invalid Pusher endpoint".into()))?
            .pop_if_empty()
            .extend(["apps", self.config.app_id.as_str()])
            .extend(path.iter().copied());
        params.insert("auth_key".into(), self.config.key.clone());
        params.insert(
            "auth_timestamp".into(),
            jiff::Timestamp::now().as_second().to_string(),
        );
        params.insert("auth_version".into(), "1.0".into());
        if let Some(body) = &body {
            params.insert("body_md5".into(), format!("{:x}", md5::compute(body)));
        }
        let signature = sign(
            &self.config.secret,
            &rest_input(method.as_str(), url.path(), &params),
        );
        params.insert("auth_signature".into(), signature);

        let mut request = self.client.request(method, url).query(&params);
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| BroadcastError::BackendError("Pusher HTTP request failed".into()))?;
        if !response.status().is_success() {
            return Err(BroadcastError::BackendError(format!(
                "Pusher HTTP status {}",
                response.status()
            )));
        }
        const LIMIT: usize = 1024 * 1024;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| BroadcastError::BackendError("Could not read Pusher response".into()))?
        {
            if chunk.len() > LIMIT - body.len() {
                return Err(BroadcastError::BackendError(
                    "Pusher response exceeds the size limit".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| BroadcastError::SerializationError("Invalid Pusher response".into()))
    }

    /// Trigger an event on one or more channels, optionally excluding a socket.
    pub async fn trigger(
        &self,
        channels: &[&str],
        event_name: &str,
        data: &serde_json::Value,
        except_socket: Option<&str>,
    ) -> BroadcastResult<()> {
        let mut body = serde_json::json!({
            "name": event_name,
            "channels": channels,
            "data": self.prepare_data(channels, data.to_string())?,
        });
        if let Some(id) = except_socket {
            body["socket_id"] = id.into();
        }
        self.request::<serde_json::Value>(
            Method::POST,
            &["events"],
            BTreeMap::new(),
            Some(body.to_string()),
        )
        .await?;
        Ok(())
    }

    /// Trigger batch events in order. When no event requests attributes,
    /// the hosted API can return an empty object.
    pub async fn trigger_batch(
        &self,
        mut events: Vec<PusherEvent>,
    ) -> BroadcastResult<PusherBatchResponse> {
        for event in &mut events {
            event.data = self.prepare_data(&[&event.channel], std::mem::take(&mut event.data))?;
        }
        let body = serde_json::json!({"batch": events});
        self.request(
            Method::POST,
            &["batch_events"],
            BTreeMap::new(),
            Some(body.to_string()),
        )
        .await
    }

    /// Inspect occupancy and, when requested, the provider's channel counters.
    pub async fn channel_info(
        &self,
        channel: &Channel,
        info: &[&str],
    ) -> BroadcastResult<PusherChannelInfo> {
        let mut params = BTreeMap::new();
        if !info.is_empty() {
            params.insert("info".into(), info.join(","));
        }
        self.request(
            Method::GET,
            &["channels", &wire_channel(channel)],
            params,
            None,
        )
        .await
    }

    /// List occupied channels, optionally restricted to a channel prefix.
    pub async fn channel_list(
        &self,
        prefix: Option<&str>,
        info: &[&str],
    ) -> BroadcastResult<BTreeMap<String, PusherChannelListing>> {
        #[derive(Deserialize)]
        struct Response {
            channels: BTreeMap<String, PusherChannelListing>,
        }

        let mut params = BTreeMap::new();
        if let Some(prefix) = prefix {
            params.insert("filter_by_prefix".into(), prefix.into());
        }
        if !info.is_empty() {
            params.insert("info".into(), info.join(","));
        }
        let response: Response = self
            .request(Method::GET, &["channels"], params, None)
            .await?;
        Ok(response.channels)
    }

    /// Count all connections using the Laravel Reverb connection endpoint.
    pub async fn connection_count(&self) -> BroadcastResult<u64> {
        #[derive(Deserialize)]
        struct Response {
            connections: u64,
        }
        let response: Response = self
            .request(Method::GET, &["connections"], BTreeMap::new(), None)
            .await?;
        Ok(response.connections)
    }

    /// List socket IDs using the self-hosted RustForge Reverb extension.
    /// Hosted Pusher Channels and upstream Laravel Reverb expose aggregate
    /// counts, and reject this extension endpoint.
    pub async fn socket_ids(&self, channel: &Channel) -> BroadcastResult<Vec<ConnectionId>> {
        #[derive(Deserialize)]
        struct Response {
            sockets: Vec<ConnectionId>,
        }
        let response: Response = self
            .request(
                Method::GET,
                &["channels", &wire_channel(channel), "sockets"],
                BTreeMap::new(),
                None,
            )
            .await?;
        Ok(response.sockets)
    }

    /// Sign a private or presence channel authorization.
    pub fn authorize_channel(
        &self,
        socket_id: &str,
        channel_name: &str,
        user_data: Option<&serde_json::Value>,
    ) -> String {
        let data = user_data.map(serde_json::Value::to_string);
        self.authorize_channel_data(socket_id, channel_name, data.as_deref())
    }

    /// Sign the exact channel_data string returned to a presence client.
    pub fn authorize_channel_data(
        &self,
        socket_id: &str,
        channel_name: &str,
        data: Option<&str>,
    ) -> String {
        let signature = sign(
            &self.config.secret,
            &channel_input(socket_id, channel_name, data),
        );
        format!("{}:{signature}", self.config.key)
    }

    /// Verify a webhook signature against the unmodified request body.
    pub fn verify_webhook(&self, signature: &str, body: &str) -> bool {
        verify(&self.config.secret, body, signature)
    }
}

fn wire_channel(channel: &Channel) -> std::borrow::Cow<'_, str> {
    match channel {
        Channel::Private(name) if !name.starts_with("private-") => format!("private-{name}").into(),
        Channel::Presence(name) if !name.starts_with("presence-") => {
            format!("presence-{name}").into()
        }
        _ => channel.name().into(),
    }
}

fn socket_query_unavailable() -> BroadcastError {
    BroadcastError::BackendError("Pusher does not expose individual channel sockets".into())
}

#[async_trait]
impl Broadcaster for PusherBroadcaster {
    async fn broadcast(&self, channel: &Channel, event: &dyn Event) -> BroadcastResult<()> {
        let encoded = event
            .to_json()
            .map_err(|error| BroadcastError::SerializationError(error.to_string()))?;
        let data = serde_json::from_str(&encoded)
            .map_err(|error| BroadcastError::SerializationError(error.to_string()))?;
        self.trigger(&[&wire_channel(channel)], event.event_name(), &data, None)
            .await
    }

    async fn subscribe(
        &self,
        _channel: &Channel,
        _connection_id: ConnectionId,
        _user_id: Option<UserId>,
    ) -> BroadcastResult<()> {
        Err(socket_query_unavailable())
    }

    async fn unsubscribe(
        &self,
        _channel: &Channel,
        _connection_id: &ConnectionId,
    ) -> BroadcastResult<()> {
        Err(socket_query_unavailable())
    }

    async fn connections(&self, channel: &Channel) -> BroadcastResult<Vec<ConnectionId>> {
        self.socket_ids(channel).await
    }

    async fn presence(&self, channel: &Channel) -> BroadcastResult<Vec<PresenceInfo>> {
        if !channel.is_presence() {
            return Err(BroadcastError::InvalidChannel(
                "Channel is not a presence channel".into(),
            ));
        }
        #[derive(Deserialize)]
        struct User {
            id: String,
        }
        #[derive(Deserialize)]
        struct Users {
            users: Vec<User>,
        }
        let users: Users = self
            .request(
                Method::GET,
                &["channels", &wire_channel(channel), "users"],
                BTreeMap::new(),
                None,
            )
            .await?;
        Ok(users
            .users
            .into_iter()
            .map(|user| PresenceInfo::new(user.id))
            .collect())
    }

    async fn is_subscribed(
        &self,
        channel: &Channel,
        connection_id: &ConnectionId,
    ) -> BroadcastResult<bool> {
        self.socket_ids(channel)
            .await
            .map(|sockets| sockets.contains(connection_id))
    }
}

/// Pusher event for batch sending
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PusherEvent {
    /// Channel name
    pub channel: String,

    /// Event name
    pub name: String,

    /// Event data (as JSON string)
    pub data: String,

    /// Socket ID to exclude (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_id: Option<String>,
}

/// Pusher batch response
#[derive(Debug, Deserialize)]
pub struct PusherBatchResponse {
    /// Batch status
    #[serde(default)]
    pub batch: Vec<PusherEventStatus>,
}

/// Status of individual event in batch
#[derive(Debug, Deserialize)]
pub struct PusherEventStatus {
    /// Success or error
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pusher_config() {
        let config = PusherConfig {
            app_id: "123456".to_string(),
            key: "test-key".to_string(),
            secret: "test-secret".to_string(),
            cluster: "mt1".to_string(),
            use_tls: true,
            host: None,
        };

        assert_eq!(config.app_id, "123456");
        assert_eq!(config.base_url(), "https://api-mt1.pusher.com");
        assert_eq!(config.ws_url(), "wss://ws-mt1.pusher.com");
    }

    #[test]
    fn test_pusher_config_custom_host() {
        let config = PusherConfig {
            app_id: "123456".to_string(),
            key: "test-key".to_string(),
            secret: "test-secret".to_string(),
            cluster: "mt1".to_string(),
            use_tls: true,
            host: Some("custom.pusher.com".to_string()),
        };

        assert_eq!(config.base_url(), "https://custom.pusher.com");
        assert_eq!(config.ws_url(), "wss://custom.pusher.com");
    }

    #[test]
    fn test_channel_authorization() {
        let config = PusherConfig {
            app_id: "123456".to_string(),
            key: "test-key".to_string(),
            secret: "test-secret".to_string(),
            cluster: "mt1".to_string(),
            use_tls: true,
            host: None,
        };

        let broadcaster = PusherBroadcaster::new(config);

        let auth = broadcaster.authorize_channel("123.456", "private-channel", None);
        assert!(auth.starts_with("test-key:"));
        assert!(auth.len() > 20);
    }

    #[test]
    fn test_webhook_verification() {
        let config = PusherConfig {
            app_id: "123456".to_string(),
            key: "test-key".to_string(),
            secret: "test-secret".to_string(),
            cluster: "mt1".to_string(),
            use_tls: true,
            host: None,
        };

        let broadcaster = PusherBroadcaster::new(config);

        // This would be a real signature from Pusher
        let body = r#"{"event":"user_created"}"#;

        // Generate signature
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;

        let mut mac = HmacSha256::new_from_slice(b"test-secret").unwrap();
        mac.update(body.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());

        assert!(broadcaster.verify_webhook(&signature, body));
        assert!(!broadcaster.verify_webhook("invalid", body));
    }
}
