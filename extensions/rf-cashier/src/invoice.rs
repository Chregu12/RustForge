//! Invoice management

use crate::errors::{CashierError, CashierResult};
use serde::{Deserialize, Serialize};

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

impl From<stripe_billing::Invoice> for Invoice {
    fn from(invoice: stripe_billing::Invoice) -> Self {
        Self {
            id: invoice.id.map(|id| id.to_string()).unwrap_or_default(),
            number: invoice.number,
            amount_due: invoice.amount_due,
            amount_paid: invoice.amount_paid,
            status: invoice
                .status
                .map(|s| format!("{:?}", s))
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

    /// Create and send the invoice
    pub async fn create(self, customer_id: &str) -> CashierResult<Invoice> {
        self.create_with(&crate::config::get_config().stripe_client(), customer_id)
            .await
    }

    async fn create_with(
        self,
        client: &stripe::Client,
        customer_id: &str,
    ) -> CashierResult<Invoice> {
        use stripe_billing::invoice::{
            AddLinesInvoice, AddLinesInvoiceLines, CreateInvoice,
            CreateInvoicePendingInvoiceItemsBehavior, UpdateInvoice,
        };
        use stripe_billing::InvoiceCollectionMethod;
        let customer: stripe_core::CustomerId = crate::errors::parse_id(customer_id)?;
        let collection = match self.collection_method {
            CollectionMethod::ChargeAutomatically => InvoiceCollectionMethod::ChargeAutomatically,
            CollectionMethod::SendInvoice => InvoiceCollectionMethod::SendInvoice,
        };

        // Keep the draft isolated from pending items on other invoices and
        // enable automatic collection only after Stripe has accepted the line.
        let draft = CreateInvoice::new()
            .customer(customer.to_string())
            .currency(stripe_types::Currency::USD)
            .auto_advance(false)
            .pending_invoice_items_behavior(CreateInvoicePendingInvoiceItemsBehavior::Exclude)
            .collection_method(collection)
            .send(client)
            .await?;
        let id = draft
            .id
            .ok_or_else(|| CashierError::StripeError("Missing draft invoice ID".into()))?;
        let mut line = AddLinesInvoiceLines::new();
        line.amount = Some(self.amount);
        line.description = Some(self.description);
        let mut invoice = AddLinesInvoice::new(id.clone(), vec![line])
            .send(client)
            .await?;
        if self.auto_advance {
            invoice = UpdateInvoice::new(id)
                .auto_advance(true)
                .send(client)
                .await?;
        }
        Ok(Invoice::from(invoice))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::post, Form, Json, Router};
    use serde_json::json;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    fn invoice(amount: i64) -> serde_json::Value {
        json!({
            "object":"invoice","id":"in_test","amount_due":amount,"amount_overpaid":0,
            "amount_paid":0,"amount_remaining":amount,"amount_shipping":0,
            "attempt_count":0,"attempted":false,"automatic_tax":{"enabled":false},
            "collection_method":"charge_automatically","created":123,"currency":"usd",
            "default_tax_rates":[],"discounts":[],"issuer":{"type":"self"},
            "lines":{"object":"list","data":[],"has_more":false,"url":"/v1/invoices/in_test/lines"},
            "livemode":false,"payment_settings":{},"period_start":123,"period_end":234,
            "post_payment_credit_notes_amount":0,"pre_payment_credit_notes_amount":0,
            "starting_balance":0,"status":"draft","status_transitions":{},"subtotal":amount,"total":amount
        })
    }

    #[tokio::test]
    async fn advance_only_after_this_drafts_line_has_been_confirmed() {
        type Fields = Form<HashMap<String, String>>;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let draft = calls.clone();
        let line = calls.clone();
        let advance = calls.clone();
        let routes = Router::new()
            .route("/v1/invoices", post(move |Form(fields): Fields| async move {
                draft.lock().unwrap().push("draft");
                assert_eq!(fields["pending_invoice_items_behavior"], "exclude");
                assert_eq!(fields["customer"], "cus_test");
                assert_eq!(fields["auto_advance"], "false");
                Json(invoice(0))
            }))
            .route("/v1/invoices/in_test/add_lines", post(move |Form(fields): Fields| async move {
                line.lock().unwrap().push("line");
                assert_eq!(fields["lines[0][description]"], "Consulting");
                if fields["lines[0][amount]"] == "500" {
                    (StatusCode::OK, Json(invoice(500)))
                } else {
                    (StatusCode::BAD_REQUEST,Json(json!({"error":{"type":"invalid_request_error","message":"invalid line"}})))
                }
            }))
            .route("/v1/invoices/in_test", post(move |Form(fields): Fields| async move {
                advance.lock().unwrap().push("advance");
                assert_eq!(fields["auto_advance"], "true");
                Json(invoice(500))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let client = stripe::ClientBuilder::new("sk_test_local_fixture")
            .url(base)
            .build()
            .unwrap();
        let invoice = InvoiceBuilder::new(1, 500, "Consulting")
            .create_with(&client, "cus_test")
            .await
            .unwrap();
        assert_eq!(invoice.amount_due, 500);
        assert_eq!(invoice.id, "in_test");
        assert!(InvoiceBuilder::new(1, 400, "Consulting")
            .create_with(&client, "cus_test")
            .await
            .is_err());
        assert_eq!(
            *calls.lock().unwrap(),
            ["draft", "line", "advance", "draft", "line"]
        );
    }
}
