//! Payment method and charge management

use crate::parse_id;
use crate::{SparkError, SparkResult};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use stripe_core::CustomerId;
use stripe_payment::PaymentMethodId;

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
    Unknown,
    RequiresPaymentMethod,
    RequiresConfirmation,
    RequiresAction,
    Processing,
    RequiresCapture,
    Canceled,
    Succeeded,
}

impl From<stripe_core::PaymentIntentStatus> for PaymentStatus {
    fn from(status: stripe_core::PaymentIntentStatus) -> Self {
        match status {
            stripe_core::PaymentIntentStatus::RequiresPaymentMethod => {
                PaymentStatus::RequiresPaymentMethod
            }
            stripe_core::PaymentIntentStatus::RequiresConfirmation => {
                PaymentStatus::RequiresConfirmation
            }
            stripe_core::PaymentIntentStatus::RequiresAction => PaymentStatus::RequiresAction,
            stripe_core::PaymentIntentStatus::Processing => PaymentStatus::Processing,
            stripe_core::PaymentIntentStatus::RequiresCapture => PaymentStatus::RequiresCapture,
            stripe_core::PaymentIntentStatus::Canceled => PaymentStatus::Canceled,
            stripe_core::PaymentIntentStatus::Succeeded => PaymentStatus::Succeeded,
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
    let method = parse_id::<PaymentMethodId>(payment_method_id)?;
    let customer = parse_id::<CustomerId>(customer_id)?;
    let pm = stripe_payment::payment_method::AttachPaymentMethod::new(method)
        .customer(customer.to_string())
        .send(client)
        .await?;
    Ok(convert_payment_method(pm, false))
}

/// Get default payment method
pub async fn get_default_payment_method(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Option<PaymentMethod>> {
    let customer = crate::customer::retrieve(client, customer_id).await?;
    if let Some(pm) = customer
        .invoice_settings
        .and_then(|s| s.default_payment_method)
    {
        let pm = stripe_payment::payment_method::RetrievePaymentMethod::new(pm.id())
            .send(client)
            .await?;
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
    use stripe_core::customer::{UpdateCustomer, UpdateCustomerInvoiceSettings};
    let mut settings = UpdateCustomerInvoiceSettings::new();
    settings.default_payment_method =
        Some(parse_id::<PaymentMethodId>(payment_method_id)?.to_string());
    UpdateCustomer::new(parse_id::<CustomerId>(customer_id)?)
        .invoice_settings(settings)
        .send(client)
        .await?;
    Ok(())
}

/// List payment methods
pub async fn list_payment_methods(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Vec<PaymentMethod>> {
    use stripe_core::customer::{ListPaymentMethodsCustomer, ListPaymentMethodsCustomerType};
    let pms = ListPaymentMethodsCustomer::new(parse_id::<CustomerId>(customer_id)?)
        .type_(ListPaymentMethodsCustomerType::Card)
        .send(client)
        .await?;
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

/// Delete a payment method
pub async fn delete_payment_method(
    client: &stripe::Client,
    payment_method_id: &str,
) -> SparkResult<()> {
    stripe_payment::payment_method::DetachPaymentMethod::new(parse_id::<PaymentMethodId>(
        payment_method_id,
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
    use stripe_core::payment_intent::CreatePaymentIntent;

    // Convert to cents (round to avoid fractional cent issues, then error on invalid amounts)
    let amount_cents = (amount * Decimal::from(100))
        .round_dp(0)
        .to_string()
        .parse::<i64>()
        .map_err(|_| SparkError::InvalidRequest(format!("Invalid payment amount: {}", amount)))?;

    let code = currency
        .parse::<stripe_types::Currency>()
        .map_err(|_| SparkError::InvalidRequest(format!("Invalid currency: {currency}")))?;
    let pi = CreatePaymentIntent::new(amount_cents, code)
        .customer(parse_id::<CustomerId>(customer_id)?.to_string())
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
    let mut params = stripe_core::refund::CreateRefund::new()
        .payment_intent(parse_id::<stripe_core::PaymentIntentId>(payment_intent_id)?.to_string());
    if let Some(amt) = amount {
        let amount_cents = (amt * Decimal::from(100))
            .round_dp(0)
            .to_string()
            .parse::<i64>()
            .map_err(|_| SparkError::InvalidRequest(format!("Invalid refund amount: {}", amt)))?;
        params = params.amount(amount_cents);
    }

    params.send(client).await?;
    Ok(())
}

/// Create a setup intent for future payments
pub async fn create_setup_intent(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<String> {
    let intent = stripe_core::setup_intent::CreateSetupIntent::new()
        .customer(parse_id::<CustomerId>(customer_id)?.to_string())
        .send(client)
        .await?;
    Ok(intent.client_secret.unwrap_or_default())
}

/// Convert Stripe payment method to our type
fn convert_payment_method(pm: stripe_payment::PaymentMethod, is_default: bool) -> PaymentMethod {
    let pm_type = match pm.type_ {
        stripe_payment::PaymentMethodType::Card => PaymentMethodType::Card,
        stripe_payment::PaymentMethodType::SepaDebit => PaymentMethodType::Sepa,
        stripe_payment::PaymentMethodType::UsBankAccount => PaymentMethodType::BankAccount,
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
            stripe_core::PaymentIntentStatus::Succeeded.into()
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
