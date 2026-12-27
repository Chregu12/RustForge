//! HTTP Basic-authenticated Postmark bounce and spam complaint webhooks.

use super::{
    mailbox, BounceDisposition, BounceError, BounceEvent, BounceKind, BounceStore,
    FUTURE_SKEW_SECS, MAX_BODY,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

/// An authenticated endpoint for one Postmark server and message stream.
pub struct PostmarkBounceHandler {
    server_id: u64,
    stream: String,
    verifier: [u8; 32],
    max_age: Duration,
    store: Arc<dyn BounceStore>,
}

impl PostmarkBounceHandler {
    /// Configure the webhook's Basic username and a dedicated random password.
    /// Pass the same credentials to Postmark over HTTPS. Accept an age long
    /// enough to cover Postmark's retry window.
    pub fn new(
        server_id: u64,
        stream: impl Into<String>,
        username: &str,
        password: &str,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
    ) -> Result<Self, BounceError> {
        let stream = stream.into();
        if server_id == 0
            || stream.is_empty()
            || stream.len() > 128
            || !stream.bytes().all(|byte| byte.is_ascii_graphic())
            || username.contains(':')
            || !valid_credential(username.as_bytes())
            || !valid_credential(password.as_bytes())
            || max_age.is_zero()
            || max_age.as_secs() > i64::MAX as u64
        {
            return Err(BounceError::Configuration);
        }
        let verifier = credential_mac(username.as_bytes(), password.as_bytes())
            .finalize()
            .into_bytes()
            .into();
        Ok(Self {
            server_id,
            stream,
            verifier,
            max_age,
            store,
        })
    }

    /// Verify the authorization header before parsing or recording the event.
    pub async fn handle(
        &self,
        authorization: Option<&str>,
        body: &[u8],
    ) -> Result<BounceDisposition, BounceError> {
        self.authenticate(authorization)?;
        if body.len() > MAX_BODY {
            return Err(BounceError::InvalidPayload);
        }
        let payload: Value =
            serde_json::from_slice(body).map_err(|_| BounceError::InvalidPayload)?;
        let record = payload
            .get("RecordType")
            .and_then(Value::as_str)
            .ok_or(BounceError::InvalidPayload)?;
        if !matches!(record, "Bounce" | "SpamComplaint") {
            return Ok(BounceDisposition::Ignored);
        }
        let provider: PostmarkEvent =
            serde_json::from_value(payload).map_err(|_| BounceError::InvalidPayload)?;
        if provider.server_id != self.server_id || provider.stream != self.stream {
            return Err(BounceError::Authentication);
        }
        let event = self.normalize(provider, chrono::Utc::now().timestamp())?;
        let receipt = hex::encode(Sha256::digest(event.id.as_bytes()));
        let digest = hex::encode(Sha256::digest(
            serde_json::to_vec(&event).map_err(|_| BounceError::InvalidPayload)?,
        ));
        self.store.record(&receipt, &digest, Some(&event)).await
    }

    fn normalize(&self, event: PostmarkEvent, now: i64) -> Result<BounceEvent, BounceError> {
        let date = chrono::DateTime::parse_from_rfc3339(&event.bounced_at)
            .map_err(|_| BounceError::InvalidPayload)?;
        let timestamp = date.timestamp();
        let age = now.saturating_sub(timestamp);
        if age < -FUTURE_SKEW_SECS || age > self.max_age.as_secs() as i64 {
            return Err(BounceError::Timestamp);
        }
        let recipient = mailbox(&event.email).ok_or(BounceError::InvalidPayload)?;
        if event.id == 0 || event.message_id.is_empty() || event.message_id.len() > 256 {
            return Err(BounceError::InvalidPayload);
        }

        let (kind, reason) = match (event.record.as_str(), event.type_code) {
            ("SpamComplaint", 100_001) => (BounceKind::Complaint, "complaint".into()),
            ("SpamComplaint", _) => return Err(BounceError::InvalidPayload),
            ("Bounce", 1) => (BounceKind::Permanent, "bounce".into()),
            (_, code) if code > 0 => (BounceKind::Temporary, format!("postmark-type-{code}")),
            _ => return Err(BounceError::InvalidPayload),
        };
        Ok(BounceEvent {
            id: format!("postmark:{}:{}:{}", self.server_id, self.stream, event.id),
            timestamp: timestamp as f64 + f64::from(date.timestamp_subsec_nanos()) / 1e9,
            recipient,
            kind,
            message_id: Some(event.message_id),
            smtp_code: None,
            reason: Some(reason),
        })
    }

    fn authenticate(&self, header: Option<&str>) -> Result<(), BounceError> {
        let (_, encoded) = header
            .filter(|value| value.len() <= 4096)
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            .ok_or(BounceError::Authentication)?;
        let decoded = STANDARD
            .decode(encoded)
            .map_err(|_| BounceError::Authentication)?;
        let colon = decoded
            .iter()
            .position(|byte| *byte == b':')
            .ok_or(BounceError::Authentication)?;
        let (username, rest) = decoded.split_at(colon);
        let password = &rest[1..];
        if !valid_credential(username) || !valid_credential(password) {
            return Err(BounceError::Authentication);
        }
        credential_mac(username, password)
            .verify_slice(&self.verifier)
            .map_err(|_| BounceError::Authentication)
    }
}

impl BounceError {
    /// Postmark acknowledges webhook deliveries with HTTP 200.
    pub fn postmark_status(&self) -> u16 {
        match self {
            Self::Storage | Self::Configuration => 503,
            Self::Authentication => 401,
            Self::ReplayedToken => 409,
            Self::Timestamp | Self::InvalidPayload => 400,
        }
    }
}

fn credential_mac(username: &[u8], password: &[u8]) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(password).expect("HMAC supports all password lengths");
    mac.update(username);
    mac
}

fn valid_credential(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= 1024 && bytes.iter().all(u8::is_ascii_graphic)
}

#[derive(Deserialize)]
struct PostmarkEvent {
    #[serde(rename = "ID")]
    id: u64,
    #[serde(rename = "ServerID")]
    server_id: u64,
    #[serde(rename = "MessageStream")]
    stream: String,
    #[serde(rename = "RecordType")]
    record: String,
    #[serde(rename = "TypeCode")]
    type_code: u32,
    #[serde(rename = "Email")]
    email: String,
    #[serde(rename = "MessageID")]
    message_id: String,
    #[serde(rename = "BouncedAt")]
    bounced_at: String,
}
