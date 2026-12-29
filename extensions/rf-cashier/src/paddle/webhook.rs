//! Paddle Billing verification and typed snapshots.

use super::{invalid, validate_id, PaddleBilling, PaddleStatus};
use crate::{CashierError, CashierResult};
use axum::{
    body::Bytes,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode},
    routing::{post, MethodRouter},
};
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha256;
use std::sync::Arc;
use time::{OffsetDateTime, UtcOffset};

const MAX_BODY: usize = 2 * 1024 * 1024;
const SIGNATURE_TOLERANCE_SECONDS: u64 = 5;

impl PaddleBilling {
    /// Create a POST webhook handler using the secret of this Paddle notification
    /// destination. Mount one handler per secret, sharing the merchant namespace
    /// for destinations that receive events from the same Paddle account.
    pub fn webhook(&self, secret: &str) -> CashierResult<MethodRouter> {
        if secret.is_empty() || secret.bytes().any(|byte| !byte.is_ascii_graphic()) {
            return Err(CashierError::ConfigError(
                "Paddle webhook signing secret is required".into(),
            ));
        }
        let secret = Arc::<str>::from(secret);
        let store = self.clone();
        Ok(post(move |headers: HeaderMap, body: Bytes| {
            let (secret, store) = (secret.clone(), store.clone());
            async move {
                match handle(&store, &headers, &body, &secret).await {
                    Ok(()) => StatusCode::OK,
                    Err(
                        CashierError::InvalidWebhookSignature
                        | CashierError::InvalidWebhookPayload(_),
                    ) => StatusCode::BAD_REQUEST,
                    Err(_) => StatusCode::SERVICE_UNAVAILABLE,
                }
            }
        })
        .layer(DefaultBodyLimit::max(MAX_BODY)))
    }
}

async fn handle(
    store: &PaddleBilling,
    headers: &HeaderMap,
    body: &[u8],
    secret: &str,
) -> CashierResult<()> {
    let mut signatures = headers.get_all("paddle-signature").iter();
    let signature = signatures
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or(CashierError::InvalidWebhookSignature)?;
    if signatures.next().is_some() {
        return Err(CashierError::InvalidWebhookSignature);
    }
    let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp())
        .map_err(|_| CashierError::ConfigError("Paddle signing clock is unavailable".into()))?;
    verify(body, signature, secret, now)?;
    if let Some(event) = Event::parse(body)? {
        store.apply(event).await?;
    }
    Ok(())
}

fn verify(body: &[u8], header: &str, secret: &str, now: u64) -> CashierResult<()> {
    let bad = || CashierError::InvalidWebhookSignature;
    if header.len() > 8192 {
        return Err(bad());
    }

    let mut timestamp = None;
    let mut signatures = Vec::new();
    for field in header.split(';') {
        let (key, value) = field.trim().split_once('=').ok_or_else(bad)?;
        match key {
            "ts" if timestamp.is_some() || !value.bytes().all(|byte| byte.is_ascii_digit()) => {
                return Err(bad());
            }
            "ts" => timestamp = Some(value),
            "h1" => signatures.push(value),
            _ => (),
        }
    }

    let raw_timestamp = timestamp.ok_or_else(bad)?;
    let seconds: u64 = raw_timestamp.parse().map_err(|_| bad())?;
    if now.abs_diff(seconds) > SIGNATURE_TOLERANCE_SECONDS {
        return Err(bad());
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| bad())?;
    mac.update(raw_timestamp.as_bytes());
    mac.update(b":");
    mac.update(body);

    let mut matched = false;
    for signature in signatures {
        let mut expected = [0; 32];
        if hex::decode_to_slice(signature, &mut expected).is_ok() {
            matched |= mac.clone().verify_slice(&expected).is_ok();
        }
    }
    if !matched {
        return Err(bad());
    }
    Ok(())
}

#[derive(Deserialize)]
struct Envelope {
    event_id: String,
    event_type: String,
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    data: Value,
}

pub(super) struct Event {
    pub(super) id: String,
    pub(super) event_type: String,
    pub(super) occurred_at_ns: i64,
    pub(super) change: Change,
}

#[derive(Serialize)]
pub(super) enum Change {
    Subscription(SubscriptionChange),
    Transaction(TransactionChange),
}

impl Change {
    pub(super) fn object_id(&self) -> &str {
        match self {
            Self::Subscription(change) => &change.id,
            Self::Transaction(change) => &change.id,
        }
    }

    pub(super) fn customer_id(&self) -> &str {
        match self {
            Self::Subscription(change) => &change.customer_id,
            Self::Transaction(change) => &change.customer_id,
        }
    }
}

#[derive(Serialize)]
pub(super) struct SubscriptionChange {
    pub(super) id: String,
    pub(super) customer_id: String,
    pub(super) status: PaddleStatus,
    #[serde(serialize_with = "serialize_receipt_time")]
    pub(super) current_period_ends_at: Option<OffsetDateTime>,
    #[serde(serialize_with = "serialize_receipt_time")]
    pub(super) scheduled_cancellation_at: Option<OffsetDateTime>,
}

/// Keep the normalized timestamp bytes used to digest previously stored receipts.
fn serialize_receipt_time<S: serde::Serializer>(
    value: &Option<OffsetDateTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let Some(value) = value else {
        return serializer.serialize_none();
    };
    let date = value
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second]"
        ))
        .map_err(serde::ser::Error::custom)?;
    let nanos = value.nanosecond();
    let encoded = if nanos == 0 {
        format!("{date}Z")
    } else if nanos % 1_000_000 == 0 {
        format!("{date}.{:03}Z", nanos / 1_000_000)
    } else if nanos % 1_000 == 0 {
        format!("{date}.{:06}Z", nanos / 1_000)
    } else {
        format!("{date}.{nanos:09}Z")
    };
    serializer.serialize_some(&encoded)
}

fn receipt_utc(value: OffsetDateTime) -> CashierResult<OffsetDateTime> {
    value
        .checked_to_offset(UtcOffset::UTC)
        .ok_or_else(|| invalid("Invalid Paddle subscription time"))
}

#[derive(Serialize)]
pub(super) struct TransactionChange {
    pub(super) id: String,
    pub(super) customer_id: String,
    pub(super) subscription_id: Option<String>,
    pub(super) currency: String,
    pub(super) grand_total_minor: i64,
}

#[derive(Deserialize)]
struct SubscriptionPayload {
    id: String,
    customer_id: String,
    status: String,
    current_billing_period: Option<BillingPeriod>,
    scheduled_change: Option<ScheduledChange>,
}

#[derive(Deserialize)]
struct BillingPeriod {
    #[serde(with = "time::serde::rfc3339")]
    ends_at: OffsetDateTime,
}

#[derive(Deserialize)]
struct ScheduledChange {
    action: String,
    #[serde(with = "time::serde::rfc3339")]
    effective_at: OffsetDateTime,
}

#[derive(Deserialize)]
struct TransactionPayload {
    id: String,
    customer_id: String,
    subscription_id: Option<String>,
    status: String,
    currency_code: String,
    details: Details,
}

#[derive(Deserialize)]
struct Details {
    totals: Totals,
}

#[derive(Deserialize)]
struct Totals {
    grand_total: String,
    currency_code: String,
}

impl Event {
    fn parse(body: &[u8]) -> CashierResult<Option<Self>> {
        let envelope: Envelope =
            serde_json::from_slice(body).map_err(|_| invalid("Invalid Paddle event"))?;
        validate_id(&envelope.event_id, "evt_")?;
        let change = match envelope.event_type.as_str() {
            "subscription.created"
            | "subscription.updated"
            | "subscription.activated"
            | "subscription.canceled"
            | "subscription.paused"
            | "subscription.resumed"
            | "subscription.past_due"
            | "subscription.trialing"
            | "subscription.imported" => {
                Change::Subscription(SubscriptionChange::parse(envelope.data)?)
            }
            "transaction.completed" => {
                Change::Transaction(TransactionChange::parse(envelope.data)?)
            }
            _ => return Ok(None),
        };
        if let Change::Subscription(snapshot) = &change {
            let required_status = match envelope.event_type.as_str() {
                "subscription.activated" | "subscription.resumed" => Some(PaddleStatus::Active),
                "subscription.canceled" => Some(PaddleStatus::Canceled),
                "subscription.paused" => Some(PaddleStatus::Paused),
                "subscription.past_due" => Some(PaddleStatus::PastDue),
                "subscription.trialing" => Some(PaddleStatus::Trialing),
                _ => None,
            };
            if required_status.is_some_and(|status| snapshot.status != status) {
                return Err(invalid("Paddle event and subscription status disagree"));
            }
        }
        validate_id(change.customer_id(), "ctm_")?;
        let occurred_at_ns = i64::try_from(envelope.occurred_at.unix_timestamp_nanos())
            .map_err(|_| invalid("Invalid Paddle event occurrence time"))?;

        Ok(Some(Self {
            id: envelope.event_id,
            event_type: envelope.event_type,
            occurred_at_ns,
            change,
        }))
    }
}

impl SubscriptionChange {
    fn parse(data: Value) -> CashierResult<Self> {
        let payload: SubscriptionPayload = decode(data)?;
        validate_id(&payload.id, "sub_")?;
        Ok(Self {
            id: payload.id,
            customer_id: payload.customer_id,
            status: PaddleStatus::parse(&payload.status)?,
            current_period_ends_at: payload
                .current_billing_period
                .map(|period| receipt_utc(period.ends_at))
                .transpose()?,
            scheduled_cancellation_at: payload
                .scheduled_change
                .filter(|change| change.action == "cancel")
                .map(|change| receipt_utc(change.effective_at))
                .transpose()?,
        })
    }
}

impl TransactionChange {
    fn parse(data: Value) -> CashierResult<Self> {
        let payload: TransactionPayload = decode(data)?;
        validate_id(&payload.id, "txn_")?;
        if let Some(id) = &payload.subscription_id {
            validate_id(id, "sub_")?;
        }
        let totals = payload.details.totals;
        if payload.status != "completed"
            || payload.currency_code != totals.currency_code
            || payload.currency_code.len() != 3
            || !payload
                .currency_code
                .bytes()
                .all(|b| b.is_ascii_uppercase())
            || !totals.grand_total.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(invalid("Invalid Paddle transaction details"));
        }
        let grand_total_minor = totals
            .grand_total
            .parse()
            .map_err(|_| invalid("Invalid Paddle transaction total"))?;
        Ok(Self {
            id: payload.id,
            customer_id: payload.customer_id,
            subscription_id: payload.subscription_id,
            currency: payload.currency_code,
            grand_total_minor,
        })
    }
}

fn decode<T: DeserializeOwned>(data: Value) -> CashierResult<T> {
    serde_json::from_value(data).map_err(|_| invalid("Invalid Paddle event data"))
}

#[cfg(test)]
mod tests;
