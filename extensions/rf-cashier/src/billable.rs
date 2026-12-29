//! Billable trait for models that can be charged

use crate::checkout::{CheckoutBuilder, CheckoutSession};
use crate::customer::retrieve_customer;
use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use crate::invoice::InvoiceBuilder;
use crate::payment::PaymentMethodBuilder;
use crate::portal::PortalSession;
use crate::subscription::{Subscription, SubscriptionBuilder};
use async_trait::async_trait;
use stripe_core::customer::CreateCustomer;
use stripe_core::{Customer as StripeCustomer, PaymentIntent as StripePaymentIntent};
use stripe_payment::payment_method::{ListPaymentMethod, ListPaymentMethodType};
use stripe_payment::PaymentMethod as StripePaymentMethod;
use time::OffsetDateTime;

/// Trait for models that can be billed (like User)
#[async_trait]
pub trait Billable: Send + Sync {
    /// Get the billable's unique identifier
    fn billable_id(&self) -> i64;

    /// Persisted model type used to distinguish billables with the same numeric ID.
    ///
    /// Override this with a stable label if a model can be renamed or moved.
    fn billable_type(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Get the billable's email
    fn billable_email(&self) -> &str;

    /// Get the billable's name (optional)
    fn billable_name(&self) -> Option<&str> {
        None
    }

    /// Get the Stripe customer ID
    fn stripe_id(&self) -> Option<&str>;

    /// Set the Stripe customer ID
    async fn set_stripe_id(&mut self, stripe_id: &str) -> CashierResult<()>;

    /// Get the default payment method type
    fn pm_type(&self) -> Option<&str>;

    /// Get the last four digits of the default payment method
    fn pm_last_four(&self) -> Option<&str>;

    /// Get the trial end date
    fn trial_ends_at(&self) -> Option<OffsetDateTime>;

    /// Check if the billable has a Stripe customer ID
    fn has_stripe_id(&self) -> bool {
        self.stripe_id().is_some()
    }

    /// Check if on trial
    fn on_trial(&self) -> bool {
        if let Some(trial_ends) = self.trial_ends_at() {
            trial_ends > OffsetDateTime::now_utc()
        } else {
            false
        }
    }

    /// Check if on a generic trial (not subscription-specific)
    fn on_generic_trial(&self) -> bool {
        self.on_trial()
    }
}

/// Extension trait with Stripe operations
#[async_trait]
pub trait BillableExt: Billable {
    /// Create or get the Stripe customer
    async fn create_or_get_stripe_customer(&mut self) -> CashierResult<StripeCustomer> {
        if self.has_stripe_id() {
            self.as_stripe_customer().await
        } else {
            self.create_as_stripe_customer().await
        }
    }

    /// Create a new Stripe customer
    async fn create_as_stripe_customer(&mut self) -> CashierResult<StripeCustomer> {
        let client = crate::config::get_config().try_stripe_client()?;

        let mut request = CreateCustomer::new().email(self.billable_email());
        if let Some(name) = self.billable_name() {
            request = request.name(name);
        }

        let customer = request.send(&client).await?;

        self.set_stripe_id(customer.id.as_ref()).await?;

        Ok(customer)
    }

    /// Get the Stripe customer
    async fn as_stripe_customer(&self) -> CashierResult<StripeCustomer> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().try_stripe_client()?;

        retrieve_customer(&client, stripe_id).await
    }

    /// Start building a new subscription
    fn new_subscription(&self, name: &str, price: &str) -> SubscriptionBuilder {
        let builder = SubscriptionBuilder::new(self.billable_id(), name, price)
            .for_billable_type(self.billable_type());
        if let Some(customer) = self.stripe_id() {
            builder.for_customer(customer)
        } else {
            builder
        }
    }

    /// Get a subscription by name
    async fn subscription(&self, name: &str) -> CashierResult<Option<Subscription>> {
        Subscription::find_by_name_for(self.billable_type(), self.billable_id(), name).await
    }

    /// Check if subscribed to a specific plan
    async fn subscribed(&self, name: &str) -> CashierResult<bool> {
        if let Some(sub) = self.subscription(name).await? {
            Ok(sub.is_active())
        } else {
            Ok(false)
        }
    }

    /// Check if subscribed to any plan
    async fn subscribed_to_any(&self) -> CashierResult<bool> {
        let subs = Subscription::find_all_for(self.billable_type(), self.billable_id()).await?;
        Ok(subs.iter().any(|s| s.is_active()))
    }

    /// Create a one-time charge
    async fn charge(
        &self,
        amount: i64,
        payment_method: &str,
    ) -> CashierResult<StripePaymentIntent> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let config = crate::config::get_config();
        crate::payment::charge_for(
            &config.try_stripe_client()?,
            stripe_id,
            amount,
            payment_method,
            &config.currency,
        )
        .await
    }

    /// Retrieve this billable's PaymentIntent so an authenticated frontend can
    /// complete any required confirmation with Stripe.js, or read its latest status.
    /// Treat the returned client secret as a credential for the owning user.
    async fn payment_for_confirmation(
        &self,
        payment_intent: &str,
    ) -> CashierResult<StripePaymentIntent> {
        let customer = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().try_stripe_client()?;
        crate::payment::payment_for(&client, customer, payment_intent).await
    }

    /// Refund all or part of this billable's captured Stripe payment.
    /// Reuse the operation ID when retrying the same refund.
    async fn refund_payment(
        &self,
        payment_intent: &str,
        amount: Option<i64>,
        operation_id: &str,
    ) -> CashierResult<crate::Refund> {
        let customer = self.stripe_id().ok_or(CashierError::NotBillable)?;
        crate::refund::refund_for(
            &crate::config::get_config().try_stripe_client()?,
            customer,
            payment_intent,
            amount,
            operation_id,
        )
        .await
    }

    /// Create an invoice for a one-time amount
    fn invoice_for(&self, amount: i64, description: &str) -> InvoiceBuilder {
        InvoiceBuilder::new(self.billable_id(), amount, description)
    }

    /// Start a checkout session
    fn checkout(&self, price: &str) -> CheckoutBuilder {
        CheckoutBuilder::new(self.billable_id(), price).for_billable_type(self.billable_type())
    }

    /// Create a hosted Stripe Checkout for this billable and record its ownership.
    async fn create_checkout(
        &self,
        price: &str,
        operation_id: &str,
        success_url: &str,
    ) -> CashierResult<CheckoutSession> {
        let customer = self.stripe_id().ok_or(CashierError::NotBillable)?;
        self.checkout(price)
            .success_url(success_url)
            .create_tracked(customer, operation_id)
            .await
    }

    /// Get billing portal URL
    async fn billing_portal_url(&self, return_url: &str) -> CashierResult<String> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let session = PortalSession::create(stripe_id, return_url).await?;
        Ok(session.url)
    }

    /// Add a payment method
    fn add_payment_method(&self, payment_method_id: &str) -> PaymentMethodBuilder {
        PaymentMethodBuilder::new(self.billable_id(), payment_method_id)
    }

    /// Get all payment methods
    async fn payment_methods(&self) -> CashierResult<Vec<StripePaymentMethod>> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().try_stripe_client()?;

        let methods = ListPaymentMethod::new()
            .customer(validate_stripe_id(stripe_id, &["cus_"])?)
            .type_(ListPaymentMethodType::Card)
            .send(&client)
            .await?;

        Ok(methods.data)
    }

    /// Set the default payment method
    async fn update_default_payment_method(
        &mut self,
        payment_method_id: &str,
    ) -> CashierResult<()> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().try_stripe_client()?;

        crate::payment::set_default_payment_method(&client, stripe_id, payment_method_id).await
    }
}

// Blanket implementation for all Billable types
impl<T: Billable> BillableExt for T {}
