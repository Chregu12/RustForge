//! Subscription management

use crate::{stripe_timestamp, validate_stripe_id, Spark, SparkError, SparkResult};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stripe_billing::subscription::{
    CancelSubscription, CreateSubscription, CreateSubscriptionAutomaticTax,
    CreateSubscriptionItems, DiscountsDataParam, ListSubscription, UpdateSubscription,
    UpdateSubscriptionItems, UpdateSubscriptionProrationBehavior,
};
use stripe_billing::{
    Subscription as StripeSubscription, SubscriptionStatus as StripeSubscriptionStatus,
};

/// Subscription status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubscriptionStatus {
    Active,
    Trialing,
    PastDue,
    Canceled,
    Unpaid,
    Incomplete,
    IncompleteExpired,
    Paused,
    Unknown,
}

impl From<StripeSubscriptionStatus> for SubscriptionStatus {
    fn from(status: StripeSubscriptionStatus) -> Self {
        match status {
            StripeSubscriptionStatus::Active => SubscriptionStatus::Active,
            StripeSubscriptionStatus::Trialing => SubscriptionStatus::Trialing,
            StripeSubscriptionStatus::PastDue => SubscriptionStatus::PastDue,
            StripeSubscriptionStatus::Canceled => SubscriptionStatus::Canceled,
            StripeSubscriptionStatus::Unpaid => SubscriptionStatus::Unpaid,
            StripeSubscriptionStatus::Incomplete => SubscriptionStatus::Incomplete,
            StripeSubscriptionStatus::IncompleteExpired => SubscriptionStatus::IncompleteExpired,
            StripeSubscriptionStatus::Paused => SubscriptionStatus::Paused,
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

impl Subscription {
    /// Whether an active or trialing subscription has a future cancellation.
    pub fn on_grace_period(&self) -> bool {
        matches!(
            self.stripe_status,
            SubscriptionStatus::Active | SubscriptionStatus::Trialing
        ) && self.ends_at.is_some_and(|end| end > Timestamp::now())
    }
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
    automatic_tax: bool,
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
            automatic_tax: false,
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

    /// Ask Stripe to calculate tax from the account settings and customer location.
    pub fn automatic_tax(mut self, enabled: bool) -> Self {
        self.automatic_tax = enabled;
        self
    }

    /// Create the subscription
    pub async fn create(self) -> SparkResult<Subscription> {
        let customer_id = self
            .stripe_customer_id
            .ok_or_else(|| SparkError::CustomerNotFound("No Stripe customer ID".to_string()))?;
        let customer_id = validate_stripe_id(&customer_id, &["cus_"])?;
        let quantity = u64::try_from(self.quantity).map_err(|_| {
            SparkError::InvalidRequest("Subscription quantity must be non-negative".into())
        })?;
        let item = CreateSubscriptionItems {
            price: Some(self.price_id),
            quantity: Some(quantity),
            ..Default::default()
        };
        let mut metadata = self.metadata;
        metadata
            .entry("name".into())
            .or_insert_with(|| self.name.clone());

        let mut request = CreateSubscription::new()
            .customer(customer_id)
            .items(vec![item])
            .cancel_at_period_end(self.cancel_at_period_end)
            .metadata(metadata);
        if self.automatic_tax {
            request = request.automatic_tax(CreateSubscriptionAutomaticTax::new(true));
        }
        if let Some(days) = self.trial_days {
            request = request.trial_period_days(days);
        }
        if let Some(coupon) = self.coupon {
            request = request.discounts(vec![DiscountsDataParam {
                coupon: Some(coupon),
                ..Default::default()
            }]);
        }
        let subscription = request.send(self.spark.stripe()).await?;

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
    let customer_id = validate_stripe_id(customer_id, &["cus_"])?;
    let subscriptions = ListSubscription::new()
        .customer(customer_id)
        .send(client)
        .await?;

    subscriptions
        .data
        .into_iter()
        .filter(|sub| sub.customer.id().as_str() == customer_id)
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

/// Schedule cancellation at the end of the current billing period.
pub async fn cancel(client: &stripe::Client, customer_id: &str, name: &str) -> SparkResult<()> {
    let sub = get_subscription(client, customer_id, name)
        .await?
        .ok_or_else(|| SparkError::SubscriptionError("Subscription not found".into()))?;
    UpdateSubscription::new(validate_stripe_id(&sub.stripe_id, &["sub_"])?)
        .cancel_at_period_end(true)
        .send(client)
        .await?;
    Ok(())
}

/// Cancel immediately, without a grace period.
pub async fn cancel_now(client: &stripe::Client, customer_id: &str, name: &str) -> SparkResult<()> {
    let sub = get_subscription(client, customer_id, name)
        .await?
        .ok_or_else(|| SparkError::SubscriptionError("Subscription not found".into()))?;
    CancelSubscription::new(validate_stripe_id(&sub.stripe_id, &["sub_"])?)
        .send(client)
        .await?;
    Ok(())
}

/// Resume a subscription with a pending cancellation.
pub async fn resume(client: &stripe::Client, customer_id: &str, name: &str) -> SparkResult<()> {
    let sub = get_subscription(client, customer_id, name)
        .await?
        .filter(Subscription::on_grace_period)
        .ok_or_else(|| {
            SparkError::SubscriptionError("Subscription has no pending cancellation".into())
        })?;
    UpdateSubscription::new(validate_stripe_id(&sub.stripe_id, &["sub_"])?)
        .cancel_at_period_end(false)
        .send(client)
        .await?;
    Ok(())
}

#[cfg(feature = "portal")]
pub(crate) async fn portal_cancellation(
    client: &stripe::Client,
    customer: &str,
    id: &str,
    cancel: bool,
) -> SparkResult<()> {
    let id = validate_stripe_id(id, &["sub_"])?;
    let subscription = stripe_billing::subscription::RetrieveSubscription::new(id)
        .send(client)
        .await?;
    if subscription.id.as_str() != id || subscription.customer.id().as_str() != customer {
        return Err(SparkError::InvalidRequest(
            "Subscription is unavailable for this customer".into(),
        ));
    }
    let subscription = convert_subscription("", subscription)?;
    if if cancel {
        !matches!(
            subscription.stripe_status,
            SubscriptionStatus::Active | SubscriptionStatus::Trialing
        ) || subscription.ends_at.is_some()
    } else {
        !subscription.on_grace_period()
    } {
        return Err(SparkError::InvalidRequest(
            "Subscription cannot be changed in its current state".into(),
        ));
    }
    let updated = UpdateSubscription::new(id)
        .cancel_at_period_end(cancel)
        .send(client)
        .await?;
    if updated.id.as_str() != id
        || updated.customer.id().as_str() != customer
        || updated.cancel_at_period_end != cancel
    {
        return Err(SparkError::StripeError(
            "Unexpected subscription update".into(),
        ));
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
    let item = sub
        .items
        .first()
        .ok_or_else(|| SparkError::SubscriptionError("Subscription has no items".to_string()))?;
    validate_stripe_id(new_price_id, &["price_"])?;
    let item = UpdateSubscriptionItems {
        id: Some(item.id.clone()),
        price: Some(new_price_id.to_string()),
        ..Default::default()
    };
    let behavior = if prorate {
        UpdateSubscriptionProrationBehavior::CreateProrations
    } else {
        UpdateSubscriptionProrationBehavior::None
    };
    let updated = UpdateSubscription::new(validate_stripe_id(&sub.stripe_id, &["sub_"])?)
        .items(vec![item])
        .proration_behavior(behavior)
        .send(client)
        .await?;

    convert_subscription(name, updated)
}

pub use crate::metering::{
    list_usage_records, report_usage, report_usage_with_identifier, UsageRecord,
};

/// Convert Stripe subscription to our type
fn convert_subscription(name: &str, sub: StripeSubscription) -> SparkResult<Subscription> {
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
            .map(|ts| stripe_timestamp("subscription trial end", ts))
            .transpose()?,
        ends_at: sub
            .ended_at
            .or(sub.cancel_at)
            .or_else(|| {
                sub.cancel_at_period_end
                    .then(|| {
                        sub.items
                            .data
                            .iter()
                            .map(|item| item.current_period_end)
                            .max()
                    })
                    .flatten()
            })
            .map(|ts| stripe_timestamp("subscription end", ts))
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
            StripeSubscriptionStatus::Active.into()
        );
    }

    #[tokio::test]
    async fn creates_subscription_with_trial_discount_and_name() {
        use serde_json::json;
        use wiremock::{
            matchers::{body_string_contains, method, path},
            Mock, MockServer, ResponseTemplate,
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions"))
            .and(body_string_contains("customer=cus_fixture"))
            .and(body_string_contains("items[0][price]=price_fixture"))
            .and(body_string_contains("items[0][quantity]=2"))
            .and(body_string_contains("trial_period_days=14"))
            .and(body_string_contains("discounts[0][coupon]=YEAR-END"))
            .and(body_string_contains("metadata[name]=primary"))
            .and(body_string_contains("automatic_tax[enabled]=true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "subscription", "id": "sub_fixture", "customer": "cus_fixture",
                "automatic_tax": { "enabled": false }, "billing_cycle_anchor": 1_700_000_000_i64,
                "billing_mode": { "type": "classic" }, "billing_schedules": [],
                "cancel_at_period_end": false, "collection_method": "charge_automatically",
                "created": 1_700_000_000_i64, "currency": "usd", "discounts": [],
                "invoice_settings": { "issuer": { "type": "self" } },
                "items": { "object": "list", "url": "/v1/subscription_items", "data": [], "has_more": false },
                "livemode": false, "metadata": { "name": "primary" }, "start_date": 1_700_000_000_i64,
                "status": "trialing", "trial_end": 1_701_209_600_i64
            })))
            .expect(1)
            .mount(&server)
            .await;
        rf_tls::install_default_provider().unwrap();
        let secret = "sk_test_fixture";
        let base = server.uri();
        let sdk = stripe::ClientBuilder::new(secret)
            .url(&base)
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let spark = Spark::with_sdk(
            crate::SparkConfig {
                stripe_key: secret.into(),
                ..crate::SparkConfig::default()
            },
            sdk,
            &base,
        );

        let subscription = spark
            .customer("local-user", "cus_fixture")
            .new_subscription("primary", "price_fixture")
            .quantity(2)
            .with_trial_days(14)
            .with_coupon("YEAR-END")
            .automatic_tax(true)
            .create()
            .await
            .unwrap();
        assert_eq!(subscription.name, "primary");
        assert_eq!(subscription.stripe_id, "sub_fixture");
        assert_eq!(subscription.stripe_status, SubscriptionStatus::Trialing);
        assert_eq!(
            subscription.trial_ends_at.unwrap().as_second(),
            1_701_209_600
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
