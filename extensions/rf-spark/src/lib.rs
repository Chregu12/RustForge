//! Stripe billing for RustForge applications.
//!
//! # Using a Stripe customer
//!
//! ```no_run
//! use rf_spark::{Spark, SparkConfig};
//!
//! - **Stripe Integration**: Full Stripe API support
//! - **Subscriptions**: Create, update, cancel, resume subscriptions
//! - **Payment Methods**: Manage credit cards and payment sources
//! - **Invoices**: Generate and send invoices
//! - **Webhooks**: Handle Stripe webhook events
//! - **Metered Billing**: Usage-based billing support
//! - **Trials**: Free trial periods
//! - **Coupons**: Discount codes and promotions
//!
//! # Stripe SDK migration
//!
//! Client arguments and `Spark::stripe()` use `stripe::Client` from
//! `async-stripe` 1.0.0-rc.10. Import converted SDK status types from
//! `stripe_core::PaymentIntentStatus` and
//! `stripe_billing::{InvoiceStatus, SubscriptionStatus}`. Exhaustive matches
//! on Spark's status enums must handle the new `Unknown` variant.
//! The SDK sends Stripe API version `2026-09-30.endive` through Hyper 1 and
//! a rustls provider limited to TLS 1.3 with pure ML-KEM.
//!
//! ## Customer coupons
//!
//! `customer::apply_coupon` sends the legacy customer-level `coupon` parameter
//! through the caller’s SDK client. `BillableContext::apply_coupon` uses
//! Stripe API version `2024-06-20` and requires confirmation from Stripe.
//! Subscription coupons use the current `discounts` field.
//!
//! ## Metered billing
//!
//! A recurring price for metered usage must be attached to a [Stripe billing meter].
//! `BillableContext::report_usage` records an event on that meter. Use
//! `report_usage_with_identifier` with a stable identifier when retrying events.
//! `usage_records` returns Stripe summaries of complete minutes within the
//! subscription item's current billing period. Stripe processes events
//! asynchronously and aggregates them by customer and meter.
//!
//! [Stripe billing meter]: https://docs.stripe.com/billing/subscriptions/usage-based/meters/configure
//!
//!
//! # Quick start
//!
//! ```no_run
//! use rf_spark::{Spark, SparkConfig};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let spark = Spark::try_new(SparkConfig {
//!         stripe_key: std::env::var("STRIPE_SECRET_KEY")?,
//!         ..Default::default()
//!     })?;
//!
//!     // Resolve both identifiers from the authenticated user's account record.
//!     let customer = spark.customer("local_account_id", "cus_account");
//!     let plans = customer.subscriptions().await?;
//!     for plan in plans {
//!         println!("{}", plan.name);
//!     }
//!     Ok(())
//! }
//! ```
//!
//! Enable the `portal` feature to mount the Stripe or Paddle dashboard under
//! the application's authenticated session and account-resolution middleware.

use async_trait::async_trait;
use jiff::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod customer;
mod stripe_client;
pub use stripe_client::StripeClient;
pub mod invoice;
mod metering;
pub mod payment;
pub mod subscription;
pub mod webhook;

#[cfg(feature = "paddle")]
pub use rf_cashier::paddle;

pub use customer::Customer;
pub use invoice::{Invoice, InvoiceBuilder};
pub use payment::{PaymentIntent, PaymentMethod};
pub use subscription::{Subscription, SubscriptionBuilder, SubscriptionStatus};
pub use webhook::{WebhookEvent, WebhookHandler};

/// Spark error types
#[derive(Debug, Error)]
pub enum SparkError {
    #[error("Stripe error: {0}")]
    StripeError(String),

    #[error("Customer not found: {0}")]
    CustomerNotFound(String),

    #[error("Subscription error: {0}")]
    SubscriptionError(String),

    #[error("Payment error: {0}")]
    PaymentError(String),

    #[error("Webhook error: {0}")]
    WebhookError(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("Invalid request: {0}")]
    InvalidRequest(String),
}

impl From<stripe::StripeError> for SparkError {
    fn from(error: stripe::StripeError) -> Self {
        let message = match error {
            stripe::StripeError::Stripe(_, status) => format!("HTTP {status}"),
            stripe::StripeError::JSONDeserialize(_) => "invalid Stripe response".into(),
            stripe::StripeError::ClientError(_) => "Stripe transport failed".into(),
            stripe::StripeError::ConfigError(_) => "invalid Stripe configuration".into(),
            stripe::StripeError::Timeout => "Stripe request timed out".into(),
        };
        Self::StripeError(message)
    }
}

pub type SparkResult<T> = Result<T, SparkError>;

fn validate_stripe_id<'a>(id: &'a str, prefixes: &[&str]) -> SparkResult<&'a str> {
    if prefixes.iter().any(|prefix| id.starts_with(prefix))
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        Ok(id)
    } else {
        Err(SparkError::InvalidRequest(
            "Invalid Stripe ID format".into(),
        ))
    }
}

/// Spark configuration
#[derive(Clone)]
pub struct SparkConfig {
    /// Stripe secret key
    pub stripe_key: String,
    /// Stripe webhook signing secret
    pub webhook_secret: String,
    /// Currency (e.g., "usd", "eur")
    pub currency: String,
    /// Default trial days
    pub trial_days: u32,
    /// Prorate when changing plans
    pub prorate: bool,
    /// Invoice prefix
    pub invoice_prefix: String,
}

impl std::fmt::Debug for SparkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SparkConfig")
            .field("currency", &self.currency)
            .field("trial_days", &self.trial_days)
            .field("prorate", &self.prorate)
            .finish_non_exhaustive()
    }
}

impl Default for SparkConfig {
    fn default() -> Self {
        Self {
            stripe_key: String::new(),
            webhook_secret: String::new(),
            currency: "usd".to_string(),
            trial_days: 0,
            prorate: true,
            invoice_prefix: "INV-".to_string(),
        }
    }
}

/// Billable trait for entities that can be billed
#[async_trait]
pub trait Billable: Send + Sync {
    /// Get the Stripe customer ID
    fn stripe_id(&self) -> Option<&str>;

    /// Get the entity's email
    fn email(&self) -> &str;

    /// Get the entity's name
    fn name(&self) -> Option<&str> {
        None
    }

    /// Set the Stripe customer ID
    async fn set_stripe_id(&mut self, id: &str) -> SparkResult<()>;
}

/// Main Spark instance
pub struct Spark {
    config: SparkConfig,
    stripe: StripeClient,
}

impl Spark {
    /// Create a new Spark instance
    pub fn new(config: SparkConfig) -> Self {
        Self::try_new(config).expect("Stripe transport initialization failed")
    }

    /// Check the rustls provider and configuration before opening a connection.
    pub fn try_new(config: SparkConfig) -> SparkResult<Self> {
        rf_tls::install_default_provider().map_err(|e| SparkError::ConfigError(e.to_string()))?;
        let stripe = stripe::ClientBuilder::new(config.stripe_key.clone())
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|_| SparkError::ConfigError("Cannot initialize Stripe".into()))?;
        Ok(Self::with_sdk(config, stripe, stripe_client::STRIPE_BASE))
    }

    fn with_sdk(config: SparkConfig, sdk: stripe::Client, base: &str) -> Self {
        let stripe = StripeClient::from_sdk(sdk, config.stripe_key.clone(), base);
        Self { config, stripe }
    }

    /// Get a billable user context
    pub fn user(&self, user_id: &str) -> BillableContext<'_> {
        BillableContext {
            spark: self,
            user_id: user_id.to_string(),
            stripe_customer_id: None,
        }
    }

    /// Get a billable user context with existing Stripe ID
    pub fn customer(&self, user_id: &str, stripe_id: &str) -> BillableContext<'_> {
        BillableContext {
            spark: self,
            user_id: user_id.to_string(),
            stripe_customer_id: Some(stripe_id.to_string()),
        }
    }

    /// Verify a webhook signature
    pub fn verify_webhook(&self, payload: &str, signature: &str) -> SparkResult<WebhookEvent> {
        webhook::verify_signature(payload, signature, &self.config.webhook_secret)
    }

    /// Get webhook handler
    pub fn webhooks(&self) -> WebhookHandler {
        WebhookHandler::new(self.config.webhook_secret.clone())
    }

    /// Get Stripe client
    pub fn stripe(&self) -> &stripe::Client {
        self.stripe.sdk()
    }

    /// Get configuration
    pub fn config(&self) -> &SparkConfig {
        &self.config
    }
}

/// Context for a billable user
pub struct BillableContext<'a> {
    spark: &'a Spark,
    user_id: String,
    stripe_customer_id: Option<String>,
}

impl<'a> BillableContext<'a> {
    /// Create or get a Stripe customer
    pub async fn create_or_get_customer(
        &self,
        email: &str,
        name: Option<&str>,
    ) -> SparkResult<Customer> {
        customer::create_or_get(
            self.spark.stripe(),
            self.stripe_customer_id.as_deref(),
            email,
            name,
        )
        .await
    }

    /// Start building a new subscription
    pub fn new_subscription(&self, name: &str, price_id: &str) -> SubscriptionBuilder<'a> {
        SubscriptionBuilder::new(
            self.spark,
            &self.user_id,
            self.stripe_customer_id.as_deref(),
            name,
            price_id,
        )
    }

    /// Check if user is subscribed to a plan
    pub async fn subscribed(&self, name: &str) -> SparkResult<bool> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::is_subscribed(self.spark.stripe(), stripe_id, name).await
        } else {
            Ok(false)
        }
    }

    /// Check if user is on trial
    pub async fn on_trial(&self, name: &str) -> SparkResult<bool> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::is_on_trial(self.spark.stripe(), stripe_id, name).await
        } else {
            Ok(false)
        }
    }

    /// Check if subscription has ended
    pub async fn ended(&self, name: &str) -> SparkResult<bool> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::has_ended(self.spark.stripe(), stripe_id, name).await
        } else {
            Ok(true)
        }
    }

    /// Get the current subscription
    pub async fn subscription(&self, name: &str) -> SparkResult<Option<Subscription>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::get_subscription(self.spark.stripe(), stripe_id, name).await
        } else {
            Ok(None)
        }
    }

    /// Get all subscriptions
    pub async fn subscriptions(&self) -> SparkResult<Vec<Subscription>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::list_subscriptions(self.spark.stripe(), stripe_id).await
        } else {
            Ok(vec![])
        }
    }

    /// Cancel a subscription
    pub async fn cancel_subscription(&self, name: &str) -> SparkResult<()> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::cancel(self.spark.stripe(), stripe_id, name).await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// End a subscription immediately instead of scheduling cancellation.
    pub async fn cancel_subscription_now(&self, name: &str) -> SparkResult<()> {
        let customer = self
            .stripe_customer_id
            .as_deref()
            .ok_or_else(|| SparkError::CustomerNotFound(self.user_id.clone()))?;
        subscription::cancel_now(self.spark.stripe(), customer, name).await
    }

    /// Remove an active subscription's scheduled cancellation.
    pub async fn resume_subscription(&self, name: &str) -> SparkResult<()> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::resume(self.spark.stripe(), stripe_id, name).await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Swap to a different plan
    pub async fn swap_subscription(
        &self,
        name: &str,
        new_price_id: &str,
    ) -> SparkResult<Subscription> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            subscription::swap(
                self.spark.stripe(),
                stripe_id,
                name,
                new_price_id,
                self.spark.config.prorate,
            )
            .await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Add a payment method
    pub async fn add_payment_method(&self, payment_method_id: &str) -> SparkResult<PaymentMethod> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            payment::add_payment_method(self.spark.stripe(), stripe_id, payment_method_id).await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Get default payment method
    pub async fn default_payment_method(&self) -> SparkResult<Option<PaymentMethod>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            payment::get_default_payment_method(self.spark.stripe(), stripe_id).await
        } else {
            Ok(None)
        }
    }

    /// Update default payment method
    pub async fn update_default_payment_method(&self, payment_method_id: &str) -> SparkResult<()> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            payment::set_default_payment_method(self.spark.stripe(), stripe_id, payment_method_id)
                .await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Get all payment methods
    pub async fn payment_methods(&self) -> SparkResult<Vec<PaymentMethod>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            payment::list_payment_methods(self.spark.stripe(), stripe_id).await
        } else {
            Ok(vec![])
        }
    }

    /// Delete a payment method
    pub async fn delete_payment_method(&self, payment_method_id: &str) -> SparkResult<()> {
        let customer = self
            .stripe_customer_id
            .as_deref()
            .ok_or_else(|| SparkError::CustomerNotFound(self.user_id.clone()))?;
        payment::ensure_payment_method_owner(self.spark.stripe(), customer, payment_method_id)
            .await?;
        payment::delete_payment_method(self.spark.stripe(), payment_method_id).await
    }

    /// Get invoices
    pub async fn invoices(&self) -> SparkResult<Vec<Invoice>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            invoice::list_invoices(self.spark.stripe(), stripe_id).await
        } else {
            Ok(vec![])
        }
    }

    /// Get upcoming invoice
    pub async fn upcoming_invoice(&self) -> SparkResult<Option<Invoice>> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            invoice::get_upcoming(self.spark.stripe(), stripe_id).await
        } else {
            Ok(None)
        }
    }

    /// Download invoice PDF
    pub async fn download_invoice(&self, invoice_id: &str) -> SparkResult<String> {
        let customer = self
            .stripe_customer_id
            .as_deref()
            .ok_or_else(|| SparkError::CustomerNotFound(self.user_id.clone()))?;
        invoice::get_pdf_url_for(self.spark.stripe(), customer, invoice_id).await
    }

    /// Charge a one-time amount
    pub async fn charge(&self, amount: Decimal, description: &str) -> SparkResult<PaymentIntent> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            payment::create_charge(
                self.spark.stripe(),
                stripe_id,
                amount,
                &self.spark.config.currency,
                description,
            )
            .await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Refund a charge
    pub async fn refund(
        &self,
        payment_intent_id: &str,
        amount: Option<Decimal>,
    ) -> SparkResult<()> {
        let customer = self
            .stripe_customer_id
            .as_deref()
            .ok_or_else(|| SparkError::CustomerNotFound(self.user_id.clone()))?;
        payment::ensure_charge_owner(self.spark.stripe(), customer, payment_intent_id).await?;
        payment::create_refund(self.spark.stripe(), payment_intent_id, amount).await
    }

    /// Report metered usage
    pub async fn report_usage(
        &self,
        subscription_item_id: &str,
        quantity: i64,
        timestamp: Option<Timestamp>,
    ) -> SparkResult<()> {
        self.meter_usage(subscription_item_id)
            .await?
            .report(quantity, timestamp, None)
            .await
    }

    /// Report metered usage with a caller-supplied Stripe event identifier for safe retries.
    pub async fn report_usage_with_identifier(
        &self,
        subscription_item_id: &str,
        quantity: i64,
        timestamp: Option<Timestamp>,
        identifier: &str,
    ) -> SparkResult<()> {
        self.meter_usage(subscription_item_id)
            .await?
            .report(quantity, timestamp, Some(identifier))
            .await
    }

    /// Get Stripe meter summaries for complete minutes in the current billing period.
    pub async fn usage_records(
        &self,
        subscription_item_id: &str,
    ) -> SparkResult<Vec<subscription::UsageRecord>> {
        self.meter_usage(subscription_item_id).await?.list().await
    }

    async fn meter_usage(
        &self,
        subscription_item_id: &str,
    ) -> SparkResult<metering::MeterUsage<'_>> {
        let customer = self
            .stripe_customer_id
            .as_deref()
            .ok_or_else(|| SparkError::CustomerNotFound(self.user_id.clone()))?;
        metering::MeterUsage::load(self.spark.stripe(), subscription_item_id, Some(customer)).await
    }

    /// Apply a coupon
    pub async fn apply_coupon(&self, coupon_code: &str) -> SparkResult<()> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            self.spark.stripe.apply_coupon(stripe_id, coupon_code).await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }

    /// Get billing portal URL
    pub async fn billing_portal_url(&self, return_url: &str) -> SparkResult<String> {
        if let Some(ref stripe_id) = self.stripe_customer_id {
            customer::create_billing_portal_session(self.spark.stripe(), stripe_id, return_url)
                .await
        } else {
            Err(SparkError::CustomerNotFound(self.user_id.clone()))
        }
    }
}

/// Plan/Price information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub name: String,
    pub price: Decimal,
    pub currency: String,
    pub interval: BillingInterval,
    pub features: Vec<String>,
}

/// Billing interval
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BillingInterval {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

impl BillingInterval {
    pub fn to_stripe(&self) -> &'static str {
        match self {
            BillingInterval::Daily => "day",
            BillingInterval::Weekly => "week",
            BillingInterval::Monthly => "month",
            BillingInterval::Yearly => "year",
        }
    }
}

fn stripe_timestamp(field: &str, seconds: i64) -> SparkResult<Timestamp> {
    Timestamp::from_second(seconds)
        .map_err(|_| SparkError::StripeError(format!("Invalid {field} timestamp")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spark_config_default() {
        let config = SparkConfig::default();
        assert_eq!(config.currency, "usd");
        assert!(config.prorate);
    }

    #[test]
    fn test_billing_interval() {
        assert_eq!(BillingInterval::Monthly.to_stripe(), "month");
        assert_eq!(BillingInterval::Yearly.to_stripe(), "year");
    }
}

#[cfg(test)]
mod billing_tests;

#[cfg(feature = "portal")]
pub mod portal;
