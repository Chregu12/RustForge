//! Invoice management

use crate::{parse_id, stripe_timestamp, SparkError, SparkResult};
use jiff::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use stripe_billing::{
    invoice::{
        AddLinesInvoice, AddLinesInvoiceLines, CreateInvoicePendingInvoiceItemsBehavior,
        PricingParam, UpdateInvoice,
    },
    invoice::{
        CreateInvoice, CreatePreviewInvoice, FinalizeInvoiceInvoice, ListInvoice, PayInvoice,
        RetrieveInvoice, VoidInvoiceInvoice,
    },
    InvoiceCollectionMethod, InvoiceId,
};
use stripe_core::CustomerId;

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
    pub period_start: Timestamp,
    pub period_end: Timestamp,
    pub due_date: Option<Timestamp>,
    pub paid_at: Option<Timestamp>,
    pub hosted_invoice_url: Option<String>,
    pub pdf_url: Option<String>,
    pub lines: Vec<InvoiceLine>,
}

/// Invoice status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvoiceStatus {
    Unknown,
    Draft,
    Open,
    Paid,
    Void,
    Uncollectible,
}

impl From<stripe_billing::InvoiceStatus> for InvoiceStatus {
    fn from(status: stripe_billing::InvoiceStatus) -> Self {
        match status {
            stripe_billing::InvoiceStatus::Draft => InvoiceStatus::Draft,
            stripe_billing::InvoiceStatus::Open => InvoiceStatus::Open,
            stripe_billing::InvoiceStatus::Paid => InvoiceStatus::Paid,
            stripe_billing::InvoiceStatus::Void => InvoiceStatus::Void,
            stripe_billing::InvoiceStatus::Uncollectible => InvoiceStatus::Uncollectible,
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
    pub period_start: Timestamp,
    pub period_end: Timestamp,
}

/// Invoice builder for creating custom invoices
pub struct InvoiceBuilder<'a> {
    client: &'a stripe::Client,
    customer_id: String,
    items: Vec<InvoiceItemParams>,
    auto_advance: bool,
    collection_method: CollectionMethod,
    days_until_due: Option<u32>,
    description: Option<String>,
}

#[derive(Debug, Clone)]
struct InvoiceItemParams {
    price_id: Option<String>,
    amount: Option<i64>,
    description: String,
    quantity: i64,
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
            auto_advance: true,
            collection_method: CollectionMethod::ChargeAutomatically,
            days_until_due: None,
            description: None,
        }
    }

    /// Add a line item with a price ID
    pub fn add_item(mut self, price_id: impl Into<String>, quantity: i64) -> Self {
        self.items.push(InvoiceItemParams {
            price_id: Some(price_id.into()),
            amount: None,
            description: String::new(),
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
        self.items.push(InvoiceItemParams {
            price_id: None,
            amount: Some(amount_cents),
            description: description.into(),
            quantity: 1,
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

    /// Create the invoice
    pub async fn create(self) -> SparkResult<Invoice> {
        let customer = parse_id::<CustomerId>(&self.customer_id)?.to_string();
        let mut lines = Vec::with_capacity(self.items.len());
        let mut custom_amount = false;
        for item in self.items {
            let mut line = AddLinesInvoiceLines::new();
            if let Some(price) = item.price_id {
                let mut pricing = PricingParam::new();
                pricing.price = Some(price);
                line.pricing = Some(pricing);
                line.quantity = Some(
                    u64::try_from(item.quantity)
                        .map_err(|_| SparkError::InvalidRequest("Invalid line quantity".into()))?,
                );
            } else if let Some(amount) = item.amount {
                custom_amount = true;
                line.amount = Some(amount);
                line.description = Some(item.description);
            }
            lines.push(line);
        }

        let collection = match self.collection_method {
            CollectionMethod::ChargeAutomatically => InvoiceCollectionMethod::ChargeAutomatically,
            CollectionMethod::SendInvoice => InvoiceCollectionMethod::SendInvoice,
        };
        let mut params = CreateInvoice::new()
            .customer(customer)
            .auto_advance(false)
            .pending_invoice_items_behavior(CreateInvoicePendingInvoiceItemsBehavior::Exclude)
            .collection_method(collection);
        if custom_amount {
            params = params.currency(stripe_types::Currency::USD);
        }
        if let Some(days) = self.days_until_due {
            params = params.days_until_due(days);
        }
        if let Some(desc) = self.description {
            params = params.description(desc);
        }
        // A failed line update leaves an inert draft. Never pull in pending
        // items belonging to another transaction on the same customer.
        let mut invoice = params.send(self.client).await?;
        let id = invoice
            .id
            .clone()
            .ok_or_else(|| SparkError::StripeError("Missing draft invoice ID".into()))?;
        if !lines.is_empty() {
            invoice = AddLinesInvoice::new(id.clone(), lines)
                .send(self.client)
                .await?;
        }
        if self.auto_advance {
            invoice = UpdateInvoice::new(id)
                .auto_advance(true)
                .send(self.client)
                .await?;
        }
        convert_invoice(invoice)
    }
}

/// List invoices for a customer
pub async fn list_invoices(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Vec<Invoice>> {
    let invoices = ListInvoice::new()
        .customer(parse_id::<CustomerId>(customer_id)?.to_string())
        .send(client)
        .await?;
    invoices.data.into_iter().map(convert_invoice).collect()
}

/// Get upcoming invoice
pub async fn get_upcoming(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<Option<Invoice>> {
    let preview =
        CreatePreviewInvoice::new().customer(parse_id::<CustomerId>(customer_id)?.to_string());
    match preview.send(client).await {
        Ok(invoice) => convert_invoice(invoice).map(Some),
        Err(stripe::StripeError::Stripe(e, _))
            if matches!(
                e.code,
                Some(
                    stripe::ApiErrorsCode::InvoiceUpcomingNone
                        | stripe::ApiErrorsCode::ResourceMissing
                )
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Get invoice PDF URL
pub async fn get_pdf_url(client: &stripe::Client, invoice_id: &str) -> SparkResult<String> {
    let invoice = RetrieveInvoice::new(parse_id::<InvoiceId>(invoice_id)?)
        .send(client)
        .await?;
    invoice
        .invoice_pdf
        .ok_or_else(|| SparkError::StripeError("No PDF available".to_string()))
}

/// Pay an invoice
pub async fn pay_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = PayInvoice::new(parse_id::<InvoiceId>(invoice_id)?)
        .send(client)
        .await?;
    convert_invoice(invoice)
}

/// Void an invoice
pub async fn void_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = VoidInvoiceInvoice::new(parse_id::<InvoiceId>(invoice_id)?)
        .send(client)
        .await?;
    convert_invoice(invoice)
}

/// Finalize a draft invoice
pub async fn finalize_invoice(client: &stripe::Client, invoice_id: &str) -> SparkResult<Invoice> {
    let invoice = FinalizeInvoiceInvoice::new(parse_id::<InvoiceId>(invoice_id)?)
        .send(client)
        .await?;
    convert_invoice(invoice)
}

/// Convert Stripe invoice to our type
fn convert_invoice(inv: stripe_billing::Invoice) -> SparkResult<Invoice> {
    let lines = inv
        .lines
        .data
        .into_iter()
        .map(|line| {
            Ok(InvoiceLine {
                id: line.id.to_string(),
                description: line.description,
                amount: Decimal::from(line.amount) / Decimal::from(100),
                quantity: line.quantity.unwrap_or(1) as i64,
                period_start: stripe_timestamp("invoice line period start", line.period.start)?,
                period_end: stripe_timestamp("invoice line period end", line.period.end)?,
            })
        })
        .collect::<SparkResult<Vec<_>>>()?;
    Ok(Invoice {
        id: inv.id.map(|id| id.to_string()).unwrap_or_default(),
        number: inv.number,
        status: inv.status.map(|s| s.into()).unwrap_or(InvoiceStatus::Draft),
        total: Decimal::from(inv.total) / Decimal::from(100),
        subtotal: Decimal::from(inv.subtotal) / Decimal::from(100),
        tax: inv.total_taxes.map(|taxes| {
            taxes
                .iter()
                .map(|t| Decimal::from(t.amount))
                .sum::<Decimal>()
                / Decimal::from(100)
        }),
        currency: inv.currency.to_string(),
        customer_email: inv.customer_email,
        period_start: stripe_timestamp("invoice period start", inv.period_start)?,
        period_end: stripe_timestamp("invoice period end", inv.period_end)?,
        due_date: inv
            .due_date
            .map(|seconds| stripe_timestamp("invoice due date", seconds))
            .transpose()?,
        paid_at: inv
            .status_transitions
            .paid_at
            .map(|seconds| stripe_timestamp("invoice payment", seconds))
            .transpose()?,
        hosted_invoice_url: inv.hosted_invoice_url,
        pdf_url: inv.invoice_pdf,
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invoice_status() {
        assert_eq!(
            InvoiceStatus::Paid,
            stripe_billing::InvoiceStatus::Paid.into()
        );
    }

    #[test]
    fn test_invoice_line() {
        let line = InvoiceLine {
            id: "il_123".to_string(),
            description: Some("Monthly subscription".to_string()),
            amount: Decimal::from(1000) / Decimal::from(100),
            quantity: 1,
            period_start: Timestamp::now(),
            period_end: Timestamp::now(),
        };

        assert_eq!(line.quantity, 1);
    }
}
