//! Authenticated delivery event ingestion and recipient suppression.

use crate::{Address, Mail, MailError, Mailer};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

#[cfg(feature = "bounce-sql")]
mod sql;
#[cfg(feature = "bounce-sql")]
pub use sql::SqlBounceStore;

#[cfg(feature = "postmark")]
mod postmark;
#[cfg(feature = "postmark")]
pub use postmark::PostmarkBounceHandler;

#[cfg(feature = "sendgrid-bounce")]
mod sendgrid;
#[cfg(feature = "sendgrid-bounce")]
pub use sendgrid::{SendGridBounceHandler, SendGridBounceReport};

#[cfg(feature = "ses-bounce")]
mod ses;
#[cfg(feature = "ses-bounce")]
pub use ses::{SesBounceHandler, SesBounceReport};

const MAX_BODY: usize = 256 * 1024;
const FUTURE_SKEW_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BounceKind {
    Temporary,
    Permanent,
    Complaint,
}

/// Normalized delivery event. There is no message body or provider
/// authentication material.
#[derive(Clone, Serialize, Deserialize)]
pub struct BounceEvent {
    pub id: String,
    pub timestamp: f64,
    pub recipient: String,
    pub kind: BounceKind,
    pub message_id: Option<String>,
    pub smtp_code: Option<u16>,
    pub reason: Option<String>,
}

impl BounceEvent {
    /// A permanent SMTP bounce or spam complaint suppresses future mail.
    /// Temporary failures and permanent account/infrastructure failures are
    /// recorded without suppressing a mailbox.
    pub fn suppresses_recipient(&self) -> bool {
        match self.kind {
            BounceKind::Temporary => false,
            BounceKind::Permanent => {
                matches!(self.reason.as_deref(), Some("bounce" | "suppress-bounce"))
            }
            BounceKind::Complaint => true,
        }
    }
}

/// The disposition returned after persisting the webhook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BounceDisposition {
    Recorded,
    Duplicate,
    Ignored,
}

#[derive(Debug, thiserror::Error)]
pub enum BounceError {
    #[error("Invalid delivery webhook payload")]
    InvalidPayload,
    #[error("Delivery webhook authentication failed")]
    Authentication,
    #[error("Delivery webhook is outside its accepted time window")]
    Timestamp,
    #[error("Delivery webhook token was already used for a different event")]
    ReplayedToken,
    #[error("Could not access the delivery event store")]
    Storage,
    #[error("Invalid bounce handler configuration")]
    Configuration,
}

impl BounceError {
    /// Mailgun's webhook status convention. Transient store failures remain
    /// retryable. Rejected events receive 406.
    pub fn mailgun_status(&self) -> u16 {
        match self {
            Self::Storage | Self::Configuration => 503,
            _ => 406,
        }
    }
}

/// Implementations must persist a token and event atomically. Store the token
/// digest with its payload digest. Return [BounceError::ReplayedToken] for an
/// existing token with a different payload digest. Deduplicate events by
/// their provider-scoped ID and UTC date within this store's sending account.
#[async_trait]
pub trait BounceStore: Send + Sync {
    async fn record(
        &self,
        token_digest: &str,
        payload_digest: &str,
        event: Option<&BounceEvent>,
    ) -> Result<BounceDisposition, BounceError>;

    async fn is_suppressed(&self, recipient: &str) -> Result<bool, BounceError>;
}

/// Accepts signed Mailgun event webhooks for a single provider account.
pub struct MailgunBounceHandler {
    signing_key: Vec<u8>,
    max_age: Duration,
    store: Arc<dyn BounceStore>,
}

impl MailgunBounceHandler {
    /// Configure the **HTTP webhook signing key** and maximum accepted webhook
    /// age. Allow Mailgun's retry window if retries retain the initial timestamp.
    pub fn new(
        signing_key: impl AsRef<[u8]>,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
    ) -> Result<Self, BounceError> {
        let signing_key = signing_key.as_ref();
        if signing_key.is_empty() || max_age.is_zero() || max_age.as_secs() > i64::MAX as u64 {
            return Err(BounceError::Configuration);
        }
        Ok(Self {
            signing_key: signing_key.to_vec(),
            max_age,
            store,
        })
    }

    /// Authenticate and transactionally record an incoming JSON event.
    pub async fn handle(&self, body: &[u8]) -> Result<BounceDisposition, BounceError> {
        if body.len() > MAX_BODY {
            return Err(BounceError::InvalidPayload);
        }
        let body: Webhook =
            serde_json::from_slice(body).map_err(|_| BounceError::InvalidPayload)?;
        let signature = body.signature;
        self.verify(&signature, jiff::Timestamp::now().as_second())?;
        let token = hex::encode(Sha256::digest(signature.token.as_bytes()));
        let event_data =
            serde_json::to_vec(&body.event).map_err(|_| BounceError::InvalidPayload)?;
        let payload_digest = hex::encode(Sha256::digest(event_data));
        let event = Event::parse(body.event)?;
        self.store
            .record(&token, &payload_digest, event.as_ref())
            .await
    }

    fn verify(&self, signature: &WebhookSignature, now: i64) -> Result<(), BounceError> {
        let timestamp = match &signature.timestamp {
            Value::String(timestamp) => timestamp.to_owned(),
            Value::Number(timestamp) if timestamp.is_i64() => timestamp.to_string(),
            _ => return Err(BounceError::Authentication),
        };
        let signed_at: i64 = timestamp.parse().map_err(|_| BounceError::Authentication)?;
        let timestamp_age = now.saturating_sub(signed_at);
        if timestamp_age < -FUTURE_SKEW_SECS || timestamp_age > self.max_age.as_secs() as i64 {
            return Err(BounceError::Timestamp);
        }
        if signature.token.is_empty() || signature.token.len() > 256 {
            return Err(BounceError::Authentication);
        }
        let mut bytes = [0; 32];
        hex::decode_to_slice(&signature.signature, &mut bytes)
            .map_err(|_| BounceError::Authentication)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.signing_key)
            .expect("HMAC accepts keys of any size");
        mac.update(timestamp.as_bytes());
        mac.update(signature.token.as_bytes());
        mac.verify_slice(&bytes)
            .map_err(|_| BounceError::Authentication)
    }
}

/// An opt-in delivery policy for any [Mailer], including a notification mail
/// channel or queue worker. It checks every envelope recipient. A suppressed
/// address rejects the whole message before it reaches the underlying sender.
pub struct SuppressionMailer<M> {
    inner: M,
    store: Arc<dyn BounceStore>,
}

impl<M: Mailer> SuppressionMailer<M> {
    pub fn new(inner: M, store: Arc<dyn BounceStore>) -> Self {
        Self { inner, store }
    }
}

#[async_trait]
impl<M: Mailer> Mailer for SuppressionMailer<M> {
    async fn send(&self, mail: Mail) -> Result<(), MailError> {
        for recipient in mail.to.iter().chain(&mail.cc).chain(&mail.bcc) {
            let email = mailbox(&recipient.email)
                .ok_or_else(|| MailError::InvalidMessage("Invalid envelope recipient".into()))?;
            let suppressed = self.store.is_suppressed(&email).await.map_err(|_| {
                MailError::SendFailed("Could not check recipient suppression".into())
            })?;
            if suppressed {
                return Err(MailError::RecipientsSuppressed);
            }
        }
        self.inner.send(mail).await
    }
}

#[derive(Deserialize)]
struct Webhook {
    signature: WebhookSignature,
    #[serde(rename = "event-data")]
    event: Value,
}

#[derive(Deserialize)]
struct WebhookSignature {
    timestamp: Value,
    token: String,
    signature: String,
}

#[derive(Deserialize)]
struct Event {
    id: String,
    timestamp: f64,
    recipient: String,
    reason: Option<String>,
    message: Option<Message>,
    #[serde(rename = "delivery-status")]
    delivery_status: Option<DeliveryStatus>,
}

#[derive(Deserialize)]
struct Message {
    headers: Option<MessageHeaders>,
}

#[derive(Deserialize)]
struct MessageHeaders {
    #[serde(rename = "message-id")]
    message_id: Option<String>,
}

#[derive(Deserialize)]
struct DeliveryStatus {
    code: Option<u16>,
}

impl Event {
    fn parse(value: Value) -> Result<Option<BounceEvent>, BounceError> {
        let event_type = value
            .get("event")
            .and_then(Value::as_str)
            .ok_or(BounceError::InvalidPayload)?;
        let kind = match (event_type, value.get("severity").and_then(Value::as_str)) {
            ("failed", Some("temporary")) | ("temporary_fail", _) => BounceKind::Temporary,
            ("failed", Some("permanent")) | ("permanent_fail", _) => BounceKind::Permanent,
            ("complained", _) => BounceKind::Complaint,
            ("failed", _) => return Err(BounceError::InvalidPayload),
            _ => return Ok(None),
        };
        let event =
            serde_json::from_value::<Self>(value).map_err(|_| BounceError::InvalidPayload)?;
        if event.id.is_empty()
            || event.id.len() > 256
            || !(0.0..=253_402_300_799.0).contains(&event.timestamp)
        {
            return Err(BounceError::InvalidPayload);
        }
        let recipient = mailbox(&event.recipient).ok_or(BounceError::InvalidPayload)?;
        Ok(Some(BounceEvent {
            id: event.id,
            timestamp: event.timestamp,
            recipient,
            kind,
            message_id: event
                .message
                .and_then(|message| message.headers)
                .and_then(|headers| headers.message_id),
            smtp_code: event.delivery_status.and_then(|delivery| delivery.code),
            reason: event.reason,
        }))
    }
}

fn mailbox(address: &str) -> Option<String> {
    if address.len() > 254 || Address::new(address).validate().is_err() {
        return None;
    }
    let (local, host) = address.rsplit_once('@')?;
    Some(format!("{local}@{}", host.to_ascii_lowercase()))
}
