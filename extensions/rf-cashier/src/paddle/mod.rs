//! Paddle Billing checkout, cancellation and signed webhook projections.
//!
//! Paddle and Stripe share Cashier's billable owner identity. Paddle stores its
//! resource identities separately and needs no Stripe credentials.

mod api;
mod models;
mod store;
mod webhook;

pub use api::{
    PaddleApi, PaddleCancellation, PaddleCheckout, PaddleEnvironment, PaddlePrice, PaddleProration,
    PaddleRefund, PaddleRefundItem,
};

use crate::{Billable, CashierError, CashierResult};
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// A merchant-scoped Paddle billing store. Choose a separate namespace for
/// each Paddle account and environment sharing a database.
#[derive(Clone)]
pub struct PaddleBilling {
    database: DatabaseConnection,
    merchant: String,
}

impl PaddleBilling {
    pub fn new(database: DatabaseConnection, merchant: impl Into<String>) -> CashierResult<Self> {
        let merchant = merchant.into();
        if merchant.is_empty()
            || merchant.len() > 100
            || !merchant
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(CashierError::ConfigError(
                "Invalid Paddle merchant namespace".into(),
            ));
        }
        Ok(Self { database, merchant })
    }

    /// Link a Paddle customer using an existing Cashier billable identity.
    /// Call from trusted application code after confirming provider ownership.
    pub async fn link_billable(
        &self,
        customer_id: &str,
        billable: &impl Billable,
    ) -> CashierResult<()> {
        self.link_customer(
            customer_id,
            billable.billable_type(),
            billable.billable_id(),
        )
        .await
    }
}

/// Current Paddle subscription status from a signed lifecycle snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaddleStatus {
    Active,
    Trialing,
    PastDue,
    Paused,
    Canceled,
}

impl PaddleStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Trialing => "trialing",
            Self::PastDue => "past_due",
            Self::Paused => "paused",
            Self::Canceled => "canceled",
        }
    }

    fn parse(value: &str) -> CashierResult<Self> {
        match value {
            "active" => Ok(Self::Active),
            "trialing" => Ok(Self::Trialing),
            "past_due" => Ok(Self::PastDue),
            "paused" => Ok(Self::Paused),
            "canceled" => Ok(Self::Canceled),
            _ => Err(invalid("Unsupported Paddle subscription status")),
        }
    }
}

/// Local Paddle subscription projection. A transaction may reserve the
/// subscription binding before the first authoritative subscription snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaddleSubscription {
    pub id: String,
    pub customer_id: String,
    pub status: Option<PaddleStatus>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub current_period_ends_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub scheduled_cancellation_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub occurred_at: Option<OffsetDateTime>,
}

impl PaddleSubscription {
    /// Whether a scheduled cancellation can still be removed.
    pub fn on_grace_period(&self) -> bool {
        matches!(
            self.status,
            Some(PaddleStatus::Active | PaddleStatus::Trialing | PaddleStatus::PastDue)
        ) && self
            .scheduled_cancellation_at
            .is_some_and(|end| end > OffsetDateTime::now_utc())
    }
}

/// A completed Paddle transaction captured once in the local ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaddleTransaction {
    pub id: String,
    pub customer_id: String,
    pub subscription_id: Option<String>,
    pub currency: String,
    /// Paddle's transaction grand total, after credits and before payments, in minor units.
    pub grand_total_minor: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
}

fn invalid(message: &'static str) -> CashierError {
    CashierError::InvalidWebhookPayload(message.into())
}

fn validate_id(id: &str, prefix: &str) -> CashierResult<()> {
    if id.strip_prefix(prefix).is_some_and(|value| {
        value.len() == 26
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    }) {
        Ok(())
    } else {
        Err(invalid("Invalid Paddle resource identifier"))
    }
}
