//! Pusher Channels and Laravel Reverb client for Rust applications.

use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use thiserror::Error;

pub mod auth;
pub mod channel;
mod connection;
pub mod connector;
pub mod presence;
pub mod pusher;

#[cfg(feature = "encrypted-channels")]
pub use auth::EncryptedAuth;
pub use auth::{AuthProvider, DefaultAuthProvider};
pub use channel::{Channel, ChannelType, PresenceChannel, PrivateChannel};
pub use connection::Echo;
pub use connector::{Connector, ConnectorConfig};
pub use presence::{PresenceMember, PresenceState};
pub use pusher::PusherProtocol;

/// Echo error types
#[derive(Debug, Error)]
pub enum EchoError {
    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Authentication error: {0}")]
    AuthError(String),

    #[error("Channel error: {0}")]
    ChannelError(String),

    #[error("WebSocket error: {0}")]
    WebSocketError(String),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("Timeout error: {0}")]
    Timeout(String),
}

pub type EchoResult<T> = Result<T, EchoError>;

/// Echo configuration
#[derive(Debug, Clone)]
pub struct EchoConfig {
    /// The broadcaster/connector to use
    pub broadcaster: Connector,
    /// Authentication endpoint for private/presence channels
    pub auth_endpoint: Option<String>,
    /// Additional headers for authentication requests
    pub auth_headers: HashMap<String, String>,
    /// CSRF token for authentication
    pub csrf_token: Option<String>,
    /// Namespace for events (prepended to event names)
    pub namespace: Option<String>,
    /// Auto-reconnect on disconnect
    pub auto_reconnect: bool,
    /// Reconnect delay in milliseconds
    pub reconnect_delay_ms: u64,
    /// Maximum reconnect attempts
    pub max_reconnect_attempts: u32,
}

impl Default for EchoConfig {
    fn default() -> Self {
        Self {
            broadcaster: Connector::Pusher {
                key: String::new(),
                cluster: "mt1".to_string(),
            },
            auth_endpoint: Some("/broadcasting/auth".to_string()),
            auth_headers: HashMap::new(),
            csrf_token: None,
            namespace: None,
            auto_reconnect: true,
            reconnect_delay_ms: 1000,
            max_reconnect_attempts: 10,
        }
    }
}

/// Event data received from the server
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    /// Event name
    pub event: String,
    /// Channel name
    pub channel: Option<String>,
    /// Event data
    pub data: serde_json::Value,
}

/// Event handler callback type
pub type EventHandler = Arc<dyn Fn(Event) + Send + Sync>;

/// Presence event handler callback type
pub type PresenceHandler = Arc<dyn Fn(Vec<PresenceMember>) + Send + Sync>;

/// Single presence member handler callback type
pub type MemberHandler = Arc<dyn Fn(PresenceMember) + Send + Sync>;
