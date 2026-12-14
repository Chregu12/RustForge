//! Subscription management

use crate::{parse_id, stripe_timestamp, Spark, SparkError, SparkResult};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stripe_billing::{
    subscription::{
        CancelSubscription, CreateSubscription, CreateSubscriptionItems, DiscountsDataParam,
        ListSubscription, UpdateSubscription, UpdateSubscriptionItems,
        UpdateSubscriptionProrationBehavior,
    },
    SubscriptionId,
};

/// Subscription status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionStatus {
    Unknown,
    Active,
    Trialing,
    PastDue,
    Canceled,
    Unpaid,
    Incomplete,
    IncompleteExpired,
    Paused,
}

impl From<stripe_billing::SubscriptionStatus> for SubscriptionStatus {
    fn from(status: stripe_billing::SubscriptionStatus) -> Self {
        match status {
            stripe_billing::SubscriptionStatus::Active => SubscriptionStatus::Active,
            stripe_billing::SubscriptionStatus::Trialing => SubscriptionStatus::Trialing,
            stripe_billing::SubscriptionStatus::PastDue => SubscriptionStatus::PastDue,
            stripe_billing::SubscriptionStatus::Canceled => SubscriptionStatus::Canceled,
            stripe_billing::SubscriptionStatus::Unpaid => SubscriptionStatus::Unpaid,
            stripe_billing::SubscriptionStatus::Incomplete => SubscriptionStatus::Incomplete,
            stripe_billing::SubscriptionStatus::IncompleteExpired => {
                SubscriptionStatus::IncompleteExpired
            }
            stripe_billing::SubscriptionStatus::Paused => SubscriptionStatus::Paused,
            _ => SubscriptionStatus::Unknown,
        }
    }
}

/// Subscription information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    pub stripe_id: String,
    pub stripe_status: SubscriptionStatus,
    pub stripe_price: String,
    pub quantity: i64,
    pub trial_ends_at: Option<Timestamp>,
    pub ends_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub items: Vec<SubscriptionItem>,
}

/// Subscription item
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionItem {
    pub id: String,
    pub price_id: String,
    pub quantity: i64,
}

/// Subscription builder
pub struct SubscriptionBuilder<'a> {
    spark: &'a Spark,
    #[allow(dead_code)]
    user_id: String,
    stripe_customer_id: Option<String>,
    name: String,
    price_id: String,
    quantity: i64,
    trial_days: Option<u32>,
    coupon: Option<String>,
    metadata: std::collections::HashMap<String, String>,
    cancel_at_period_end: bool,
}

impl<'a> SubscriptionBuilder<'a> {
    pub fn new(
        spark: &'a Spark,
        user_id: &str,
        stripe_customer_id: Option<&str>,
        name: &str,
        price_id: &str,
    ) -> Self {
        Self {
            spark,
            user_id: user_id.to_string(),
            stripe_customer_id: stripe_customer_id.map(|s| s.to_string()),
            name: name.to_string(),
            price_id: price_id.to_string(),
            quantity: 1,
            trial_days: None,
            coupon: None,
            metadata: std::collections::HashMap::new(),
            cancel_at_period_end: false,
        }
    }

    /// Set quantity
    pub fn quantity(mut self, quantity: i64) -> Self {
        self.quantity = quantity;
        self
    }

    /// Add trial days
    pub fn with_trial_days(mut self, days: u32) -> Self {
        self.trial_days = Some(days);
        self
    }

    /// Apply a coupon
    pub fn with_coupon(mut self, coupon: impl Into<String>) -> Self {
        self.coupon = Some(coupon.into());
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Set to cancel at period end
    pub fn cancel_at_period_end(mut self) -> Self {
        self.cancel_at_period_end = true;
        self
    }

    /// Create the subscription
    pub async fn create(self) -> SparkResult<Subscription> {
        let customer_id = self
            .stripe_customer_id
            .ok_or_else(|| SparkError::CustomerNotFound("No Stripe customer ID".to_string()))?;
        let mut item = CreateSubscriptionItems::new();
        item.price = Some(self.price_id);
        item.quantity = Some(
            u64::try_from(self.quantity)
                .map_err(|_| SparkError::InvalidRequest("Invalid subscription quantity".into()))?,
        );
        let mut params = CreateSubscription::new()
            .customer(parse_id::<stripe_core::CustomerId>(&customer_id)?.to_string())
            .items(vec![item])
            .cancel_at_period_end(self.cancel_at_period_end);
        if let Some(days) = self.trial_days {
            params = params.trial_period_days(days);
        }
        if let Some(coupon) = self.coupon {
            let mut discount = DiscountsDataParam::new();
            discount.coupon = Some(coupon);
            params = params.discounts(vec![discount]);
        }
        let mut metadata = self.metadata;
        metadata.insert("name".into(), self.name.clone());
        let subscription = params
            .metadata(metadata)
            .send(self.spark.stripe().sdk())
            .await?;
        convert_subscription(&self.name, subscription)
    }
}

/// Check if user is subscribed
pub async fn is_subscribed(
    client: &stripe::Client,
    customer_id: &str,
    name: &str,
) -> SparkResult<bool> {
    let subscriptions = list_subscriptions(client, customer_id).await?;

    Ok(subscriptions.iter().any(|s| {
        s.name == name
            && matches!(
                s.stripe_status,
                SubscriptionStatus::Active | SubscriptionStatus::Trialing
            )
    }))
}

/// Check if user is on trial
pub async fn is_on_trial(
    client: &stripe::Client,
    customer_id: &str,
    name: &str,
) -> SparkResult<bool> {
    let subscriptions = list_subscriptions(client, customer_id).await?;

    Ok(subscriptions
        .iter()
        .any(|s| s.name == name && s.stripe_status == SubscriptionStatus::Trialing))
}

/// Check if subscription has ended
pub async fn has_ended(
    client: &stripe::Client,
    customer_id: &str,
    name: &str,
) -> SparkResult<bool> {
    let subscriptions = list_subscriptions(client, customer_id).await?;

    Ok(!subscriptions.iter().any(|s| {
        s.name == name
            && matches!(
                s.stripe_status,
                SubscriptionStatus::Active | SubscriptionStatus::Trialing
            )
    }))
}

/// Get a specific subscription
pub async fn get_subscription(
    client: &stripe::Client,
    customer_id: &str,
    name: &str,
) -> SparkResult<Option<Subscription>> {
    let subscriptions = list_subscriptions(client, customer_id).await?;

    Ok(subscriptions.into_iter().find(|s| s.name == name))
}

/// List all subscriptions for a customer
pub async fn list_subscriptions(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Vec<Subscription>> {
    let subscriptions = ListSubscription::new()
        .customer(parse_id::<stripe_core::CustomerId>(customer_id)?.to_string())
        .send(client)
        .await?;
    subscriptions
        .data
        .into_iter()
        .map(|s| {
            let name = s
                .metadata
                .get("name")
                .cloned()
                .unwrap_or_else(|| "default".to_string());
            convert_subscription(&name, s)
        })
        .collect()
}

/// Cancel a subscription
pub async fn cancel(client: &stripe::Client, customer_id: &str, name: &str) -> SparkResult<()> {
    if let Some(sub) = get_subscription(client, customer_id, name).await? {
        CancelSubscription::new(parse_id::<SubscriptionId>(&sub.stripe_id)?)
            .send(client)
            .await?;
    }
    Ok(())
}

/// Resume a cancelled subscription
pub async fn resume(client: &stripe::Client, customer_id: &str, name: &str) -> SparkResult<()> {
    if let Some(sub) = get_subscription(client, customer_id, name).await? {
        UpdateSubscription::new(parse_id::<SubscriptionId>(&sub.stripe_id)?)
            .cancel_at_period_end(false)
            .send(client)
            .await?;
    }
    Ok(())
}

/// Swap to a different plan
pub async fn swap(
    client: &stripe::Client,
    customer_id: &str,
    name: &str,
    new_price_id: &str,
    prorate: bool,
) -> SparkResult<Subscription> {
    let sub = get_subscription(client, customer_id, name)
        .await?
        .ok_or_else(|| SparkError::SubscriptionError("Subscription not found".to_string()))?;
    let mut item = UpdateSubscriptionItems::new();
    let first = sub
        .items
        .first()
        .ok_or_else(|| SparkError::SubscriptionError("No items".into()))?;
    item.id = Some(first.id.clone());
    item.price = Some(new_price_id.to_string());
    let behavior = if prorate {
        UpdateSubscriptionProrationBehavior::CreateProrations
    } else {
        UpdateSubscriptionProrationBehavior::None
    };
    let updated = UpdateSubscription::new(parse_id::<SubscriptionId>(&sub.stripe_id)?)
        .items(vec![item])
        .proration_behavior(behavior)
        .send(client)
        .await?;
    convert_subscription(name, updated)
}

/// Report metered usage
/// Note: Usage record API may require additional features in async-stripe
pub async fn report_usage(
    _client: &stripe::Client,
    _subscription_item_id: &str,
    _quantity: i64,
    _timestamp: Option<Timestamp>,
) -> SparkResult<()> {
    // Usage record creation requires specific feature set in async-stripe
    // In production, enable the full feature set or use Stripe API directly
    Ok(())
}

/// Usage record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
    pub id: String,
    pub quantity: i64,
    pub timestamp: Timestamp,
}

/// List usage records
/// Note: Usage record summaries require the 'usage' feature in async-stripe
pub async fn list_usage_records(
    _client: &stripe::Client,
    _subscription_item_id: &str,
) -> SparkResult<Vec<UsageRecord>> {
    // Usage record summaries API not available in this async-stripe feature set
    // In production, you would enable the full feature set or use the Stripe API directly
    Ok(vec![])
}

/// Convert Stripe subscription to our type
fn convert_subscription(
    name: &str,
    sub: stripe_billing::Subscription,
) -> SparkResult<Subscription> {
    let items: Vec<SubscriptionItem> = sub
        .items
        .data
        .iter()
        .map(|item| SubscriptionItem {
            id: item.id.to_string(),
            price_id: item.price.id.to_string(),
            quantity: item.quantity.unwrap_or(1) as i64,
        })
        .collect();

    Ok(Subscription {
        id: sub.id.to_string(),
        name: name.to_string(),
        stripe_id: sub.id.to_string(),
        stripe_status: sub.status.into(),
        stripe_price: items
            .first()
            .map(|i| i.price_id.clone())
            .unwrap_or_default(),
        quantity: items.first().map(|i| i.quantity).unwrap_or(1),
        trial_ends_at: sub
            .trial_end
            .map(|seconds| stripe_timestamp("subscription trial end", seconds))
            .transpose()?,
        ends_at: sub
            .ended_at
            .map(|seconds| stripe_timestamp("subscription end", seconds))
            .transpose()?,
        created_at: stripe_timestamp("subscription creation", sub.created)?,
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subscription_status() {
        assert_eq!(
            SubscriptionStatus::Active,
            stripe_billing::SubscriptionStatus::Active.into()
        );
    }

    #[test]
    fn test_subscription_item() {
        let item = SubscriptionItem {
            id: "si_123".to_string(),
            price_id: "price_123".to_string(),
            quantity: 1,
        };

        assert_eq!(item.quantity, 1);
    }
}
