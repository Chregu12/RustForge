//! Stripe webhook handling

use crate::{SparkError, SparkResult};
use serde::{Deserialize, Serialize};

/// Webhook event
#[derive(Clone, Serialize, Deserialize)]
pub struct WebhookEvent {
    pub id: String,
    pub event_type: String,
    pub data: serde_json::Value,
    pub created: i64,
}

impl std::fmt::Debug for WebhookEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookEvent")
            .field("id", &self.id)
            .field("event_type", &self.event_type)
            .finish_non_exhaustive()
    }
}

/// Verify webhook signature
pub fn verify_signature(payload: &str, signature: &str, secret: &str) -> SparkResult<WebhookEvent> {
    let event = rf_stripe_webhooks::verify(payload.as_bytes(), signature, secret)
        .map_err(|error| SparkError::WebhookError(error.to_string()))?;
    Ok(WebhookEvent {
        id: event.id,
        event_type: event.event_type,
        data: event.object,
        created: event
            .created
            .ok_or_else(|| SparkError::WebhookError("Missing event creation time".into()))?,
    })
}

/// Webhook handler
pub struct WebhookHandler {
    secret: String,
    handlers: std::collections::HashMap<String, Box<dyn Fn(&WebhookEvent) + Send + Sync>>,
}

impl WebhookHandler {
    pub fn new(secret: String) -> Self {
        Self {
            secret,
            handlers: std::collections::HashMap::new(),
        }
    }

    /// Register a handler for an event type
    pub fn on<F>(mut self, event_type: &str, handler: F) -> Self
    where
        F: Fn(&WebhookEvent) + Send + Sync + 'static,
    {
        self.handlers
            .insert(event_type.to_string(), Box::new(handler));
        self
    }

    /// Handle a webhook request
    pub fn handle(&self, payload: &str, signature: &str) -> SparkResult<()> {
        let event = verify_signature(payload, signature, &self.secret)?;

        if let Some(handler) = self.handlers.get(&event.event_type) {
            handler(&event);
        }

        Ok(())
    }

    /// Get all registered event types
    pub fn registered_events(&self) -> Vec<&str> {
        self.handlers.keys().map(|s| s.as_str()).collect()
    }
}

/// Common Stripe webhook event types
pub mod events {
    pub const CUSTOMER_CREATED: &str = "customer.created";
    pub const CUSTOMER_UPDATED: &str = "customer.updated";
    pub const CUSTOMER_DELETED: &str = "customer.deleted";

    pub const SUBSCRIPTION_CREATED: &str = "customer.subscription.created";
    pub const SUBSCRIPTION_UPDATED: &str = "customer.subscription.updated";
    pub const SUBSCRIPTION_DELETED: &str = "customer.subscription.deleted";
    pub const SUBSCRIPTION_TRIAL_WILL_END: &str = "customer.subscription.trial_will_end";

    pub const INVOICE_CREATED: &str = "invoice.created";
    pub const INVOICE_PAID: &str = "invoice.paid";
    pub const INVOICE_PAYMENT_FAILED: &str = "invoice.payment_failed";
    pub const INVOICE_FINALIZED: &str = "invoice.finalized";

    pub const PAYMENT_INTENT_SUCCEEDED: &str = "payment_intent.succeeded";
    pub const PAYMENT_INTENT_FAILED: &str = "payment_intent.payment_failed";

    pub const CHARGE_SUCCEEDED: &str = "charge.succeeded";
    pub const CHARGE_FAILED: &str = "charge.failed";
    pub const CHARGE_REFUNDED: &str = "charge.refunded";

    pub const PAYMENT_METHOD_ATTACHED: &str = "payment_method.attached";
    pub const PAYMENT_METHOD_DETACHED: &str = "payment_method.detached";
}

/// Extract subscription from webhook event
pub fn extract_subscription(event: &WebhookEvent) -> Option<SubscriptionWebhookData> {
    serde_json::from_value(event.data.clone()).ok()
}

/// Subscription webhook data
#[derive(Debug, Clone, Deserialize)]
pub struct SubscriptionWebhookData {
    pub id: String,
    pub customer: String,
    pub status: String,
    pub current_period_start: i64,
    pub current_period_end: i64,
    pub cancel_at_period_end: bool,
    pub canceled_at: Option<i64>,
    pub trial_start: Option<i64>,
    pub trial_end: Option<i64>,
}

/// Extract invoice from webhook event
pub fn extract_invoice(event: &WebhookEvent) -> Option<InvoiceWebhookData> {
    serde_json::from_value(event.data.clone()).ok()
}

/// Invoice webhook data
#[derive(Debug, Clone, Deserialize)]
pub struct InvoiceWebhookData {
    pub id: String,
    pub customer: String,
    pub status: String,
    pub total: i64,
    pub currency: String,
    pub paid: bool,
    pub hosted_invoice_url: Option<String>,
    pub invoice_pdf: Option<String>,
}

/// Extract payment intent from webhook event
pub fn extract_payment_intent(event: &WebhookEvent) -> Option<PaymentIntentWebhookData> {
    serde_json::from_value(event.data.clone()).ok()
}

/// Payment intent webhook data
#[derive(Debug, Clone, Deserialize)]
pub struct PaymentIntentWebhookData {
    pub id: String,
    pub customer: Option<String>,
    pub status: String,
    pub amount: i64,
    pub currency: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsigned_payload_never_reaches_the_app() {
        let handler = WebhookHandler::new(String::new()).on(events::INVOICE_PAID, |_| {
            panic!("unverified event delivered")
        });
        assert!(handler.handle("{}", "").is_err());
    }

    #[test]
    fn test_webhook_handler() {
        let handler =
            WebhookHandler::new("secret".to_string()).on(events::INVOICE_PAID, |_event| {
                println!("Invoice paid!");
            });

        assert!(handler.registered_events().contains(&events::INVOICE_PAID));
    }
}
