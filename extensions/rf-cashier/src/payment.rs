//! Payment method management

use crate::errors::CashierResult;
use serde::{Deserialize, Serialize};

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

impl From<stripe_payment::PaymentMethod> for PaymentMethod {
    fn from(pm: stripe_payment::PaymentMethod) -> Self {
        let card = pm.card.map(|c| CardDetails {
            brand: c.brand,
            last4: c.last4,
            exp_month: c.exp_month as u32,
            exp_year: c.exp_year as u32,
        });

        Self {
            id: pm.id.to_string(),
            type_: format!("{:?}", pm.type_),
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
        let client = crate::config::get_config().stripe_client();

        let customer: stripe_core::CustomerId = crate::errors::parse_id(customer_id)?;
        let method: stripe_payment::PaymentMethodId =
            crate::errors::parse_id(&self.payment_method_id)?;
        let pm = stripe_payment::payment_method::AttachPaymentMethod::new(method)
            .customer(customer.to_string())
            .send(&client)
            .await?;

        if self.set_as_default {
            set_default(&client, customer_id, &self.payment_method_id).await?;
        }

        Ok(PaymentMethod::from(pm))
    }
}

pub(crate) async fn set_default(
    client: &stripe::Client,
    customer_id: &str,
    method: &str,
) -> CashierResult<()> {
    use stripe_core::customer::{UpdateCustomer, UpdateCustomerInvoiceSettings};
    let customer: stripe_core::CustomerId = crate::errors::parse_id(customer_id)?;
    let mut settings = UpdateCustomerInvoiceSettings::new();
    settings.default_payment_method = Some(method.to_owned());
    UpdateCustomer::new(customer)
        .invoice_settings(settings)
        .send(client)
        .await?;
    Ok(())
}
