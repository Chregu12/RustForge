//! Subscription management

use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use crate::store::{subscription_store, SubscriptionStore};
use crate::CashierConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stripe::{IdempotencyKey, RequestStrategy, StripeRequest};
use stripe_billing::subscription::{
    CancelSubscription, CreateSubscription, CreateSubscriptionItems, CreateSubscriptionTrialEnd,
    DiscountsDataParam, RetrieveSubscription, UpdateSubscription, UpdateSubscriptionItems,
    UpdateSubscriptionProrationBehavior,
};
use stripe_billing::{
    Subscription as StripeSubscription, SubscriptionStatus as StripeSubscriptionStatus,
};
use time::OffsetDateTime;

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

impl From<StripeSubscriptionStatus> for SubscriptionStatus {
    fn from(status: StripeSubscriptionStatus) -> Self {
        match status {
            StripeSubscriptionStatus::Active => SubscriptionStatus::Active,
            StripeSubscriptionStatus::Canceled => SubscriptionStatus::Canceled,
            StripeSubscriptionStatus::Incomplete => SubscriptionStatus::Incomplete,
            StripeSubscriptionStatus::IncompleteExpired => SubscriptionStatus::IncompleteExpired,
            StripeSubscriptionStatus::PastDue => SubscriptionStatus::PastDue,
            StripeSubscriptionStatus::Trialing => SubscriptionStatus::Trialing,
            StripeSubscriptionStatus::Unpaid => SubscriptionStatus::Unpaid,
            StripeSubscriptionStatus::Paused => SubscriptionStatus::Paused,
            _ => SubscriptionStatus::Unknown,
        }
    }
}

/// Billing treatment when replacing the price of a Stripe subscription item.
#[derive(Debug, Clone, Copy)]
pub enum StripeProration {
    NoProration,
    CreateProrations,
    InvoiceImmediately,
}

impl From<StripeProration> for UpdateSubscriptionProrationBehavior {
    fn from(value: StripeProration) -> Self {
        match value {
            StripeProration::NoProration => Self::None,
            StripeProration::CreateProrations => Self::CreateProrations,
            StripeProration::InvoiceImmediately => Self::AlwaysInvoice,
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
        ) && self
            .ends_at
            .is_none_or(|ends_at| ends_at > OffsetDateTime::now_utc())
    }

    /// Check if subscription is on trial
    pub fn on_trial(&self) -> bool {
        self.stripe_status == SubscriptionStatus::Trialing
    }

    /// Check if subscription is canceled
    pub fn is_canceled(&self) -> bool {
        self.ends_at.is_some() || self.stripe_status == SubscriptionStatus::Canceled
    }

    /// Check if subscription has ended
    pub fn has_ended(&self) -> bool {
        matches!(
            self.stripe_status,
            SubscriptionStatus::Canceled | SubscriptionStatus::IncompleteExpired
        ) || self
            .ends_at
            .is_some_and(|ends_at| ends_at <= OffsetDateTime::now_utc())
    }

    /// Check if subscription is on grace period
    pub fn on_grace_period(&self) -> bool {
        if let Some(ends_at) = self.ends_at {
            ends_at > OffsetDateTime::now_utc()
        } else {
            false
        }
    }

    /// Cancel the subscription at the end of its billing period.
    pub async fn cancel(&mut self) -> CashierResult<()> {
        let store = subscription_store()?;
        let client = crate::config::get_config().try_stripe_client()?;
        self.cancel_with(&store, &client, false).await
    }

    /// Cancel the subscription immediately.
    pub async fn cancel_now(&mut self) -> CashierResult<()> {
        let store = subscription_store()?;
        let client = crate::config::get_config().try_stripe_client()?;
        self.cancel_with(&store, &client, true).await
    }

    pub(crate) async fn cancel_with(
        &mut self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
        immediately: bool,
    ) -> CashierResult<()> {
        store.ensure_exists(self).await?;
        let id = validate_stripe_id(&self.stripe_id, &["sub_"])?;
        let stripe = if immediately {
            CancelSubscription::new(id).send(client).await?
        } else {
            UpdateSubscription::new(id)
                .cancel_at_period_end(true)
                .send(client)
                .await?
        };
        self.save(store, stripe).await
    }

    /// Resume the subscription if its cancellation is scheduled.
    pub async fn resume(&mut self) -> CashierResult<()> {
        let store = subscription_store()?;
        let client = crate::config::get_config().try_stripe_client()?;
        self.resume_with(&store, &client).await
    }

    pub(crate) async fn resume_with(
        &mut self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
    ) -> CashierResult<()> {
        if !self.on_grace_period() {
            return Err(CashierError::AlreadyCancelled);
        }
        store.ensure_exists(self).await?;
        let stripe = UpdateSubscription::new(validate_stripe_id(&self.stripe_id, &["sub_"])?)
            .cancel_at_period_end(false)
            .send(client)
            .await?;
        self.save(store, stripe).await
    }

    /// Swap the first subscription item to a different price.
    pub async fn swap(&mut self, price: &str) -> CashierResult<()> {
        let update = UpdateSubscriptionItems {
            price: Some(price.to_string()),
            ..Default::default()
        };
        self.update_first_item(update).await
    }

    /// Update the first subscription item's quantity.
    pub async fn update_quantity(&mut self, quantity: i32) -> CashierResult<()> {
        let update = UpdateSubscriptionItems {
            quantity: Some(u64::try_from(quantity).map_err(|_| {
                CashierError::Other("Subscription quantity must be non-negative".into())
            })?),
            ..Default::default()
        };
        self.update_first_item(update).await
    }

    /// Retrieve the current Stripe state and update the database snapshot.
    pub async fn refresh(&mut self) -> CashierResult<()> {
        let store = subscription_store()?;
        let client = crate::config::get_config().try_stripe_client()?;
        self.refresh_with(&store, &client).await
    }

    async fn refresh_with(
        &mut self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
    ) -> CashierResult<()> {
        store.ensure_exists(self).await?;
        let stripe = RetrieveSubscription::new(validate_stripe_id(&self.stripe_id, &["sub_"])?)
            .send(client)
            .await?;
        self.save(store, stripe).await
    }

    async fn update_first_item(&mut self, update: UpdateSubscriptionItems) -> CashierResult<()> {
        let store = subscription_store()?;
        let config = crate::config::get_config();
        let client = config.try_stripe_client()?;
        let proration = if config.prorate {
            StripeProration::CreateProrations
        } else {
            StripeProration::NoProration
        };
        self.update_first_item_with(&store, &client, update, proration)
            .await
    }

    pub(crate) async fn change_price_with(
        &mut self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
        price: &str,
        proration: StripeProration,
    ) -> CashierResult<()> {
        validate_stripe_id(price, &["price_", "plan_"])?;
        self.update_first_item_with(
            store,
            client,
            UpdateSubscriptionItems {
                price: Some(price.into()),
                ..Default::default()
            },
            proration,
        )
        .await
    }

    async fn update_first_item_with(
        &mut self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
        mut update: UpdateSubscriptionItems,
        proration: StripeProration,
    ) -> CashierResult<()> {
        store.ensure_exists(self).await?;
        let subscription_id = validate_stripe_id(&self.stripe_id, &["sub_"])?;
        let subscription = RetrieveSubscription::new(subscription_id)
            .send(client)
            .await?;
        let item = subscription
            .items
            .data
            .first()
            .ok_or_else(|| CashierError::SubscriptionNotFound("No items".into()))?;
        update.id = Some(item.id.to_string());
        update.quantity = update.quantity.or(item.quantity);
        let stripe = UpdateSubscription::new(subscription_id)
            .items(vec![update])
            .proration_behavior(UpdateSubscriptionProrationBehavior::from(proration))
            .send(client)
            .await?;
        self.save(store, stripe).await
    }

    async fn save(
        &mut self,
        store: &SubscriptionStore<'_>,
        stripe: StripeSubscription,
    ) -> CashierResult<()> {
        *self = store.update(self, stripe).await?;
        Ok(())
    }

    /// Find the newest subscription with this name.
    ///
    /// Use `find_by_name_for` when different billable model types can share IDs.
    pub async fn find_by_name(billable_id: i64, name: &str) -> CashierResult<Option<Subscription>> {
        Ok(subscription_store()?
            .list_for(billable_id, None, Some(name))
            .await?
            .into_iter()
            .next())
    }

    /// Find the newest subscription with this name for a billable model type.
    pub async fn find_by_name_for(
        billable_type: &str,
        billable_id: i64,
        name: &str,
    ) -> CashierResult<Option<Subscription>> {
        Ok(subscription_store()?
            .list_for(billable_id, Some(billable_type), Some(name))
            .await?
            .into_iter()
            .next())
    }

    /// Find all subscriptions for an unambiguous billable ID.
    pub async fn find_all(billable_id: i64) -> CashierResult<Vec<Subscription>> {
        subscription_store()?
            .list_for(billable_id, None, None)
            .await
    }

    /// Find all subscriptions for a billable model type and ID.
    pub async fn find_all_for(
        billable_type: &str,
        billable_id: i64,
    ) -> CashierResult<Vec<Subscription>> {
        subscription_store()?
            .list_for(billable_id, Some(billable_type), None)
            .await
    }
}

/// Builder for creating subscriptions
pub struct SubscriptionBuilder {
    billable_id: i64,
    billable_type: String,
    customer_id: Option<String>,
    name: String,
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
            billable_type: "billable".into(),
            customer_id: None,
            name: name.to_string(),
            price: price.to_string(),
            quantity: 1,
            trial_days: None,
            trial_until: None,
            coupon: None,
            metadata: std::collections::HashMap::new(),
        }
    }

    /// Scope the subscription to a billable model. `BillableExt` sets this automatically.
    pub fn for_billable_type(mut self, billable_type: &str) -> Self {
        self.billable_type = billable_type.to_string();
        self
    }

    /// Use an existing Stripe customer. `BillableExt` supplies this when available.
    pub fn for_customer(mut self, customer_id: &str) -> Self {
        self.customer_id = Some(customer_id.to_string());
        self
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

    /// Create and persist a subscription using a payment method attached to the customer.
    pub async fn create(self, payment_method: &str) -> CashierResult<Subscription> {
        let config = crate::config::get_config();
        let store = subscription_store()?;
        self.create_with(payment_method, &store, &config.try_stripe_client()?, config)
            .await
    }

    async fn create_with(
        self,
        payment_method: &str,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
        config: &CashierConfig,
    ) -> CashierResult<Subscription> {
        let customer = self
            .customer_id
            .as_deref()
            .ok_or(CashierError::NotBillable)?;
        let customer = validate_stripe_id(customer, &["cus_"])?;
        let payment_method = validate_stripe_id(payment_method, &["pm_"])?;
        let quantity = u64::try_from(self.quantity).map_err(|_| {
            CashierError::Other("Subscription quantity must be non-negative".into())
        })?;

        let existing = store
            .list_for(
                self.billable_id,
                Some(&self.billable_type),
                Some(&self.name),
            )
            .await?;
        if existing.iter().any(|subscription| {
            !matches!(
                subscription.stripe_status,
                SubscriptionStatus::Canceled | SubscriptionStatus::IncompleteExpired
            )
        }) {
            return Err(CashierError::Other(format!(
                "A subscription named {:?} already exists",
                self.name
            )));
        }

        // The same billable, name and previous generation share a Stripe idempotency key.
        // Stripe deduplicates concurrent requests and retries while it retains the key.
        let previous = existing
            .first()
            .map(|subscription| subscription.stripe_id.as_str());
        let scope = serde_json::to_vec(&(
            self.billable_id,
            &self.billable_type,
            &self.name,
            customer,
            previous,
        ))
        .map_err(|error| CashierError::Other(error.to_string()))?;
        let key = IdempotencyKey::new(format!(
            "cashier-subscription-{}",
            hex::encode(Sha256::digest(scope))
        ))
        .map_err(|error| CashierError::Other(error.to_string()))?;

        let item = CreateSubscriptionItems {
            price: Some(self.price),
            quantity: Some(quantity),
            ..Default::default()
        };
        let mut request = CreateSubscription::new()
            .customer(customer)
            .default_payment_method(payment_method)
            .items(vec![item]);
        if let Some(end) = self.trial_until {
            request =
                request.trial_end(CreateSubscriptionTrialEnd::Timestamp(end.unix_timestamp()));
        } else if let Some(days) = self.trial_days.or(config.trial_days) {
            let days = u32::try_from(days)
                .map_err(|_| CashierError::Other("Trial days must be non-negative".into()))?;
            if days > 0 {
                request = request.trial_period_days(days);
            }
        }
        if let Some(coupon) = self.coupon {
            request = request.discounts(vec![DiscountsDataParam {
                coupon: Some(coupon),
                ..Default::default()
            }]);
        }
        if !self.metadata.is_empty() {
            request = request.metadata(self.metadata);
        }

        let stripe = request
            .customize()
            .request_strategy(RequestStrategy::Idempotent(key))
            .send(client)
            .await?;
        let stripe_id = stripe.id.to_string();
        store
            .insert(self.billable_id, &self.billable_type, &self.name, stripe)
            .await
            .map_err(|error| match error {
                CashierError::DatabaseError(message) => CashierError::DatabaseError(format!(
                    "Saving Stripe subscription {stripe_id}: {message}"
                )),
                other => other,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{client, stripe_subscription};
    use sea_orm::{ConnectionTrait, Database, EntityTrait};
    use wiremock::{
        matchers::{body_string_contains, header_regex, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn builder() -> SubscriptionBuilder {
        SubscriptionBuilder::new(42, "primary", "price_fixture")
            .for_billable_type("account")
            .for_customer("cus_fixture")
            .quantity(2)
            .with_coupon("SAVE")
            .trial_days(7)
    }

    #[tokio::test]
    async fn stripe_creation_and_refresh_persist_subscription_and_items() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions"))
            .and(header_regex(
                "idempotency-key",
                "^cashier-subscription-[0-9a-f]{64}$",
            ))
            .and(body_string_contains("customer=cus_fixture"))
            .and(body_string_contains("default_payment_method=pm_fixture"))
            .and(body_string_contains("items[0][quantity]=2"))
            .and(body_string_contains("discounts[0][coupon]=SAVE"))
            .and(body_string_contains("trial_period_days=7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(stripe_subscription("trialing", 2)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/subscriptions/sub_fixture"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 4)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let config = CashierConfig {
            subscription_table: "cashier_subscriptions".into(),
            subscription_item_table: "cashier_items".into(),
            ..CashierConfig::default()
        };
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let store = SubscriptionStore::new(&database, &config);
        store.create_tables().await.unwrap();
        store.create_tables().await.unwrap();
        let client = client(&server);
        let mut subscription = builder()
            .create_with("pm_fixture", &store, &client, &config)
            .await
            .unwrap();
        assert_eq!(subscription.quantity, 2);
        assert_eq!(subscription.stripe_status, SubscriptionStatus::Trialing);
        assert!(subscription.id > 0);
        assert!(store
            .list_for(42, Some("other_model"), None)
            .await
            .unwrap()
            .is_empty());
        let rows = store
            .list_for(42, Some("account"), Some("primary"))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, subscription.id);
        assert!(builder()
            .create_with("pm_fixture", &store, &client, &config)
            .await
            .is_err());

        let item_before = database
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT id, quantity FROM cashier_items",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item_before.try_get::<i32>("", "quantity").unwrap(), 2);
        subscription.refresh_with(&store, &client).await.unwrap();

        let rows = store
            .list_for(42, Some("account"), Some("primary"))
            .await
            .unwrap();
        assert_eq!(rows[0].stripe_status, SubscriptionStatus::Active);
        assert_eq!(rows[0].quantity, 4);
        let item_after = database
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DbBackend::Sqlite,
                "SELECT id, quantity FROM cashier_items",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item_after.try_get::<i32>("", "quantity").unwrap(), 4);
        assert_eq!(
            item_before.try_get::<i64>("", "id").unwrap(),
            item_after.try_get::<i64>("", "id").unwrap()
        );
    }

    #[tokio::test]
    async fn resume_persists_grace_period_change_only_after_stripe_accepts() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 2)),
            )
            .expect(1)
            .mount(&provider)
            .await;
        let mut scheduled = stripe_subscription("active", 2);
        scheduled["cancel_at_period_end"] = true.into();
        scheduled["cancel_at"] = (OffsetDateTime::now_utc().unix_timestamp() + 3600).into();
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions/sub_fixture"))
            .and(body_string_contains("cancel_at_period_end=true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(scheduled))
            .expect(1)
            .mount(&provider)
            .await;
        let config = CashierConfig::default();
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let store = SubscriptionStore::new(&database, &config);
        store.create_tables().await.unwrap();
        let client = client(&provider);
        let mut subscription = builder()
            .create_with("pm_fixture", &store, &client, &config)
            .await
            .unwrap();
        assert!(matches!(
            subscription.resume_with(&store, &client).await,
            Err(CashierError::AlreadyCancelled)
        ));
        subscription
            .cancel_with(&store, &client, false)
            .await
            .unwrap();
        assert!(subscription.on_grace_period());
        assert!(store
            .subscription_for_id("account", 99, "sub_fixture")
            .await
            .is_err());

        provider.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions/sub_fixture"))
            .and(body_string_contains("cancel_at_period_end=false"))
            .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
                "error":{"type":"api_error","message":"fixture failure"}
            })))
            .expect(1)
            .mount(&provider)
            .await;
        assert!(subscription.resume_with(&store, &client).await.is_err());
        assert!(store
            .subscription_for_id("account", 42, "sub_fixture")
            .await
            .unwrap()
            .on_grace_period());

        provider.reset().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions/sub_fixture"))
            .and(body_string_contains("cancel_at_period_end=false"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 2)),
            )
            .expect(1)
            .mount(&provider)
            .await;
        subscription.resume_with(&store, &client).await.unwrap();
        assert!(subscription.ends_at.is_none());
        assert!(store
            .subscription_for_id("account", 42, "sub_fixture")
            .await
            .unwrap()
            .ends_at
            .is_none());
    }

    #[tokio::test]
    async fn failed_item_write_rolls_back_and_retry_reuses_stripe_idempotency_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/subscriptions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 2)),
            )
            .expect(2)
            .mount(&server)
            .await;

        let config = CashierConfig::default();
        let database = Database::connect("sqlite::memory:").await.unwrap();
        let store = SubscriptionStore::new(&database, &config);
        store.create_tables().await.unwrap();
        database.execute_unprepared(
            "CREATE TRIGGER reject_item BEFORE INSERT ON subscription_items BEGIN SELECT RAISE(ABORT, 'fixture failure'); END",
        ).await.unwrap();
        let client = client(&server);
        assert!(matches!(
            builder()
                .create_with("pm_fixture", &store, &client, &config)
                .await,
            Err(CashierError::DatabaseError(_))
        ));
        assert!(store
            .list_for(42, Some("account"), None)
            .await
            .unwrap()
            .is_empty());
        database
            .execute_unprepared("DROP TRIGGER reject_item")
            .await
            .unwrap();

        builder()
            .create_with("pm_fixture", &store, &client, &config)
            .await
            .unwrap();
        assert_eq!(
            crate::models::subscription_item::Entity::find()
                .all(&database)
                .await
                .unwrap()
                .len(),
            1
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests[0].headers["idempotency-key"],
            requests[1].headers["idempotency-key"]
        );
    }
}
