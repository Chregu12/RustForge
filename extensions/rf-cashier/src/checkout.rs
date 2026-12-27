//! Stripe Checkout session management

use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use crate::store::{subscription_store, SubscriptionStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use stripe::{IdempotencyKey, RequestStrategy, StripeRequest};
use stripe_checkout::checkout_session::{
    CreateCheckoutSession, CreateCheckoutSessionAutomaticTax, CreateCheckoutSessionLineItems,
};
use stripe_checkout::CheckoutSessionMode;
use stripe_types::Currency;

/// Checkout session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckoutSession {
    pub id: String,
    pub url: String,
}

/// State of a recorded Checkout session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutState {
    Pending,
    Failed,
    Complete,
}

impl CheckoutState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Complete => "complete",
        }
    }
}

/// A checkout with local ownership and delivery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedCheckout {
    pub id: String,
    pub state: CheckoutState,
    pub subscription_id: Option<String>,
}

pub(crate) const CHECKOUT_REFERENCE_PREFIX: &str = "rf_cashier_";

/// Builder for creating checkout sessions
pub struct CheckoutBuilder {
    billable_id: i64,
    billable_type: String,
    subscription_name: String,
    price: String,
    quantity: i32,
    success_url: Option<String>,
    cancel_url: Option<String>,
    mode: CheckoutMode,
    allow_promotion_codes: bool,
    automatic_tax: bool,
    metadata: std::collections::HashMap<String, String>,
}

/// Checkout mode
#[derive(Debug, Clone)]
pub enum CheckoutMode {
    Payment,
    Subscription,
    Setup,
}

impl CheckoutMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Payment => "payment",
            Self::Subscription => "subscription",
            Self::Setup => "setup",
        }
    }
}

impl CheckoutBuilder {
    /// Create a new checkout builder
    pub fn new(billable_id: i64, price: &str) -> Self {
        Self {
            billable_id,
            billable_type: "user".into(),
            subscription_name: "default".into(),
            price: price.to_string(),
            quantity: 1,
            success_url: None,
            cancel_url: None,
            mode: CheckoutMode::Subscription,
            allow_promotion_codes: false,
            automatic_tax: false,
            metadata: std::collections::HashMap::new(),
        }
    }

    /// Set the billable identity namespace.
    pub fn for_billable_type(mut self, billable_type: &str) -> Self {
        self.billable_type = billable_type.into();
        self
    }

    /// Name assigned to a subscription created through this Checkout.
    pub fn subscription_name(mut self, name: &str) -> Self {
        self.subscription_name = name.into();
        self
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

    /// Calculate tax through Stripe Tax for payment and subscription checkout.
    pub fn automatic_tax(mut self, enabled: bool) -> Self {
        self.automatic_tax = enabled;
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }

    /// Create the checkout session
    pub async fn create(self, customer_id: &str) -> CashierResult<CheckoutSession> {
        let config = crate::config::get_config();
        self.create_with_client(
            &config.try_stripe_client()?,
            customer_id,
            &config.currency,
            None,
        )
        .await
    }

    /// Create a Checkout and durably record which authenticated billable owns it.
    ///
    /// Use the verified Stripe customer ID belonging to the billable. Keep
    /// the same operation ID when retrying the same order, and choose a new
    /// operation ID to start a separate Checkout. Stripe retains idempotency
    /// keys for a limited time.
    pub async fn create_tracked(
        self,
        customer_id: &str,
        operation_id: &str,
    ) -> CashierResult<CheckoutSession> {
        let config = crate::config::get_config();
        self.create_tracked_with(
            &subscription_store()?,
            &config.try_stripe_client()?,
            &config.currency,
            customer_id,
            operation_id,
        )
        .await
    }

    pub(crate) async fn create_tracked_with(
        self,
        store: &SubscriptionStore<'_>,
        client: &stripe::Client,
        currency: &str,
        customer_id: &str,
        operation_id: &str,
    ) -> CashierResult<CheckoutSession> {
        if self.billable_type.trim().is_empty()
            || self.billable_type.len() > 255
            || self.subscription_name.trim().is_empty()
            || self.subscription_name.len() > 255
            || operation_id.trim().is_empty()
            || operation_id.len() > 255
        {
            return Err(CashierError::Other(
                "Invalid Checkout owner, name or operation ID".into(),
            ));
        }
        let valid_return_url = |value: &str| {
            reqwest::Url::parse(value).is_ok_and(|url| {
                let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
                url.host().is_some()
                    && (url.scheme() == "https" || url.scheme() == "http" && loopback)
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        };
        if !self.success_url.as_deref().is_some_and(valid_return_url)
            || self
                .cancel_url
                .as_deref()
                .is_some_and(|url| !valid_return_url(url))
        {
            return Err(CashierError::Other(
                "Checkout requires a valid success URL and optional cancel URL".into(),
            ));
        }
        let key = serde_json::to_vec(&(
            &self.billable_type,
            self.billable_id,
            customer_id,
            operation_id,
        ))
        .map_err(|error| CashierError::Other(error.to_string()))?;
        let reference = format!(
            "{CHECKOUT_REFERENCE_PREFIX}{}",
            hex::encode(Sha256::digest(key))
        );
        let metadata = self.metadata.iter().collect::<BTreeMap<_, _>>();
        let request = serde_json::to_vec(&(
            self.mode.as_str(),
            &self.subscription_name,
            currency,
            &self.price,
            self.quantity,
            &self.success_url,
            &self.cancel_url,
            self.allow_promotion_codes,
            self.automatic_tax,
            metadata,
        ))
        .map_err(|error| CashierError::Other(error.to_string()))?;
        let request_fingerprint = hex::encode(Sha256::digest(request));
        if let Some(existing) = store.checkout_by_reference(&reference).await? {
            if existing.request_fingerprint != request_fingerprint {
                return Err(CashierError::Other(
                    "Checkout operation was already used for different input".into(),
                ));
            }
            return Ok(CheckoutSession {
                id: existing.id,
                url: existing.url,
            });
        }
        let owner = self.billable_id;
        let kind = self.billable_type.clone();
        let name = self.subscription_name.clone();
        let mode = self.mode.as_str();
        let session = self
            .create_with_client(client, customer_id, currency, Some(&reference))
            .await?;
        store
            .record_checkout(crate::models::checkout::Model {
                id: session.id.clone(),
                reference,
                request_fingerprint,
                url: session.url.clone(),
                billable_id: owner,
                billable_type: kind,
                customer_id: customer_id.into(),
                subscription_name: name,
                mode: mode.into(),
                state: CheckoutState::Pending.as_str().into(),
                subscription_id: None,
            })
            .await?;
        Ok(session)
    }

    async fn create_with_client(
        self,
        client: &stripe::Client,
        customer_id: &str,
        setup_currency: &str,
        reference: Option<&str>,
    ) -> CashierResult<CheckoutSession> {
        let request = self.request(customer_id, setup_currency)?;
        let session = if let Some(reference) = reference {
            let key = IdempotencyKey::new(reference)
                .map_err(|error| CashierError::Other(error.to_string()))?;
            request
                .client_reference_id(reference)
                .customize()
                .request_strategy(RequestStrategy::Idempotent(key))
                .send(client)
                .await?
        } else {
            request.send(client).await?
        };

        let url = session.url.unwrap_or_default();
        if reference.is_some()
            && !reqwest::Url::parse(&url).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        {
            return Err(CashierError::StripeError(
                "Checkout returned no valid hosted URL".into(),
            ));
        }
        Ok(CheckoutSession {
            id: session.id.to_string(),
            url,
        })
    }

    fn request(
        self,
        customer_id: &str,
        setup_currency: &str,
    ) -> CashierResult<CreateCheckoutSession> {
        let mode = match self.mode {
            CheckoutMode::Payment => CheckoutSessionMode::Payment,
            CheckoutMode::Subscription => CheckoutSessionMode::Subscription,
            CheckoutMode::Setup => CheckoutSessionMode::Setup,
        };

        let mut request = CreateCheckoutSession::new()
            .customer(validate_stripe_id(customer_id, &["cus_"])?)
            .mode(mode);
        if self.automatic_tax {
            if matches!(self.mode, CheckoutMode::Setup) {
                return Err(CashierError::Other(
                    "Automatic tax requires a payment or subscription".into(),
                ));
            }
            request = request.automatic_tax(CreateCheckoutSessionAutomaticTax::new(true));
        }
        if matches!(self.mode, CheckoutMode::Setup) {
            let currency = setup_currency
                .parse::<Currency>()
                .unwrap_or_else(|never| match never {});
            if matches!(currency, Currency::Unknown(_)) {
                return Err(CashierError::ConfigError(format!(
                    "Invalid currency: {setup_currency}"
                )));
            }
            request = request.currency(currency);
        } else {
            let quantity = u64::try_from(self.quantity)
                .ok()
                .filter(|&count| count > 0)
                .ok_or_else(|| CashierError::Other("Checkout quantity must be positive".into()))?;
            validate_stripe_id(&self.price, &["price_", "plan_"])?;
            request = request
                .line_items(vec![CreateCheckoutSessionLineItems {
                    price: Some(self.price),
                    quantity: Some(quantity),
                    ..Default::default()
                }])
                .allow_promotion_codes(self.allow_promotion_codes);
        }
        if let Some(url) = self.success_url {
            request = request.success_url(url);
        }
        if let Some(url) = self.cancel_url {
            request = request.cancel_url(url);
        }
        if !self.metadata.is_empty() {
            request = request.metadata(self.metadata);
        }

        Ok(request)
    }
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use stripe::StripeRequest;

    #[test]
    fn checkout_encodes_quantities_and_does_not_charge_setup_sessions() {
        let checkout = CheckoutBuilder::new(1, "price_test")
            .as_subscription()
            .quantity(3)
            .allow_promotion_codes()
            .with_metadata("plan", "pro")
            .request("cus_test", "usd")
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
            .request("cus_test", "usd")
            .unwrap()
            .build();
        let form = setup.body.unwrap();
        assert!(!form.contains("line_items"));
        assert!(form.contains("mode=setup"));
        assert!(CheckoutBuilder::new(1, "price_test")
            .quantity(-1)
            .request("cus_test", "usd")
            .is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use wiremock::{
        matchers::{body_string_contains, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn creates_subscription_and_setup_checkout_sessions() {
        let server = MockServer::start().await;
        for mode in ["subscription", "setup"] {
            Mock::given(method("POST"))
                .and(path("/v1/checkout/sessions"))
                .and(body_string_contains("customer=cus_fixture"))
                .and(body_string_contains(format!("mode={mode}")))
                .and(body_string_contains("metadata[order]=local"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "object": "checkout.session", "id": "cs_fixture",
                    "automatic_tax": { "enabled": false }, "created": 1_700_000_000_i64,
                    "custom_fields": [], "custom_text": {}, "expires_at": 1_700_001_000_i64,
                    "livemode": false, "mode": mode, "payment_method_types": ["card"],
                    "payment_status": "unpaid", "shipping_options": [],
                    "url": "https://checkout.example.test/session"
                })))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = {
            rf_tls::install_default_provider().unwrap();
            stripe::ClientBuilder::new("sk_test_fixture")
        }
        .url(server.uri())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

        let session = CheckoutBuilder::new(1, "price_fixture")
            .quantity(2)
            .automatic_tax(true)
            .with_metadata("order", "local")
            .create_with_client(&client, "cus_fixture", "usd", None)
            .await
            .unwrap();
        assert_eq!(session.id, "cs_fixture");
        assert_eq!(session.url, "https://checkout.example.test/session");

        CheckoutBuilder::new(1, "price_fixture")
            .as_setup()
            .with_metadata("order", "local")
            .create_with_client(&client, "cus_fixture", "usd", None)
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let subscription = std::str::from_utf8(&requests[0].body).unwrap();
        assert!(subscription.contains("line_items[0][price]=price_fixture"));
        assert!(subscription.contains("line_items[0][quantity]=2"));
        assert!(subscription.contains("automatic_tax[enabled]=true"));
        let setup = std::str::from_utf8(&requests[1].body).unwrap();
        assert!(setup.contains("currency=usd"));
        assert!(!setup.contains("line_items"));
        assert!(!setup.contains("allow_promotion_codes"));
    }
}
