//! Subscription management

use crate::errors::{CashierError, CashierResult};
use serde::{Deserialize, Serialize};
use stripe_billing::{
    subscription::{
        CancelSubscription, RetrieveSubscription, UpdateSubscription, UpdateSubscriptionItems,
    },
    SubscriptionId,
};
use time::OffsetDateTime;

fn cancellation_timestamp(seconds: i64) -> CashierResult<OffsetDateTime> {
    let timestamp = OffsetDateTime::from_unix_timestamp(seconds).map_err(|error| {
        CashierError::StripeError(format!(
            "Invalid subscription cancellation timestamp: {error}"
        ))
    })?;
    if !(0..=9999).contains(&timestamp.year()) {
        return Err(CashierError::StripeError(
            "Subscription cancellation timestamp cannot be represented as RFC 3339".into(),
        ));
    }
    Ok(timestamp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::format_description::well_known::Rfc3339;

    #[test]
    fn cancellation_dates_must_fit_rfc3339() {
        let epoch = cancellation_timestamp(0).unwrap();
        assert_eq!(epoch.format(&Rfc3339).unwrap(), "1970-01-01T00:00:00Z");
        for seconds in [i64::MIN, i64::MAX, -62_167_219_201] {
            assert!(matches!(
                cancellation_timestamp(seconds),
                Err(CashierError::StripeError(_))
            ));
        }
    }
}

/// Subscription status
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Active,
    Canceled,
    Incomplete,
    IncompleteExpired,
    PastDue,
    Trialing,
    Unpaid,
    Paused,
    Unknown,
}

impl From<stripe_billing::SubscriptionStatus> for SubscriptionStatus {
    fn from(status: stripe_billing::SubscriptionStatus) -> Self {
        match status {
            stripe_billing::SubscriptionStatus::Active => SubscriptionStatus::Active,
            stripe_billing::SubscriptionStatus::Canceled => SubscriptionStatus::Canceled,
            stripe_billing::SubscriptionStatus::Incomplete => SubscriptionStatus::Incomplete,
            stripe_billing::SubscriptionStatus::IncompleteExpired => {
                SubscriptionStatus::IncompleteExpired
            }
            stripe_billing::SubscriptionStatus::PastDue => SubscriptionStatus::PastDue,
            stripe_billing::SubscriptionStatus::Trialing => SubscriptionStatus::Trialing,
            stripe_billing::SubscriptionStatus::Unpaid => SubscriptionStatus::Unpaid,
            stripe_billing::SubscriptionStatus::Paused => SubscriptionStatus::Paused,
            _ => SubscriptionStatus::Unknown,
        }
    }
}

/// A subscription
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub id: i64,
    pub billable_id: i64,
    pub name: String,
    pub stripe_id: String,
    pub stripe_status: SubscriptionStatus,
    pub stripe_price: Option<String>,
    pub quantity: i32,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub trial_ends_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub ends_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl Subscription {
    /// Check if subscription is active
    pub fn is_active(&self) -> bool {
        matches!(
            self.stripe_status,
            SubscriptionStatus::Active | SubscriptionStatus::Trialing
        ) && self.ends_at.is_none()
    }

    /// Check if subscription is on trial
    pub fn on_trial(&self) -> bool {
        self.stripe_status == SubscriptionStatus::Trialing
    }

    /// Check if subscription is canceled
    pub fn is_canceled(&self) -> bool {
        self.ends_at.is_some()
    }

    /// Check if subscription has ended
    pub fn has_ended(&self) -> bool {
        if let Some(ends_at) = self.ends_at {
            ends_at < OffsetDateTime::now_utc()
        } else {
            false
        }
    }

    /// Check if subscription is on grace period
    pub fn on_grace_period(&self) -> bool {
        if let Some(ends_at) = self.ends_at {
            ends_at > OffsetDateTime::now_utc()
        } else {
            false
        }
    }

    /// Cancel the subscription
    pub async fn cancel(&mut self) -> CashierResult<()> {
        let client = crate::config::get_config().stripe_client();

        let id: SubscriptionId = crate::errors::parse_id(&self.stripe_id)?;
        let sub = UpdateSubscription::new(id)
            .cancel_at_period_end(true)
            .send(&client)
            .await?;

        if let Some(cancel_at) = sub.cancel_at {
            self.ends_at = Some(cancellation_timestamp(cancel_at)?);
        }

        Ok(())
    }

    /// Cancel the subscription immediately
    pub async fn cancel_now(&mut self) -> CashierResult<()> {
        let client = crate::config::get_config().stripe_client();

        let id: SubscriptionId = crate::errors::parse_id(&self.stripe_id)?;
        CancelSubscription::new(id).send(&client).await?;

        self.stripe_status = SubscriptionStatus::Canceled;
        self.ends_at = Some(OffsetDateTime::now_utc());

        Ok(())
    }

    /// Resume the subscription (if on grace period)
    pub async fn resume(&mut self) -> CashierResult<()> {
        if !self.on_grace_period() {
            return Err(CashierError::AlreadyCancelled);
        }

        let client = crate::config::get_config().stripe_client();

        let id: SubscriptionId = crate::errors::parse_id(&self.stripe_id)?;
        UpdateSubscription::new(id)
            .cancel_at_period_end(false)
            .send(&client)
            .await?;

        self.ends_at = None;

        Ok(())
    }

    /// Swap to a different price
    pub async fn swap(&mut self, price: &str) -> CashierResult<()> {
        let client = crate::config::get_config().stripe_client();

        // Get current subscription to find item ID
        let id: SubscriptionId = crate::errors::parse_id(&self.stripe_id)?;
        let sub = RetrieveSubscription::new(id.clone()).send(&client).await?;
        let mut item = UpdateSubscriptionItems::new();
        item.id = Some(
            sub.items
                .data
                .first()
                .ok_or_else(|| CashierError::SubscriptionNotFound("No items".into()))?
                .id
                .to_string(),
        );
        item.price = Some(price.to_string());
        UpdateSubscription::new(id)
            .items(vec![item])
            .send(&client)
            .await?;

        self.stripe_price = Some(price.to_string());

        Ok(())
    }

    /// Update quantity
    pub async fn update_quantity(&mut self, quantity: i32) -> CashierResult<()> {
        let client = crate::config::get_config().stripe_client();

        let id: SubscriptionId = crate::errors::parse_id(&self.stripe_id)?;
        let sub = RetrieveSubscription::new(id.clone()).send(&client).await?;
        let mut item = UpdateSubscriptionItems::new();
        item.id = Some(
            sub.items
                .data
                .first()
                .ok_or_else(|| CashierError::SubscriptionNotFound("No items".into()))?
                .id
                .to_string(),
        );
        item.quantity = Some(
            u64::try_from(quantity)
                .map_err(|_| CashierError::Other("Invalid subscription quantity".into()))?,
        );
        UpdateSubscription::new(id)
            .items(vec![item])
            .send(&client)
            .await?;

        self.quantity = quantity;

        Ok(())
    }

    /// Find subscription by name
    pub async fn find_by_name(
        _billable_id: i64,
        _name: &str,
    ) -> CashierResult<Option<Subscription>> {
        // In a real implementation, this would query the database
        // For now, return None as placeholder
        Ok(None)
    }

    /// Find all subscriptions for a billable
    pub async fn find_all(_billable_id: i64) -> CashierResult<Vec<Subscription>> {
        // In a real implementation, this would query the database
        Ok(vec![])
    }
}

/// Builder for creating subscriptions
pub struct SubscriptionBuilder {
    #[allow(dead_code)]
    billable_id: i64,
    #[allow(dead_code)]
    name: String,
    #[allow(dead_code)]
    price: String,
    quantity: i32,
    trial_days: Option<i32>,
    trial_until: Option<OffsetDateTime>,
    coupon: Option<String>,
    metadata: std::collections::HashMap<String, String>,
}

impl SubscriptionBuilder {
    /// Create a new subscription builder
    pub fn new(billable_id: i64, name: &str, price: &str) -> Self {
        Self {
            billable_id,
            name: name.to_string(),
            price: price.to_string(),
            quantity: 1,
            trial_days: None,
            trial_until: None,
            coupon: None,
            metadata: std::collections::HashMap::new(),
        }
    }

    /// Set quantity
    pub fn quantity(mut self, quantity: i32) -> Self {
        self.quantity = quantity;
        self
    }

    /// Set trial days
    pub fn trial_days(mut self, days: i32) -> Self {
        self.trial_days = Some(days);
        self
    }

    /// Set trial end date
    pub fn trial_until(mut self, until: OffsetDateTime) -> Self {
        self.trial_until = Some(until);
        self
    }

    /// Skip trial
    pub fn skip_trial(mut self) -> Self {
        self.trial_days = Some(0);
        self.trial_until = None;
        self
    }

    /// Apply a coupon
    pub fn with_coupon(mut self, coupon: &str) -> Self {
        self.coupon = Some(coupon.to_string());
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }

    /// Create the subscription
    pub async fn create(self, _payment_method: &str) -> CashierResult<Subscription> {
        let _client = crate::config::get_config().stripe_client();

        // This would need the customer ID from the billable
        // For now, return a placeholder error
        Err(CashierError::Other(
            "Subscription creation requires database integration".to_string(),
        ))
    }
}
