//! Payment method management

use crate::errors::{validate_stripe_id, CashierResult};
use serde::{Deserialize, Serialize};
use stripe_core::customer::{UpdateCustomer, UpdateCustomerInvoiceSettings};
use stripe_payment::payment_method::AttachPaymentMethod;
use stripe_payment::PaymentMethod as StripePaymentMethod;

pub(crate) const PAYMENT_METHOD_PREFIXES: &[&str] = &["pm_", "card_", "src_", "ba_"];

/// Payment method
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentMethod {
    pub id: String,
    pub type_: String,
    pub card: Option<CardDetails>,
}

/// Card details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardDetails {
    pub brand: String,
    pub last4: String,
    pub exp_month: u32,
    pub exp_year: u32,
}

impl From<StripePaymentMethod> for PaymentMethod {
    fn from(pm: StripePaymentMethod) -> Self {
        let card = pm.card.map(|c| CardDetails {
            brand: c.brand,
            last4: c.last4,
            exp_month: c.exp_month as u32,
            exp_year: c.exp_year as u32,
        });

        Self {
            id: pm.id.to_string(),
            type_: crate::stripe_variant_name(pm.type_.as_str()),
            card,
        }
    }
}

/// Builder for payment method operations
pub struct PaymentMethodBuilder {
    #[allow(dead_code)]
    billable_id: i64,
    payment_method_id: String,
    set_as_default: bool,
}

impl PaymentMethodBuilder {
    /// Create a new payment method builder
    pub fn new(billable_id: i64, payment_method_id: &str) -> Self {
        Self {
            billable_id,
            payment_method_id: payment_method_id.to_string(),
            set_as_default: false,
        }
    }

    /// Set as default payment method
    pub fn as_default(mut self) -> Self {
        self.set_as_default = true;
        self
    }

    /// Attach the payment method to customer
    pub async fn attach(self, customer_id: &str) -> CashierResult<PaymentMethod> {
        let client = crate::config::get_config().try_stripe_client()?;

        let customer_id = validate_stripe_id(customer_id, &["cus_"])?;
        let pm = AttachPaymentMethod::new(validate_stripe_id(
            &self.payment_method_id,
            PAYMENT_METHOD_PREFIXES,
        )?)
        .customer(customer_id)
        .send(&client)
        .await?;

        if self.set_as_default {
            set_default_payment_method(&client, customer_id, &self.payment_method_id).await?;
        }

        Ok(PaymentMethod::from(pm))
    }
}

pub(crate) async fn set_default_payment_method(
    client: &stripe::Client,
    customer_id: &str,
    payment_method_id: &str,
) -> CashierResult<()> {
    let settings = UpdateCustomerInvoiceSettings {
        default_payment_method: Some(payment_method_id.to_string()),
        ..Default::default()
    };
    UpdateCustomer::new(validate_stripe_id(customer_id, &["cus_"])?)
        .invoice_settings(settings)
        .send(client)
        .await?;
    Ok(())
}

pub(crate) async fn charge_for(
    client: &stripe::Client,
    customer: &str,
    amount: i64,
    method: &str,
    currency: &str,
) -> CashierResult<stripe_core::PaymentIntent> {
    use stripe_core::payment_intent::{CreatePaymentIntent, CreatePaymentIntentOffSession};
    use stripe_types::Currency;

    if amount <= 0 {
        return Err(crate::CashierError::PaymentFailed(
            "Charge amount must be positive".into(),
        ));
    }
    let currency = currency
        .parse::<Currency>()
        .map_err(|_| crate::CashierError::ConfigError("Invalid charge currency".into()))?;
    if matches!(currency, Currency::Unknown(_)) {
        return Err(crate::CashierError::ConfigError(
            "Invalid charge currency".into(),
        ));
    }
    Ok(CreatePaymentIntent::new(amount, currency)
        .customer(validate_stripe_id(customer, &["cus_"])?)
        .payment_method(validate_stripe_id(method, PAYMENT_METHOD_PREFIXES)?)
        .confirm(true)
        .off_session(CreatePaymentIntentOffSession::Bool(true))
        .send(client)
        .await?)
}

pub(crate) async fn payment_for(
    client: &stripe::Client,
    customer: &str,
    payment_intent: &str,
) -> CashierResult<stripe_core::PaymentIntent> {
    let customer = validate_stripe_id(customer, &["cus_"])?;
    let payment_intent = validate_stripe_id(payment_intent, &["pi_"])?;
    let payment = stripe_core::payment_intent::RetrievePaymentIntent::new(payment_intent)
        .send(client)
        .await?;
    if payment.id.as_str() != payment_intent
        || payment.customer.as_ref().map(|owner| owner.id().as_str()) != Some(customer)
    {
        return Err(crate::CashierError::PaymentFailed(
            "Payment does not belong to the billable".into(),
        ));
    }
    Ok(payment)
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn one_time_charge_uses_configured_currency_and_rejects_invalid_amounts() {
        use wiremock::matchers::body_string_contains;
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/payment_intents"))
            .and(body_string_contains("currency=chf"))
            .and(body_string_contains("amount=500"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"pi_fixture","object":"payment_intent","amount":500,
                "amount_capturable":0,"amount_received":500,"capture_method":"automatic",
                "confirmation_method":"automatic","created":1700000000,"currency":"chf",
                "customer":"cus_owner","livemode":false,"metadata":{},
                "payment_method_types":["card"],"status":"succeeded"
            })))
            .expect(1)
            .mount(&provider)
            .await;
        let client = crate::test_fixtures::client(&provider);
        assert!(charge_for(&client, "cus_owner", 0, "pm_fixture", "chf")
            .await
            .is_err());
        assert!(
            charge_for(&client, "cus_owner", 500, "pm_fixture", "invalid")
                .await
                .is_err()
        );
        assert_eq!(
            charge_for(&client, "cus_owner", 500, "pm_fixture", "chf")
                .await
                .unwrap()
                .status
                .as_str(),
            "succeeded"
        );
    }

    #[tokio::test]
    async fn confirmation_lookup_returns_action_required_only_to_the_owner() {
        let provider = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/payment_intents/pi_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"pi_fixture","object":"payment_intent","amount":500,
                "amount_capturable":0,"amount_received":0,"capture_method":"automatic",
                "confirmation_method":"automatic","created":1700000000,"currency":"usd",
                "customer":"cus_owner","livemode":false,"metadata":{},
                "client_secret":"pi_fixture_secret_example","payment_method_types":["card"],
                "status":"requires_action"
            })))
            .expect(2)
            .mount(&provider)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/payment_intents/pi_declined"))
            .respond_with(ResponseTemplate::new(402).set_body_json(json!({
                "error": {"type":"card_error","message":"fixture-sensitive-message"}
            })))
            .expect(1)
            .mount(&provider)
            .await;
        let client = crate::test_fixtures::client(&provider);
        assert!(payment_for(&client, "cus_other", "pi_fixture")
            .await
            .is_err());
        let payment = payment_for(&client, "cus_owner", "pi_fixture")
            .await
            .unwrap();
        assert_eq!(payment.status.as_str(), "requires_action");
        let declined = payment_for(&client, "cus_owner", "pi_declined")
            .await
            .unwrap_err();
        assert_eq!(declined.to_string(), "Stripe API error: HTTP 402");
        assert_eq!(
            payment.client_secret.as_deref(),
            Some("pi_fixture_secret_example")
        );
    }
}
