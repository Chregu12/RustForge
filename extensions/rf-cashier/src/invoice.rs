//! Invoice management

use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use serde::{Deserialize, Serialize};
use stripe_billing::invoice::{CreateInvoice, CreateInvoiceAutomaticTax, UpdateInvoice};
use stripe_billing::invoice_item::CreateInvoiceItem;
use stripe_billing::{Invoice as StripeInvoice, InvoiceCollectionMethod};
use stripe_types::Currency;

/// Invoice
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invoice {
    pub id: String,
    pub number: Option<String>,
    pub amount_due: i64,
    pub amount_paid: i64,
    pub status: String,
    pub pdf_url: Option<String>,
    pub hosted_invoice_url: Option<String>,
}

impl From<StripeInvoice> for Invoice {
    fn from(invoice: StripeInvoice) -> Self {
        Self {
            id: invoice.id.map(|id| id.to_string()).unwrap_or_default(),
            number: invoice.number,
            amount_due: invoice.amount_due,
            amount_paid: invoice.amount_paid,
            status: invoice
                .status
                .map(|status| crate::stripe_variant_name(status.as_str()))
                .unwrap_or_default(),
            pdf_url: invoice.invoice_pdf,
            hosted_invoice_url: invoice.hosted_invoice_url,
        }
    }
}

/// Builder for creating invoices
pub struct InvoiceBuilder {
    #[allow(dead_code)]
    billable_id: i64,
    amount: i64,
    description: String,
    auto_advance: bool,
    collection_method: CollectionMethod,
    days_until_due: u32,
    automatic_tax: bool,
}

/// Collection method for invoices
#[derive(Debug, Clone)]
pub enum CollectionMethod {
    ChargeAutomatically,
    SendInvoice,
}

impl InvoiceBuilder {
    /// Create a new invoice builder
    pub fn new(billable_id: i64, amount: i64, description: &str) -> Self {
        Self {
            billable_id,
            amount,
            description: description.to_string(),
            auto_advance: true,
            collection_method: CollectionMethod::ChargeAutomatically,
            days_until_due: 30,
            automatic_tax: false,
        }
    }

    /// Set auto advance
    pub fn auto_advance(mut self, auto_advance: bool) -> Self {
        self.auto_advance = auto_advance;
        self
    }

    /// Send invoice instead of charging automatically
    pub fn send_invoice(mut self) -> Self {
        self.collection_method = CollectionMethod::SendInvoice;
        self
    }

    /// Set payment terms for an invoice sent to the customer.
    pub fn days_until_due(mut self, days: u32) -> Self {
        self.days_until_due = days;
        self
    }

    /// Calculate tax with Stripe Tax.
    pub fn automatic_tax(mut self, enabled: bool) -> Self {
        self.automatic_tax = enabled;
        self
    }

    /// Create and send the invoice
    pub async fn create(self, customer_id: &str) -> CashierResult<Invoice> {
        let config = crate::config::get_config();
        self.create_with_client(&config.try_stripe_client()?, customer_id, &config.currency)
            .await
    }

    async fn create_with_client(
        self,
        client: &stripe::Client,
        customer_id: &str,
        currency: &str,
    ) -> CashierResult<Invoice> {
        let currency = currency
            .parse::<Currency>()
            .unwrap_or_else(|never| match never {});
        if matches!(currency, Currency::Unknown(_)) {
            return Err(CashierError::ConfigError("Invalid invoice currency".into()));
        }
        let customer_id = validate_stripe_id(customer_id, &["cus_"])?;
        let collection = match self.collection_method {
            CollectionMethod::ChargeAutomatically => InvoiceCollectionMethod::ChargeAutomatically,
            CollectionMethod::SendInvoice => InvoiceCollectionMethod::SendInvoice,
        };
        let mut draft = CreateInvoice::new()
            .customer(customer_id)
            .currency(currency.clone())
            .auto_advance(false)
            .collection_method(collection);
        if matches!(self.collection_method, CollectionMethod::SendInvoice) {
            draft = draft.days_until_due(self.days_until_due);
        }
        if self.automatic_tax {
            draft = draft.automatic_tax(CreateInvoiceAutomaticTax::new(true));
        }
        let draft = draft.send(client).await?;
        let invoice_id = draft.id.ok_or_else(|| {
            CashierError::StripeError("Stripe returned a draft invoice without an ID".into())
        })?;

        // Attach the item directly so another invoice cannot pick it up as pending.
        CreateInvoiceItem::new()
            .customer(customer_id)
            .invoice(invoice_id.as_str())
            .amount(self.amount)
            .currency(currency)
            .description(self.description)
            .send(client)
            .await?;
        let invoice = UpdateInvoice::new(invoice_id)
            .auto_advance(self.auto_advance)
            .send(client)
            .await?;

        Ok(Invoice::from(invoice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{body_string_contains, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn stripe_invoice_applies_tax_currency_and_payment_terms() {
        let provider = MockServer::start().await;
        let invoice = json!({
            "id":"in_fixture","object":"invoice","amount_due":250,"amount_overpaid":0,
            "amount_paid":0,"amount_remaining":250,"amount_shipping":0,"attempt_count":0,
            "attempted":false,"automatic_tax":{"enabled":true},"collection_method":"send_invoice",
            "created":1700000000,"currency":"chf","default_tax_rates":[],"discounts":[],
            "issuer":{"type":"self"},"lines":{"object":"list","has_more":false,"url":"/lines","data":[]},
            "livemode":false,"payment_settings":{},"period_end":1700000000,"period_start":1700000000,
            "post_payment_credit_notes_amount":0,"pre_payment_credit_notes_amount":0,
            "starting_balance":0,"status_transitions":{},"subtotal":250,"total":250
        });
        Mock::given(method("POST"))
            .and(path("/v1/invoices"))
            .and(body_string_contains("automatic_tax[enabled]=true"))
            .and(body_string_contains("days_until_due=14"))
            .and(body_string_contains("currency=chf"))
            .respond_with(ResponseTemplate::new(200).set_body_json(invoice.clone()))
            .expect(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/invoiceitems"))
            .and(body_string_contains("invoice=in_fixture"))
            .and(body_string_contains("currency=chf"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"ii_fixture","object":"invoiceitem","amount":250,"currency":"chf",
                "customer":"cus_fixture","date":1700000000,"discountable":true,
                "livemode":false,"period":{"start":1700000000,"end":1700000001},
                "proration":false,"quantity":1,"quantity_decimal":"1"
            })))
            .expect(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/invoices/in_fixture"))
            .and(body_string_contains("auto_advance=true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(invoice))
            .expect(1)
            .mount(&provider)
            .await;
        let result = InvoiceBuilder::new(42, 250, "local fixture")
            .send_invoice()
            .days_until_due(14)
            .automatic_tax(true)
            .create_with_client(
                &crate::test_fixtures::client(&provider),
                "cus_fixture",
                "chf",
            )
            .await
            .unwrap();
        assert_eq!(result.id, "in_fixture");
        provider.verify().await;
    }
}
