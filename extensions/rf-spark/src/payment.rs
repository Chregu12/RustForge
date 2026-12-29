//! Payment method and charge management

use crate::customer::retrieve_customer;
use crate::{validate_stripe_id, SparkError, SparkResult};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use stripe_core::customer::{UpdateCustomer, UpdateCustomerInvoiceSettings};
use stripe_core::payment_intent::{CreatePaymentIntent, RetrievePaymentIntent};
use stripe_core::refund::CreateRefund;
use stripe_core::setup_intent::CreateSetupIntent;
use stripe_core::PaymentIntentStatus as StripePaymentIntentStatus;
use stripe_payment::payment_method::{
    AttachPaymentMethod, DetachPaymentMethod, ListPaymentMethod, ListPaymentMethodType,
    RetrievePaymentMethod,
};
use stripe_payment::{
    PaymentMethod as StripePaymentMethod, PaymentMethodType as StripePaymentMethodType,
};
use stripe_types::Currency;

const PAYMENT_METHOD_PREFIXES: &[&str] = &["pm_", "card_", "src_", "ba_"];

/// Payment method information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentMethod {
    pub id: String,
    pub pm_type: PaymentMethodType,
    pub card: Option<CardDetails>,
    pub is_default: bool,
}

/// Payment method type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaymentMethodType {
    Card,
    BankAccount,
    Sepa,
    Other,
}

/// Card details
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardDetails {
    pub brand: String,
    pub last4: String,
    pub exp_month: u32,
    pub exp_year: u32,
}

/// Payment intent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentIntent {
    pub id: String,
    pub amount: Decimal,
    pub currency: String,
    pub status: PaymentStatus,
    pub client_secret: Option<String>,
}

/// Payment status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaymentStatus {
    RequiresPaymentMethod,
    RequiresConfirmation,
    RequiresAction,
    Processing,
    RequiresCapture,
    Canceled,
    Succeeded,
    Unknown,
}

impl From<StripePaymentIntentStatus> for PaymentStatus {
    fn from(status: StripePaymentIntentStatus) -> Self {
        match status {
            StripePaymentIntentStatus::RequiresPaymentMethod => {
                PaymentStatus::RequiresPaymentMethod
            }
            StripePaymentIntentStatus::RequiresConfirmation => PaymentStatus::RequiresConfirmation,
            StripePaymentIntentStatus::RequiresAction => PaymentStatus::RequiresAction,
            StripePaymentIntentStatus::Processing => PaymentStatus::Processing,
            StripePaymentIntentStatus::RequiresCapture => PaymentStatus::RequiresCapture,
            StripePaymentIntentStatus::Canceled => PaymentStatus::Canceled,
            StripePaymentIntentStatus::Succeeded => PaymentStatus::Succeeded,
            _ => PaymentStatus::Unknown,
        }
    }
}

/// Add a payment method to customer
pub async fn add_payment_method(
    client: &stripe::Client,
    customer_id: &str,
    payment_method_id: &str,
) -> SparkResult<PaymentMethod> {
    let pm = AttachPaymentMethod::new(validate_stripe_id(
        payment_method_id,
        PAYMENT_METHOD_PREFIXES,
    )?)
    .customer(validate_stripe_id(customer_id, &["cus_"])?)
    .send(client)
    .await?;

    Ok(convert_payment_method(pm, false))
}

/// Get default payment method
pub async fn get_default_payment_method(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Option<PaymentMethod>> {
    let customer = retrieve_customer(client, customer_id).await?;

    if let Some(pm) = customer
        .invoice_settings
        .and_then(|s| s.default_payment_method)
    {
        let pm = RetrievePaymentMethod::new(pm.id()).send(client).await?;
        Ok(Some(convert_payment_method(pm, true)))
    } else {
        Ok(None)
    }
}

/// Set default payment method
pub async fn set_default_payment_method(
    client: &stripe::Client,
    customer_id: &str,
    payment_method_id: &str,
) -> SparkResult<()> {
    let invoice_settings = UpdateCustomerInvoiceSettings {
        default_payment_method: Some(payment_method_id.to_string()),
        ..Default::default()
    };
    UpdateCustomer::new(validate_stripe_id(customer_id, &["cus_"])?)
        .invoice_settings(invoice_settings)
        .send(client)
        .await?;

    Ok(())
}

/// List payment methods
pub async fn list_payment_methods(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Vec<PaymentMethod>> {
    let pms = ListPaymentMethod::new()
        .customer(validate_stripe_id(customer_id, &["cus_"])?)
        .type_(ListPaymentMethodType::Card)
        .send(client)
        .await?;

    // Get default payment method
    let default_id = get_default_payment_method(client, customer_id)
        .await?
        .map(|pm| pm.id);

    Ok(pms
        .data
        .into_iter()
        .map(|pm| {
            let is_default = default_id.as_ref() == Some(&pm.id.to_string());
            convert_payment_method(pm, is_default)
        })
        .collect())
}

pub(crate) async fn ensure_payment_method_owner(
    client: &stripe::Client,
    customer: &str,
    payment_method: &str,
) -> SparkResult<()> {
    let customer = validate_stripe_id(customer, &["cus_"])?;
    let method_id = validate_stripe_id(payment_method, PAYMENT_METHOD_PREFIXES)?;
    let method = RetrievePaymentMethod::new(method_id).send(client).await?;
    if method.id.as_str() != method_id
        || method.customer.as_ref().map(|owner| owner.id().as_str()) != Some(customer)
    {
        return Err(SparkError::InvalidRequest(
            "Payment method is unavailable for this customer".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn ensure_charge_owner(
    client: &stripe::Client,
    customer: &str,
    intent_id: &str,
) -> SparkResult<()> {
    let customer = validate_stripe_id(customer, &["cus_"])?;
    let intent = RetrievePaymentIntent::new(validate_stripe_id(intent_id, &["pi_"])?)
        .send(client)
        .await?;
    if intent.id.as_str() != intent_id
        || intent.customer.as_ref().map(|owner| owner.id().as_str()) != Some(customer)
    {
        return Err(SparkError::InvalidRequest(
            "Payment is unavailable for this customer".into(),
        ));
    }
    Ok(())
}

/// Delete a payment method
pub async fn delete_payment_method(
    client: &stripe::Client,
    payment_method_id: &str,
) -> SparkResult<()> {
    DetachPaymentMethod::new(validate_stripe_id(
        payment_method_id,
        PAYMENT_METHOD_PREFIXES,
    )?)
    .send(client)
    .await?;

    Ok(())
}

/// Create a charge (PaymentIntent)
pub async fn create_charge(
    client: &stripe::Client,
    customer_id: &str,
    amount: Decimal,
    currency: &str,
    description: &str,
) -> SparkResult<PaymentIntent> {
    // Convert to cents (round to avoid fractional cent issues, then error on invalid amounts)
    let amount_cents = (amount * Decimal::from(100))
        .round_dp(0)
        .to_string()
        .parse::<i64>()
        .map_err(|_| SparkError::InvalidRequest(format!("Invalid payment amount: {}", amount)))?;

    let stripe_currency = currency
        .parse::<Currency>()
        .unwrap_or_else(|never| match never {});
    if matches!(stripe_currency, Currency::Unknown(_)) {
        return Err(SparkError::InvalidRequest(format!(
            "Invalid currency: {currency}"
        )));
    }
    let pi = CreatePaymentIntent::new(amount_cents, stripe_currency)
        .customer(validate_stripe_id(customer_id, &["cus_"])?)
        .description(description)
        .confirm(true)
        .send(client)
        .await?;

    Ok(PaymentIntent {
        id: pi.id.to_string(),
        amount,
        currency: currency.to_string(),
        status: pi.status.into(),
        client_secret: pi.client_secret,
    })
}

/// Create a refund
pub async fn create_refund(
    client: &stripe::Client,
    payment_intent_id: &str,
    amount: Option<Decimal>,
) -> SparkResult<()> {
    let mut request =
        CreateRefund::new().payment_intent(validate_stripe_id(payment_intent_id, &["pi_"])?);

    if let Some(amt) = amount {
        let amount_cents = (amt * Decimal::from(100))
            .round_dp(0)
            .to_string()
            .parse::<i64>()
            .map_err(|_| SparkError::InvalidRequest(format!("Invalid refund amount: {}", amt)))?;
        if amount_cents <= 0 {
            return Err(SparkError::InvalidRequest(
                "Refund amount must be positive".into(),
            ));
        }
        request = request.amount(amount_cents);
    }

    let refund = request.send(client).await?;
    if matches!(refund.status.as_deref(), Some("failed" | "canceled")) {
        return Err(SparkError::StripeError("Refund was unsuccessful".into()));
    }

    Ok(())
}

/// Create a setup intent for future payments
pub async fn create_setup_intent(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<String> {
    let intent = CreateSetupIntent::new()
        .customer(validate_stripe_id(customer_id, &["cus_"])?)
        .send(client)
        .await?;

    Ok(intent.client_secret.unwrap_or_default())
}

/// Convert Stripe payment method to our type
fn convert_payment_method(pm: StripePaymentMethod, is_default: bool) -> PaymentMethod {
    let pm_type = match pm.type_ {
        StripePaymentMethodType::Card => PaymentMethodType::Card,
        StripePaymentMethodType::SepaDebit => PaymentMethodType::Sepa,
        StripePaymentMethodType::UsBankAccount => PaymentMethodType::BankAccount,
        _ => PaymentMethodType::Other,
    };

    let card = pm.card.map(|c| CardDetails {
        brand: c.brand,
        last4: c.last4,
        exp_month: c.exp_month as u32,
        exp_year: c.exp_year as u32,
    });

    PaymentMethod {
        id: pm.id.to_string(),
        pm_type,
        card,
        is_default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_payment_status() {
        assert_eq!(
            PaymentStatus::Succeeded,
            StripePaymentIntentStatus::Succeeded.into()
        );
    }

    #[test]
    fn test_card_details() {
        let card = CardDetails {
            brand: "visa".to_string(),
            last4: "4242".to_string(),
            exp_month: 12,
            exp_year: 2025,
        };

        assert_eq!(card.brand, "visa");
        assert_eq!(card.last4, "4242");
    }
}
