//! Verify Stripe snapshot events before decoding their API-version-specific objects.
//! Pass the original bytes and the single Stripe-Signature header from the request.
//! The caller is responsible for deduplicating event IDs when applying changes.

use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

const TOLERANCE_SECONDS: u64 = 300;
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("A Stripe webhook signing secret is required")]
    MissingSecret,
    #[error("Invalid or expired Stripe webhook signature")]
    InvalidSignature,
    #[error("Invalid Stripe snapshot event")]
    InvalidPayload,
    #[error("System clock unavailable")]
    Clock,
}

/// Signed event contents. The Stripe API version determines the shape of the object.
pub struct Event {
    pub id: String,
    pub event_type: String,
    pub created: Option<i64>,
    pub object: Value,
}

impl std::fmt::Debug for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Event")
            .field("id", &self.id)
            .field("event_type", &self.event_type)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Envelope {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    created: Option<i64>,
    data: Data,
}

#[derive(Deserialize)]
struct Data {
    object: serde_json::Map<String, Value>,
}

/// Accept any matching v1 signature during endpoint secret rotation.
/// The signing timestamp must be within five minutes of this host's clock.
pub fn verify(body: &[u8], signature: &str, secret: &str) -> Result<Event, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Clock)?
        .as_secs();
    verify_at(body, signature, secret, now)
}

fn verify_at(body: &[u8], header: &str, secret: &str, now: u64) -> Result<Event, Error> {
    if secret.is_empty() || secret.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::MissingSecret);
    }
    if body.len() > MAX_BYTES {
        return Err(Error::InvalidPayload);
    }
    if header.len() > 8192 {
        return Err(Error::InvalidSignature);
    }
    let fields = header
        .split(',')
        .filter_map(|field| field.trim().split_once('='));
    let mut times = fields
        .clone()
        .filter_map(|(key, value)| (key == "t").then_some(value));
    let raw_time = times.next().ok_or(Error::InvalidSignature)?;
    if times.next().is_some() || !raw_time.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidSignature);
    }
    let timestamp: u64 = raw_time.parse().map_err(|_| Error::InvalidSignature)?;
    if now.abs_diff(timestamp) > TOLERANCE_SECONDS {
        return Err(Error::InvalidSignature);
    }

    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| Error::MissingSecret)?;
    mac.update(raw_time.as_bytes());
    mac.update(b".");
    mac.update(body);
    let mut accepted = false;
    for (version, value) in fields {
        let mut candidate = [0; 32];
        if version == "v1" && hex::decode_to_slice(value, &mut candidate).is_ok() {
            accepted |= mac.clone().verify_slice(&candidate).is_ok();
        }
    }
    if !accepted {
        return Err(Error::InvalidSignature);
    }

    let event: Envelope = serde_json::from_slice(body).map_err(|_| Error::InvalidPayload)?;
    if !event.id.starts_with("evt_")
        || !(5..=255).contains(&event.id.len())
        || !event
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || event.event_type.is_empty()
        || event.event_type.len() > 255
        || !event
            .event_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::InvalidPayload);
    }
    Ok(Event {
        id: event.id,
        event_type: event.event_type,
        created: event.created,
        object: Value::Object(event.data.object),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const BODY:&[u8]=br#"{"id":"evt_42","type":"invoice.paid","data":{"object":{"email":"private@example.test"}}}"#;
    const SECRET: &str = "whsec_local_fixture";
    const NOW: u64 = 1_800_000_000;

    fn signature(body: &[u8]) -> String {
        let mut hmac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        hmac.update(format!("{NOW}.").as_bytes());
        hmac.update(body);
        format!("t={NOW},v1={}", hex::encode(hmac.finalize().into_bytes()))
    }

    #[test]
    fn raw_bytes_multiple_signatures_and_redacted_output() {
        let header = signature(BODY);
        for h in [
            header.clone(),
            format!("v0=discard, v1={}, {header}", "a".repeat(64)),
            format!("{header},v1={}", "b".repeat(64)),
        ] {
            let event = verify_at(BODY, &h, SECRET, NOW + 300).unwrap();
            assert_eq!(event.id, "evt_42");
            assert_eq!(event.object["email"], "private@example.test");
            assert!(!format!("{event:?}").contains("@example.test"));
        }
        let changed = [BODY, b" "].concat();
        assert!(verify_at(&changed, &header, SECRET, NOW).is_err());
        assert!(matches!(
            verify_at(b"{}", &signature(b"{}"), SECRET, NOW),
            Err(Error::InvalidPayload)
        ));
    }

    #[test]
    fn requires_one_fresh_timestamp_a_secret_and_a_matching_v1() {
        let header = signature(BODY);
        for h in [
            String::new(),
            format!("{header},t={NOW}"),
            header.replace("v1=", "v0="),
            format!("t={NOW},v1=00"),
        ] {
            assert!(verify_at(BODY, &h, SECRET, NOW).is_err());
        }
        for now in [NOW - 301, NOW + 301] {
            assert!(verify_at(BODY, &header, SECRET, now).is_err());
        }
        for secret in ["", " ", "whsec_other"] {
            assert!(verify_at(BODY, &header, secret, NOW).is_err());
        }
    }
}
