//! Signature verification for SendGrid's batched Email Event Webhook.

use super::{
    mailbox, BounceDisposition, BounceError, BounceEvent, BounceKind, BounceStore, FUTURE_SKEW_SECS,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use p256::{
    ecdsa::{signature::Verifier, Signature, VerifyingKey},
    pkcs8::DecodePublicKey,
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_BATCH_RECORDS: usize = 10_000;

/// A verified SendGrid delivery webhook for one account and verification key.
pub struct SendGridBounceHandler {
    key: VerifyingKey,
    max_age: Duration,
    store: Arc<dyn BounceStore>,
}

/// Completed atomic writes in this authenticated webhook delivery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendGridBounceReport {
    pub recorded: usize,
    pub duplicate: usize,
    pub ignored: usize,
}

impl SendGridBounceHandler {
    /// Accept the base64-encoded SPKI verification key from SendGrid's
    /// webhook settings. Select an age that allows the provider retry window.
    pub fn new(
        verification_key: &str,
        max_age: Duration,
        store: Arc<dyn BounceStore>,
    ) -> Result<Self, BounceError> {
        if verification_key.len() > 2048 || max_age.is_zero() || max_age.as_secs() > i64::MAX as u64
        {
            return Err(BounceError::Configuration);
        }
        let key = STANDARD
            .decode(verification_key.trim())
            .ok()
            .and_then(|der| VerifyingKey::from_public_key_der(&der).ok())
            .ok_or(BounceError::Configuration)?;
        Ok(Self {
            key,
            max_age,
            store,
        })
    }

    /// Verify the raw bytes and the two SendGrid event webhook headers.
    /// Only normalized event fields are passed to the suppression store.
    pub async fn handle(
        &self,
        timestamp_header: &str,
        signature_header: &str,
        body: &[u8],
    ) -> Result<SendGridBounceReport, BounceError> {
        if body.len() > MAX_BATCH_BYTES {
            return Err(BounceError::InvalidPayload);
        }
        self.verify(timestamp_header, signature_header, body)?;
        let batch: Vec<Value> =
            serde_json::from_slice(body).map_err(|_| BounceError::InvalidPayload)?;
        if batch.len() > MAX_BATCH_RECORDS {
            return Err(BounceError::InvalidPayload);
        }
        let events = batch
            .into_iter()
            .map(Delivery::normalize)
            .collect::<Result<Vec<_>, _>>()?;
        let mut report = SendGridBounceReport::default();
        for event in events {
            let Some(event) = event else {
                report.ignored += 1;
                continue;
            };
            let receipt = hex::encode(Sha256::digest(event.id.as_bytes()));
            let digest = hex::encode(Sha256::digest(
                serde_json::to_vec(&event).map_err(|_| BounceError::InvalidPayload)?,
            ));
            match self.store.record(&receipt, &digest, Some(&event)).await? {
                BounceDisposition::Recorded => report.recorded += 1,
                BounceDisposition::Duplicate => report.duplicate += 1,
                BounceDisposition::Ignored => report.ignored += 1,
            }
        }
        Ok(report)
    }

    fn verify(&self, timestamp: &str, signature: &str, body: &[u8]) -> Result<(), BounceError> {
        if timestamp.len() > 20
            || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
            || signature.len() > 256
        {
            return Err(BounceError::Authentication);
        }
        let signed_at: i64 = timestamp.parse().map_err(|_| BounceError::Authentication)?;
        let age = jiff::Timestamp::now().as_second().saturating_sub(signed_at);
        if age < -FUTURE_SKEW_SECS || age > self.max_age.as_secs() as i64 {
            return Err(BounceError::Timestamp);
        }
        let signature = STANDARD
            .decode(signature)
            .ok()
            .and_then(|der| Signature::from_der(&der).ok())
            .ok_or(BounceError::Authentication)?;
        let mut message = Vec::with_capacity(timestamp.len() + body.len());
        message.extend_from_slice(timestamp.as_bytes());
        message.extend_from_slice(body);
        self.key
            .verify(&message, &signature)
            .map_err(|_| BounceError::Authentication)
    }
}

impl BounceError {
    /// SendGrid retries deliveries that receive an unsuccessful response.
    pub fn sendgrid_status(&self) -> u16 {
        match self {
            Self::Storage | Self::Configuration => 503,
            Self::Authentication => 401,
            Self::ReplayedToken => 409,
            Self::Timestamp | Self::InvalidPayload => 400,
        }
    }
}

#[derive(Deserialize)]
struct Delivery {
    #[serde(rename = "sg_event_id")]
    id: String,
    #[serde(rename = "sg_message_id")]
    message_id: Option<String>,
    email: String,
    timestamp: i64,
    status: Option<String>,
}

impl Delivery {
    fn normalize(value: Value) -> Result<Option<BounceEvent>, BounceError> {
        let event = value
            .get("event")
            .and_then(Value::as_str)
            .ok_or(BounceError::InvalidPayload)?;
        let (kind, reason) = match (event, value.get("type").and_then(Value::as_str)) {
            ("bounce", Some("bounce")) => (BounceKind::Permanent, "bounce"),
            ("bounce", _) => (BounceKind::Temporary, "sendgrid-blocked"),
            ("deferred", _) => (BounceKind::Temporary, "sendgrid-deferred"),
            ("spamreport", _) => (BounceKind::Complaint, "complaint"),
            _ => return Ok(None),
        };
        let delivery: Self =
            serde_json::from_value(value).map_err(|_| BounceError::InvalidPayload)?;
        let recipient = mailbox(&delivery.email).ok_or(BounceError::InvalidPayload)?;
        if delivery.id.is_empty()
            || delivery.id.len() > 240
            || delivery
                .message_id
                .as_ref()
                .is_some_and(|id| id.len() > 512)
            || !(0..=253_402_300_799).contains(&delivery.timestamp)
        {
            return Err(BounceError::InvalidPayload);
        }
        let smtp_code = delivery
            .status
            .as_deref()
            .and_then(|status| status.parse::<u16>().ok())
            .filter(|status| (400..600).contains(status));
        Ok(Some(BounceEvent {
            id: format!("sendgrid:{}", delivery.id),
            timestamp: delivery.timestamp as f64,
            recipient,
            kind,
            message_id: delivery.message_id,
            smtp_code,
            reason: Some(reason.into()),
        }))
    }
}
