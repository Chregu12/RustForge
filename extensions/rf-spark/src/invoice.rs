//! Invoice management

use crate::{validate_stripe_id, SparkError, SparkResult};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use stripe::{ApiErrorsCode, StripeError};
use stripe_billing::invoice::{
    CreateInvoice, CreateInvoiceAutomaticTax, CreatePreviewInvoice, FinalizeInvoiceInvoice,
    ListInvoice, PayInvoice, RetrieveInvoice, UpdateInvoice, VoidInvoiceInvoice,
};
use stripe_billing::invoice_item::{CreateInvoiceItem, PricingParam};
use stripe_billing::{
    Invoice as StripeInvoice, InvoiceCollectionMethod, InvoiceStatus as StripeInvoiceStatus,
};
use stripe_types::Currency;

/// Invoice information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invoice {
    pub id: String,
    pub number: Option<String>,
    pub status: InvoiceStatus,
    pub total: Decimal,
    pub subtotal: Decimal,
    pub tax: Option<Decimal>,
    pub currency: String,
    pub customer_email: Option<String>,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    pub due_date: Option<DateTime<Utc>>,
    pub paid_at: Option<DateTime<Utc>>,
    pub hosted_invoice_url: Option<String>,
    pub pdf_url: Option<String>,
    pub lines: Vec<InvoiceLine>,
}

/// Invoice status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvoiceStatus {
    Draft,
    Open,
    Paid,
    Void,
    Uncollectible,
    Unknown,
}

impl From<StripeInvoiceStatus> for InvoiceStatus {
    fn from(status: StripeInvoiceStatus) -> Self {
        match status {
            StripeInvoiceStatus::Draft => InvoiceStatus::Draft,
            StripeInvoiceStatus::Open => InvoiceStatus::Open,
            StripeInvoiceStatus::Paid => InvoiceStatus::Paid,
            StripeInvoiceStatus::Void => InvoiceStatus::Void,
            StripeInvoiceStatus::Uncollectible => InvoiceStatus::Uncollectible,
            _ => InvoiceStatus::Unknown,
        }
    }
}

/// Invoice line item
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceLine {
    pub id: String,
    pub description: Option<String>,
    pub amount: Decimal,
    pub quantity: i64,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
}

/// Invoice builder for creating custom invoices
pub struct InvoiceBuilder<'a> {
    client: &'a stripe::Client,
    customer_id: String,
    items: Vec<InvoiceItemParams>,
    automatic_tax: bool,
    auto_advance: bool,
    collection_method: CollectionMethod,
    days_until_due: Option<u32>,
    description: Option<String>,
}

#[derive(Debug, Clone)]
enum InvoiceItemParams {
    Price { id: String, quantity: i64 },
    Custom { amount: i64, description: String },
}

#[derive(Debug, Clone, Copy)]
pub enum CollectionMethod {
    ChargeAutomatically,
    SendInvoice,
}

impl<'a> InvoiceBuilder<'a> {
    pub fn new(client: &'a stripe::Client, customer_id: impl Into<String>) -> Self {
        Self {
            client,
            customer_id: customer_id.into(),
            items: Vec::new(),
            automatic_tax: false,
            auto_advance: true,
            collection_method: CollectionMethod::ChargeAutomatically,
            days_until_due: None,
            description: None,
        }
    }

    /// Add a line item with a price ID
    pub fn add_item(mut self, price_id: impl Into<String>, quantity: i64) -> Self {
        self.items.push(InvoiceItemParams::Price {
            id: price_id.into(),
            quantity,
        });
        self
    }

    /// Add a custom line item
    pub fn add_custom_item(
        mut self,
        amount: Decimal,
        description: impl Into<String>,
    ) -> SparkResult<Self> {
        let amount_cents = (amount * Decimal::from(100))
            .round_dp(0)
            .to_string()
            .parse::<i64>()
            .map_err(|_| {
                SparkError::InvalidRequest(format!("Invalid invoice amount: {}", amount))
            })?;
        self.items.push(InvoiceItemParams::Custom {
            amount: amount_cents,
            description: description.into(),
        });
        Ok(self)
    }

    /// Set auto advance
    pub fn auto_advance(mut self, auto: bool) -> Self {
        self.auto_advance = auto;
        self
    }

    /// Set collection method
    pub fn collection_method(mut self, method: CollectionMethod) -> Self {
        self.collection_method = method;
        self
    }

    /// Set days until due
    pub fn days_until_due(mut self, days: u32) -> Self {
        self.days_until_due = Some(days);
        self
    }

    /// Set description
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Ask Stripe to calculate tax from the account settings and customer location.
    pub fn automatic_tax(mut self, enabled: bool) -> Self {
        self.automatic_tax = enabled;
        self
    }

    /// Create the invoice
    pub async fn create(self) -> SparkResult<Invoice> {
        let customer_id = validate_stripe_id(&self.customer_id, &["cus_"])?;
        let collection_method = match self.collection_method {
            CollectionMethod::ChargeAutomatically => InvoiceCollectionMethod::ChargeAutomatically,
            CollectionMethod::SendInvoice => InvoiceCollectionMethod::SendInvoice,
        };
        let items = self
            .items
            .into_iter()
            .map(|item| {
                let request = CreateInvoiceItem::new().customer(customer_id);
                match item {
                    InvoiceItemParams::Price { id, quantity } => {
                        let quantity = u64::try_from(quantity).map_err(|_| {
                            SparkError::InvalidRequest(
                                "Invoice item quantity must be non-negative".into(),
                            )
                        })?;
                        Ok(request
                            .pricing(PricingParam { price: Some(id) })
                            .quantity(quantity))
                    }
                    InvoiceItemParams::Custom {
                        amount,
                        description,
                    } => Ok(request
                        .amount(amount)
                        .description(description)
                        .currency(Currency::USD)),
                }
            })
            .collect::<SparkResult<Vec<_>>>()?;

        let mut request = CreateInvoice::new()
            .customer(customer_id)
            .auto_advance(items.is_empty() && self.auto_advance)
            .collection_method(collection_method);
        if self.automatic_tax {
            request = request.automatic_tax(CreateInvoiceAutomaticTax::new(true));
        }
        if let Some(days) = self.days_until_due {
            request = request.days_until_due(days);
        }
        if let Some(description) = self.description {
            request = request.description(description);
        }

        let draft = request.send(self.client).await?;
        if items.is_empty() {
            return Ok(convert_invoice(draft));
        }
        let invoice_id = draft.id.ok_or_else(|| {
            SparkError::StripeError("Stripe returned a draft invoice without an ID".into())
        })?;

        // Attach items directly so another invoice cannot pick them up as pending items.
        for item in items {
            item.invoice(invoice_id.as_str()).send(self.client).await?;
        }
        let invoice = UpdateInvoice::new(invoice_id)
            .auto_advance(self.auto_advance)
            .send(self.client)
            .await?;

        Ok(convert_invoice(invoice))
    }
}

/// List invoices for a customer
pub async fn list_invoices(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Vec<Invoice>> {
    let customer_id = validate_stripe_id(customer_id, &["cus_"])?;
    let invoices = ListInvoice::new()
        .customer(customer_id)
        .send(client)
        .await?;

    Ok(invoices
        .data
        .into_iter()
        .filter(|invoice| {
            invoice
                .customer
                .as_ref()
                .is_some_and(|owner| owner.id().as_str() == customer_id)
        })
        .map(convert_invoice)
        .collect())
}

/// Get upcoming invoice
pub async fn get_upcoming(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Option<Invoice>> {
    let preview = CreatePreviewInvoice::new()
        .customer(validate_stripe_id(customer_id, &["cus_"])?)
        .send(client)
        .await;
    match preview {
        Ok(invoice) => Ok(Some(convert_invoice(invoice))),
        Err(StripeError::Stripe(ref error, _))
            if matches!(
                error.code,
                Some(ApiErrorsCode::InvoiceUpcomingNone | ApiErrorsCode::ResourceMissing)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Get invoice PDF URL
pub async fn get_pdf_url(client: &stripe::Client, invoice_id: &str) -> SparkResult<String> {
    let invoice = RetrieveInvoice::new(validate_stripe_id(invoice_id, &["in_"])?)
        .send(client)
        .await?;

    invoice
        .invoice_pdf
        .ok_or_else(|| SparkError::StripeError("No PDF available".to_string()))
}

pub(crate) async fn get_pdf_url_for(
    client: &stripe::Client,
    customer: &str,
    invoice_id: &str,
) -> SparkResult<String> {
    let customer = validate_stripe_id(customer, &["cus_"])?;
    let invoice = RetrieveInvoice::new(validate_stripe_id(invoice_id, &["in_"])?)
        .send(client)
        .await?;
    if invoice.id.as_ref().map(|id| id.as_str()) != Some(invoice_id)
        || invoice.customer.as_ref().map(|owner| owner.id().as_str()) != Some(customer)
    {
        return Err(SparkError::InvalidRequest(
            "Invoice is unavailable for this customer".into(),
        ));
    }
    invoice
        .invoice_pdf
        .filter(|url| crate::customer::secure_billing_url(url))
        .ok_or_else(|| SparkError::InvalidRequest("Invoice PDF is unavailable".into()))
}

/// Pay an invoice
pub async fn pay_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = PayInvoice::new(validate_stripe_id(invoice_id, &["in_"])?)
        .send(client)
        .await?;

    Ok(convert_invoice(invoice))
}

/// Void an invoice
pub async fn void_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = VoidInvoiceInvoice::new(validate_stripe_id(invoice_id, &["in_"])?)
        .send(client)
        .await?;

    Ok(convert_invoice(invoice))
}

/// Finalize a draft invoice
pub async fn finalize_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = FinalizeInvoiceInvoice::new(validate_stripe_id(invoice_id, &["in_"])?)
        .send(client)
        .await?;

    Ok(convert_invoice(invoice))
}

/// Convert Stripe invoice to our type
fn convert_invoice(inv: StripeInvoice) -> Invoice {
    let lines = inv
        .lines
        .data
        .into_iter()
        .map(|line| InvoiceLine {
            id: line.id.to_string(),
            description: line.description,
            amount: Decimal::new(line.amount, 2),
            quantity: line.quantity.unwrap_or(1) as i64,
            period_start: DateTime::from_timestamp(line.period.start, 0).unwrap_or_else(Utc::now),
            period_end: DateTime::from_timestamp(line.period.end, 0).unwrap_or_else(Utc::now),
        })
        .collect();
    let tax = inv.total_taxes.map(|taxes| {
        taxes
            .into_iter()
            .map(|tax| Decimal::new(tax.amount, 2))
            .sum()
    });

    Invoice {
        id: inv.id.map(|id| id.to_string()).unwrap_or_default(),
        number: inv.number,
        status: inv.status.map(Into::into).unwrap_or(InvoiceStatus::Draft),
        total: Decimal::new(inv.total, 2),
        subtotal: Decimal::new(inv.subtotal, 2),
        tax,
        currency: inv.currency.to_string(),
        customer_email: inv.customer_email,
        period_start: DateTime::from_timestamp(inv.period_start, 0).unwrap_or_else(Utc::now),
        period_end: DateTime::from_timestamp(inv.period_end, 0).unwrap_or_else(Utc::now),
        due_date: inv.due_date.and_then(|ts| DateTime::from_timestamp(ts, 0)),
        paid_at: inv
            .status_transitions
            .paid_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0)),
        hosted_invoice_url: inv.hosted_invoice_url,
        pdf_url: inv.invoice_pdf,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invoice_status() {
        assert_eq!(InvoiceStatus::Paid, StripeInvoiceStatus::Paid.into());
    }

    #[test]
    fn test_invoice_line() {
        let line = InvoiceLine {
            id: "il_123".to_string(),
            description: Some("Monthly subscription".to_string()),
            amount: Decimal::from(1000) / Decimal::from(100),
            quantity: 1,
            period_start: Utc::now(),
            period_end: Utc::now(),
        };

        assert_eq!(line.quantity, 1);
    }
}
