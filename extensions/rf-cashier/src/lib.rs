//! Stripe customer, payment, checkout and invoice helpers for RustForge.
//!
//! Set `STRIPE_SECRET` for the shared client or install [`CashierConfig`] with
//! [`config::set_config`] before using it. Keep secret keys on the server.
//!
//! ```no_run
//! use rf_cashier::{CashierResult, CheckoutBuilder, CustomerBuilder};
//!
//! async fn checkout() -> CashierResult<String> {
//!     let customer = CustomerBuilder::new(42)
//!         .email("ada@example.org")
//!         .with_metadata("user_id", "42")
//!         .create().await?;
//!     let session = CheckoutBuilder::new(42, "price_example")
//!         .as_subscription()
//!         .success_url("https://example.org/orders/complete")
//!         .cancel_url("https://example.org/orders")
//!         .create(customer.id.as_str()).await?;
//!     Ok(session.url)
//! }
//! ```
//!
//! # Migrating from async-stripe 0.41
//!
//! The beta extension requires Rust 1.89 and async-stripe 1.0.0-rc.10.
//! If your application passes SDK values directly, update its dependencies
//! together. Customer and payment intent values come from `stripe_core`,
//! payment methods from `stripe_payment`, invoices and subscriptions from
//! `stripe_billing`. These crates are re-exported here. For low-level
//! requests, use the resource's generated request builder and `.send(&client)`.
//! Subscription statuses unknown to this version map to
//! [`SubscriptionStatus::Unknown`] and never confer active status.
//!
//! Invoices start as isolated drafts. Automatic processing starts only after
//! the requested line has been added. A failure can leave a draft in Stripe.
//! Review it before retrying an interrupted operation.
//!
//! # Application responsibilities
//!
//! Persist your customer and subscription IDs. Cashier's subscription lookup
//! and creation hooks still need application database integration.
//! Configure a [`WebhookEndpoint`] to verify and accept Stripe snapshot events.
//! See the [webhook module](mod@webhook) for routing and retry semantics.

pub mod billable;
pub mod checkout;
pub mod config;
pub mod customer;
pub mod errors;
pub mod invoice;
pub mod models;
pub mod payment;
pub mod portal;
pub mod subscription;
pub mod webhook;

pub use billable::{Billable, BillableExt};
pub use checkout::{CheckoutBuilder, CheckoutSession};
pub use config::CashierConfig;
pub use customer::CustomerBuilder;
pub use errors::{CashierError, CashierResult};
pub use invoice::{Invoice, InvoiceBuilder};
pub use payment::{PaymentMethod, PaymentMethodBuilder};
pub use portal::PortalSession;
pub use subscription::{Subscription, SubscriptionBuilder, SubscriptionStatus};
pub use webhook::{webhook_handler, WebhookEndpoint, WebhookEvent, WebhookPayload};
pub use {stripe_billing, stripe_core, stripe_payment};

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        webhook_handler, Billable, BillableExt, CashierConfig, CashierError, CashierResult,
        CheckoutBuilder, CheckoutSession, CustomerBuilder, Invoice, InvoiceBuilder, PaymentMethod,
        PaymentMethodBuilder, PortalSession, Subscription, SubscriptionBuilder, SubscriptionStatus,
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

    /// Get current configuration
    pub fn config() -> &'static CashierConfig {
        config::get_config()
    }

    /// Get the Stripe secret key
    pub fn stripe_key() -> &'static str {
        &Cashier::config().stripe_secret
    }

    /// POST route for an Axum [`WebhookEndpoint`] extension.
    /// A missing endpoint yields HTTP 503. [`WebhookEndpoint::route`] adds the
    /// extension directly on this route.
    pub fn webhook() -> axum::routing::MethodRouter {
        axum::routing::post(webhook_handler)
    }
}
