//! Stripe customer, payment, checkout and invoice helpers for RustForge.
//!
//! Set `STRIPE_SECRET` for the shared client or install [`CashierConfig`] with
//! [`config::set_config`] before using it. Keep secret keys on the server.
//!
//! - **Subscriptions**: Create, update, cancel, and resume subscriptions
//! - **One-time Charges**: Process single payments
//! - **Payment Methods**: Manage customer payment methods
//! - **Invoices**: Generate and retrieve invoices
//! - **Checkout Sessions**: Create Stripe Checkout sessions
//! - **Customer Portal**: Redirect to Stripe billing portal
//! - **Webhooks**: Handle Stripe webhooks
//! - **Trial Periods**: Support for subscription trials
//!
//! The [`paddle`] module handles signed Paddle Billing webhooks and local records.
//!
//! ## Stripe SDK migration
//!
//! The client and error type remain available as `stripe::Client` and
//! `stripe::StripeError` from `async-stripe` 1.0.0-rc.10. Import exposed
//! response types from their API crates: `stripe_core::{Customer, PaymentIntent}`,
//! `stripe_payment::PaymentMethod`, and `stripe_billing::{Invoice, SubscriptionStatus}`.
//! Direct SDK calls use the request builders in each resource module and
//! `.send(&client).await`. The SDK sends Stripe API version `2026-09-30.endive` through Hyper 1 and
//! a rustls provider limited to TLS 1.3 with pure ML-KEM.
//! Exhaustive matches on Cashier's `SubscriptionStatus` must handle `Unknown`.
//!
//! ## Persistent subscriptions
//!
//! Pass an existing SeaORM connection to Cashier. The application enables
//! the SeaORM SQL driver for its database and controls when migrations run.
//! Existing tables need a unique constraint on `stripe_id` in each table.
//!
//! ```no_run
//! use rf_cashier::{Billable, BillableExt, Cashier, CashierConfig, CashierResult, Subscription};
//! use sea_orm::DatabaseConnection;
//!
//! async fn setup(config: CashierConfig, database: DatabaseConnection) -> CashierResult<()> {
//!     Cashier::configure(config);
//!     Cashier::create_subscription_tables(&database).await?;
//!     Cashier::configure_database(database)
//! }
//!
//! async fn subscribe(
//!     user: &mut impl Billable,
//!     payment_method: &str,
//! ) -> CashierResult<Subscription> {
//!     user.create_or_get_stripe_customer().await?;
//!     user.new_subscription("default", "price_xxx")
//!         .create(payment_method)
//!         .await
//! }
//! ```
//!
//! The payment method must already belong to that Stripe customer. `BillableExt`
//! scopes reads by `Billable::billable_type` and the numeric ID. If a model's
//! Rust type name can change, override `billable_type` with a stable label.
//! `Cashier::webhook()` refreshes linked subscriptions from Stripe. Use
//! `Subscription::refresh` for a manual reconciliation.
//!
//! Subscription creation retries reuse a Stripe idempotency key. If a database
//! write fails after Stripe creates a subscription, retry with the same input
//! while Stripe retains that key. Reconcile the Stripe subscription before
//! retrying after the idempotency window.
//!
//! ## Webhook Handling
//!
//! Configure the endpoint signing secret, the database and the tables before
//! exposing the route. The subscription and event receipt commit together.
//!
//! ```rust,no_run
//! use rf_cashier::Cashier;
//! use axum::Router;
//!
//! let app: Router = Router::new().route("/stripe/webhook", Cashier::webhook());
//! ```

pub mod billable;
pub mod checkout;
pub mod config;
pub mod customer;
pub mod errors;
pub mod invoice;
pub mod models;
pub mod paddle;
pub mod payment;
pub mod portal;
mod refund;
mod store;
pub use refund::Refund;
pub mod subscription;
#[cfg(test)]
mod test_fixtures;
pub mod webhook;

pub use billable::{Billable, BillableExt};
pub use checkout::{CheckoutBuilder, CheckoutSession, CheckoutState, RecordedCheckout};
pub use config::CashierConfig;
pub use customer::CustomerBuilder;
pub use errors::{CashierError, CashierResult};
pub use invoice::{Invoice, InvoiceBuilder};
pub use payment::{PaymentMethod, PaymentMethodBuilder};
pub use portal::PortalSession;
pub use subscription::{StripeProration, Subscription, SubscriptionBuilder, SubscriptionStatus};
pub use webhook::{
    webhook_endpoint_handler, webhook_handler, WebhookEndpoint, WebhookEvent, WebhookPayload,
};

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        webhook_endpoint_handler, webhook_handler, Billable, BillableExt, CashierConfig,
        CashierError, CashierResult, CheckoutBuilder, CheckoutSession, CheckoutState,
        CustomerBuilder, Invoice, InvoiceBuilder, PaymentMethod, PaymentMethodBuilder,
        PortalSession, RecordedCheckout, Subscription, SubscriptionBuilder, SubscriptionStatus,
        WebhookEndpoint, WebhookEvent, WebhookPayload,
    };
}

/// Cashier facade for static configuration access
pub struct Cashier;

impl Cashier {
    /// Initialize Cashier with configuration
    pub fn configure(config: CashierConfig) -> &'static CashierConfig {
        config::set_config(config)
    }

    /// Register the SeaORM connection used for persistent subscription state.
    pub fn configure_database(database: sea_orm::DatabaseConnection) -> CashierResult<()> {
        store::configure_database(database)
    }

    /// Create the configured subscription and item tables if they do not exist.
    pub async fn create_subscription_tables(
        database: &sea_orm::DatabaseConnection,
    ) -> CashierResult<()> {
        store::SubscriptionStore::new(database, Self::config())
            .create_tables()
            .await
    }

    /// Read a recorded Stripe Checkout only for its original billable.
    pub async fn checkout_for(
        billable: &impl Billable,
        checkout_id: &str,
    ) -> CashierResult<Option<RecordedCheckout>> {
        store::subscription_store()?
            .checkout_for(
                billable.billable_type(),
                billable.billable_id(),
                checkout_id,
            )
            .await
    }

    /// Cancel a Stripe subscription belonging to the given authenticated billable.
    pub async fn cancel_subscription_for(
        billable: &impl Billable,
        subscription_id: &str,
        immediately: bool,
    ) -> CashierResult<Subscription> {
        let store = store::subscription_store()?;
        let mut subscription = store
            .subscription_for_id(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?;
        let client = Self::config().try_stripe_client()?;
        subscription
            .cancel_with(&store, &client, immediately)
            .await?;
        Ok(subscription)
    }

    /// Resume the owned subscription during a scheduled cancellation's grace period.
    pub async fn resume_subscription_for(
        billable: &impl Billable,
        subscription_id: &str,
    ) -> CashierResult<Subscription> {
        let store = store::subscription_store()?;
        let mut subscription = store
            .subscription_for_id(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?;
        subscription
            .resume_with(&store, &Self::config().try_stripe_client()?)
            .await?;
        Ok(subscription)
    }

    /// Change the first price of a Stripe subscription owned by the given billable.
    pub async fn change_subscription_price_for(
        billable: &impl Billable,
        subscription_id: &str,
        price: &str,
        proration: StripeProration,
    ) -> CashierResult<Subscription> {
        let store = store::subscription_store()?;
        let mut subscription = store
            .subscription_for_id(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?;
        subscription
            .change_price_with(
                &store,
                &Self::config().try_stripe_client()?,
                price,
                proration,
            )
            .await?;
        Ok(subscription)
    }

    /// Get current configuration
    pub fn config() -> &'static CashierConfig {
        config::get_config()
    }

    /// Get the Stripe secret key
    pub fn stripe_key() -> &'static str {
        &Cashier::config().stripe_secret
    }

    /// POST route for an Axum [`WebhookEndpoint`] extension.
    /// Without an extension, the route uses the configured subscription webhook.
    pub fn webhook() -> axum::routing::MethodRouter {
        axum::routing::post(webhook::route_webhook)
    }
}

// Keep the existing Rust variant spelling in Cashier's serialized results.
fn stripe_variant_name(value: &str) -> String {
    value
        .split('_')
        .flat_map(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase())
                .into_iter()
                .chain(chars)
        })
        .collect()
}
