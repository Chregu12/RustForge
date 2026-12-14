//! Stripe Checkout session management

use crate::errors::{CashierError, CashierResult};
use serde::{Deserialize, Serialize};

/// Checkout session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutSession {
    pub id: String,
    pub url: String,
}

/// Builder for creating checkout sessions
pub struct CheckoutBuilder {
    #[allow(dead_code)]
    billable_id: i64,
    price: String,
    quantity: i32,
    success_url: Option<String>,
    cancel_url: Option<String>,
    mode: CheckoutMode,
    allow_promotion_codes: bool,
    metadata: std::collections::HashMap<String, String>,
}

/// Checkout mode
#[derive(Debug, Clone)]
pub enum CheckoutMode {
    Payment,
    Subscription,
    Setup,
}

impl CheckoutBuilder {
    /// Create a new checkout builder
    pub fn new(billable_id: i64, price: &str) -> Self {
        Self {
            billable_id,
            price: price.to_string(),
            quantity: 1,
            success_url: None,
            cancel_url: None,
            mode: CheckoutMode::Subscription,
            allow_promotion_codes: false,
            metadata: std::collections::HashMap::new(),
        }
    }

    /// Set quantity
    pub fn quantity(mut self, quantity: i32) -> Self {
        self.quantity = quantity;
        self
    }

    /// Set success URL
    pub fn success_url(mut self, url: &str) -> Self {
        self.success_url = Some(url.to_string());
        self
    }

    /// Set cancel URL
    pub fn cancel_url(mut self, url: &str) -> Self {
        self.cancel_url = Some(url.to_string());
        self
    }

    /// Set mode to payment (one-time)
    pub fn as_payment(mut self) -> Self {
        self.mode = CheckoutMode::Payment;
        self
    }

    /// Set mode to subscription
    pub fn as_subscription(mut self) -> Self {
        self.mode = CheckoutMode::Subscription;
        self
    }

    /// Set mode to setup (save payment method)
    pub fn as_setup(mut self) -> Self {
        self.mode = CheckoutMode::Setup;
        self
    }

    /// Allow promotion codes
    pub fn allow_promotion_codes(mut self) -> Self {
        self.allow_promotion_codes = true;
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }

    /// Create the checkout session
    pub async fn create(self, customer_id: &str) -> CashierResult<CheckoutSession> {
        let client = crate::config::get_config().stripe_client();
        let session = self.request(customer_id)?.send(&client).await?;
        Ok(CheckoutSession {
            id: session.id.to_string(),
            url: session.url.unwrap_or_default(),
        })
    }

    fn request(
        self,
        customer_id: &str,
    ) -> CashierResult<stripe_checkout::checkout_session::CreateCheckoutSession> {
        let mode = match self.mode {
            CheckoutMode::Payment => stripe_checkout::CheckoutSessionMode::Payment,
            CheckoutMode::Subscription => stripe_checkout::CheckoutSessionMode::Subscription,
            CheckoutMode::Setup => stripe_checkout::CheckoutSessionMode::Setup,
        };

        use stripe_checkout::checkout_session::{
            CreateCheckoutSession, CreateCheckoutSessionLineItems,
        };
        let customer: stripe_core::CustomerId = crate::errors::parse_id(customer_id)?;
        let mut params = CreateCheckoutSession::new()
            .customer(customer.to_string())
            .mode(mode);
        if !matches!(self.mode, CheckoutMode::Setup) {
            let mut line = CreateCheckoutSessionLineItems::new();
            line.price = Some(self.price);
            line.quantity = Some(
                u64::try_from(self.quantity)
                    .map_err(|_| CashierError::Other("Invalid checkout quantity".into()))?,
            );
            params = params
                .line_items(vec![line])
                .allow_promotion_codes(self.allow_promotion_codes);
        }
        if let Some(url) = self.success_url {
            params = params.success_url(url);
        }
        if let Some(url) = self.cancel_url {
            params = params.cancel_url(url);
        }
        if !self.metadata.is_empty() {
            params = params.metadata(self.metadata);
        }
        Ok(params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stripe::StripeRequest;

    #[test]
    fn checkout_encodes_quantities_and_does_not_charge_setup_sessions() {
        let checkout = CheckoutBuilder::new(1, "price_test")
            .as_subscription()
            .quantity(3)
            .allow_promotion_codes()
            .with_metadata("plan", "pro")
            .request("cus_test")
            .unwrap()
            .build();
        assert_eq!(checkout.path, "/checkout/sessions");
        let form = checkout
            .body
            .unwrap()
            .replace("%5B", "[")
            .replace("%5D", "]");
        assert!(form.contains("line_items[0][price]=price_test"), "{form}");
        assert!(form.contains("line_items[0][quantity]=3"), "{form}");
        assert!(form.contains("metadata[plan]=pro"), "{form}");
        assert!(form.contains("mode=subscription"), "{form}");
        assert!(form.contains("allow_promotion_codes=true"), "{form}");
        let setup = CheckoutBuilder::new(1, "unused")
            .as_setup()
            .request("cus_test")
            .unwrap()
            .build();
        let form = setup.body.unwrap();
        assert!(!form.contains("line_items"));
        assert!(form.contains("mode=setup"));
        assert!(CheckoutBuilder::new(1, "price_test")
            .quantity(-1)
            .request("cus_test")
            .is_err());
    }
}
