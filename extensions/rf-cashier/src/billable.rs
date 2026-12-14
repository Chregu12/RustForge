//! Billable trait for models that can be charged

use crate::checkout::CheckoutBuilder;
use crate::errors::parse_id;
use crate::errors::{CashierError, CashierResult};
use crate::invoice::InvoiceBuilder;
use crate::payment::PaymentMethodBuilder;
use crate::portal::PortalSession;
use crate::subscription::{Subscription, SubscriptionBuilder};
use async_trait::async_trait;
use stripe_core::{
    customer::CreateCustomer,
    payment_intent::{CreatePaymentIntent, CreatePaymentIntentOffSession},
    CustomerId,
};
use stripe_types::Currency;
use time::OffsetDateTime;

/// Trait for models that can be billed (like User)
#[async_trait]
pub trait Billable: Send + Sync {
    /// Get the billable's unique identifier
    fn billable_id(&self) -> i64;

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
    async fn create_or_get_stripe_customer(&mut self) -> CashierResult<stripe_core::Customer> {
        if self.stripe_id().is_some() {
            self.as_stripe_customer().await
        } else {
            self.create_as_stripe_customer().await
        }
    }

    /// Create a new Stripe customer
    async fn create_as_stripe_customer(&mut self) -> CashierResult<stripe_core::Customer> {
        let client = crate::config::get_config().stripe_client();

        let mut params = CreateCustomer::new().email(self.billable_email());
        if let Some(name) = self.billable_name() {
            params = params.name(name);
        }
        let customer = params.send(&client).await?;
        self.set_stripe_id(customer.id.as_ref()).await?;

        Ok(customer)
    }

    /// Get the Stripe customer
    async fn as_stripe_customer(&self) -> CashierResult<stripe_core::Customer> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().stripe_client();

        use stripe_core::customer::{RetrieveCustomer, RetrieveCustomerReturned};
        match RetrieveCustomer::new(parse_id::<CustomerId>(stripe_id)?)
            .send(&client)
            .await?
        {
            RetrieveCustomerReturned::Customer(customer) => Ok(customer),
            RetrieveCustomerReturned::DeletedCustomer(_) => {
                Err(CashierError::CustomerNotFound(stripe_id.to_owned()))
            }
        }
    }

    /// Start building a new subscription
    fn new_subscription(&self, name: &str, price: &str) -> SubscriptionBuilder {
        SubscriptionBuilder::new(self.billable_id(), name, price)
    }

    /// Get a subscription by name
    async fn subscription(&self, name: &str) -> CashierResult<Option<Subscription>> {
        Subscription::find_by_name(self.billable_id(), name).await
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
        let subs = Subscription::find_all(self.billable_id()).await?;
        Ok(subs.iter().any(|s| s.is_active()))
    }

    /// Create a one-time charge
    async fn charge(
        &self,
        amount: i64,
        payment_method: &str,
    ) -> CashierResult<stripe_core::PaymentIntent> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().stripe_client();

        let customer: CustomerId = parse_id(stripe_id)?;
        let method: stripe_payment::PaymentMethodId = parse_id(payment_method)?;
        Ok(CreatePaymentIntent::new(amount, Currency::USD)
            .customer(customer.to_string())
            .payment_method(method.to_string())
            .confirm(true)
            .off_session(CreatePaymentIntentOffSession::Bool(true))
            .send(&client)
            .await?)
    }

    /// Create an invoice for a one-time amount
    fn invoice_for(&self, amount: i64, description: &str) -> InvoiceBuilder {
        InvoiceBuilder::new(self.billable_id(), amount, description)
    }

    /// Start a checkout session
    fn checkout(&self, price: &str) -> CheckoutBuilder {
        CheckoutBuilder::new(self.billable_id(), price)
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
    async fn payment_methods(&self) -> CashierResult<Vec<stripe_payment::PaymentMethod>> {
        let stripe_id = self.stripe_id().ok_or(CashierError::NotBillable)?;
        let client = crate::config::get_config().stripe_client();

        use stripe_core::customer::{ListPaymentMethodsCustomer, ListPaymentMethodsCustomerType};
        let methods = ListPaymentMethodsCustomer::new(parse_id::<CustomerId>(stripe_id)?)
            .type_(ListPaymentMethodsCustomerType::Card)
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
        let client = crate::config::get_config().stripe_client();

        crate::payment::set_default(&client, stripe_id, payment_method_id).await
    }
}

// Blanket implementation for all Billable types
impl<T: Billable> BillableExt for T {}
