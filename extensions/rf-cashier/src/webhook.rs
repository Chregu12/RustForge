//! Verify and accept Stripe snapshot events on a single Axum route.
//!
//! Each endpoint owns its signing secret and callback. `Cashier::webhook()`
//! can accept a route-specific `WebhookEndpoint`.
//! [`WebhookEndpoint::route`] installs that endpoint on a POST route.
//!
//! ```no_run
//! use axum::Router;
//! use rf_cashier::{CashierResult, WebhookEndpoint, WebhookPayload};
//! use std::future::Future;
//!
//! fn routes<F, Fut>(enqueue: F) -> Result<Router, Box<dyn std::error::Error>>
//! where
//!     F: Fn(WebhookPayload) -> Fut + Send + Sync + 'static,
//!     Fut: Future<Output = CashierResult<()>> + Send + 'static,
//! {
//!     let secret = std::env::var("STRIPE_WEBHOOK_SECRET")?;
//!     let endpoint = WebhookEndpoint::new(secret, enqueue)?;
//!     Ok(Router::new().route("/stripe/webhook", endpoint.route()))
//! }
//! ```
//!
//! Return `Ok(())` only after durable acceptance. Deduplicate by the event ID
//! when recording or enqueuing the event. Process expensive work separately.
//! Stripe can retry deliveries, including after a timeout. Synchronize the
//! server clock with a trusted time source for the five-minute signature window.
//!
//! See [Stripe's delivery and signature guidance](https://docs.stripe.com/webhooks).
//! Thin events have a different payload and need a separate endpoint.

use crate::checkout::{CheckoutState, CHECKOUT_REFERENCE_PREFIX};
use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use crate::store::{subscription_store, SubscriptionStore};
use crate::CashierConfig;
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::MethodRouter,
    Extension,
};
use serde::{Deserialize, Serialize};
use std::{future::Future, pin::Pin, sync::Arc};

/// Webhook event types
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEvent {
    CustomerSubscriptionCreated,
    CustomerSubscriptionUpdated,
    CustomerSubscriptionDeleted,
    CustomerSubscriptionTrialWillEnd,
    InvoicePaid,
    InvoicePaymentFailed,
    InvoicePaymentActionRequired,
    PaymentIntentSucceeded,
    PaymentIntentPaymentFailed,
    CustomerUpdated,
    CustomerDeleted,
    PaymentMethodAttached,
    PaymentMethodDetached,
    Other(String),
}

impl From<&str> for WebhookEvent {
    fn from(s: &str) -> Self {
        match s {
            "customer.subscription.created" => WebhookEvent::CustomerSubscriptionCreated,
            "customer.subscription.updated" => WebhookEvent::CustomerSubscriptionUpdated,
            "customer.subscription.deleted" => WebhookEvent::CustomerSubscriptionDeleted,
            "customer.subscription.trial_will_end" => {
                WebhookEvent::CustomerSubscriptionTrialWillEnd
            }
            "invoice.paid" => WebhookEvent::InvoicePaid,
            "invoice.payment_failed" => WebhookEvent::InvoicePaymentFailed,
            "invoice.payment_action_required" => WebhookEvent::InvoicePaymentActionRequired,
            "payment_intent.succeeded" => WebhookEvent::PaymentIntentSucceeded,
            "payment_intent.payment_failed" => WebhookEvent::PaymentIntentPaymentFailed,
            "customer.updated" => WebhookEvent::CustomerUpdated,
            "customer.deleted" => WebhookEvent::CustomerDeleted,
            "payment_method.attached" => WebhookEvent::PaymentMethodAttached,
            "payment_method.detached" => WebhookEvent::PaymentMethodDetached,
            other => WebhookEvent::Other(other.to_string()),
        }
    }
}

/// Webhook payload
#[derive(Clone, Serialize, Deserialize)]
pub struct WebhookPayload {
    pub id: String,
    pub event_type: WebhookEvent,
    /// Stripe event data, including `data.object` and any previous attributes.
    pub data: serde_json::Value,
}

impl std::fmt::Debug for WebhookPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookPayload")
            .field("id", &self.id)
            .field("event_type", &self.event_type)
            .finish_non_exhaustive()
    }
}

type Delivery = Pin<Box<dyn Future<Output = CashierResult<()>> + Send>>;

/// A signing secret and an async receiver scoped to one Stripe endpoint.
#[derive(Clone)]
pub struct WebhookEndpoint {
    secret: Arc<str>,
    receive: Arc<dyn Fn(WebhookPayload) -> Delivery + Send + Sync>,
}

impl WebhookEndpoint {
    /// Configure an endpoint using its Stripe signing secret.
    pub fn new<F, Fut>(secret: impl AsRef<str>, receive: F) -> CashierResult<Self>
    where
        F: Fn(WebhookPayload) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CashierResult<()>> + Send + 'static,
    {
        let secret = secret.as_ref();
        if secret.is_empty() || secret.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(CashierError::ConfigError(
                "Missing webhook signing secret".into(),
            ));
        }
        Ok(Self {
            secret: Arc::from(secret),
            receive: Arc::new(move |payload| Box::pin(receive(payload))),
        })
    }

    /// Read the configured secret once. Missing or empty secrets fail at startup.
    pub fn from_config<F, Fut>(config: &CashierConfig, receive: F) -> CashierResult<Self>
    where
        F: Fn(WebhookPayload) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CashierResult<()>> + Send + 'static,
    {
        Self::new(
            config.webhook_secret.as_deref().unwrap_or_default(),
            receive,
        )
    }

    /// Attach this receiver and signing secret to a POST route.
    pub fn route(self) -> MethodRouter {
        axum::routing::post(webhook_endpoint_handler).layer(Extension(self))
    }
}

/// Verify the original Stripe event before delivering it to this route's receiver.
pub async fn webhook_endpoint_handler(
    endpoint: Option<Extension<WebhookEndpoint>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(Extension(endpoint)) = endpoint else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let Some(signature) = signature(&headers) else {
        return StatusCode::BAD_REQUEST;
    };
    let event = match rf_stripe_webhooks::verify(&body, signature, &endpoint.secret) {
        Ok(event) => event,
        Err(rf_stripe_webhooks::Error::Clock | rf_stripe_webhooks::Error::MissingSecret) => {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        Err(_) => return StatusCode::BAD_REQUEST,
    };

    #[derive(Deserialize)]
    struct Snapshot {
        object: String,
        data: serde_json::Value,
    }
    let Ok(snapshot) = serde_json::from_slice::<Snapshot>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if snapshot.object != "event" {
        return StatusCode::BAD_REQUEST;
    }
    let payload = WebhookPayload {
        id: event.id,
        event_type: WebhookEvent::from(event.event_type.as_str()),
        data: snapshot.data,
    };
    match (endpoint.receive)(payload).await {
        Ok(()) => StatusCode::OK,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) async fn route_webhook(
    endpoint: Option<Extension<WebhookEndpoint>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match endpoint {
        Some(endpoint) => webhook_endpoint_handler(Some(endpoint), headers, body)
            .await
            .into_response(),
        None => webhook_handler(headers, body).await.into_response(),
    }
}

fn signature(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all("stripe-signature").iter();
    let signature = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(signature)
}

/// Apply a signed subscription or invoice notification to a locally linked
/// subscription. Use [crate::Cashier::create_subscription_tables] before accepting traffic.
/// A 204 response means this endpoint does not handle that class of event.
pub async fn webhook_handler(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let config = crate::config::get_config();
    handle(&headers, &body, config.webhook_secret.as_deref(), || {
        let store = subscription_store()?;
        if config.stripe_secret.trim().is_empty() {
            return Err(CashierError::ConfigError("Stripe API key required".into()));
        }
        let client = config.try_stripe_client()?;
        Ok((store, client))
    })
    .await
}

async fn handle<'a>(
    headers: &HeaderMap,
    body: &[u8],
    secret: Option<&str>,
    backend: impl FnOnce() -> CashierResult<(SubscriptionStore<'a>, stripe::Client)>,
) -> StatusCode {
    let Some(secret) = secret.filter(|value| !value.trim().is_empty()) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let Some(signature) = signature(headers) else {
        return StatusCode::BAD_REQUEST;
    };
    let event = match rf_stripe_webhooks::verify(body, signature, secret) {
        Ok(event) => event,
        Err(rf_stripe_webhooks::Error::Clock | rf_stripe_webhooks::Error::MissingSecret) => {
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    let result = if matches!(
        event.event_type.as_str(),
        "checkout.session.completed"
            | "checkout.session.async_payment_succeeded"
            | "checkout.session.async_payment_failed"
            | "checkout.session.expired"
    ) {
        let checkout = match checkout_event(&event) {
            Ok(Some(checkout)) => checkout,
            Ok(None) => return StatusCode::NO_CONTENT,
            Err(_) => return StatusCode::BAD_REQUEST,
        };
        let Ok((store, client)) = backend() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        store.apply_checkout(checkout, &client).await
    } else {
        let subscription = match linked_subscription(&event) {
            Ok(Some(id)) => id,
            Ok(None) => return StatusCode::NO_CONTENT,
            Err(_) => return StatusCode::BAD_REQUEST,
        };
        let Ok((store, client)) = backend() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        store.refresh_event(&event.id, subscription, &client).await
    };
    match result {
        Ok(()) => StatusCode::OK,
        Err(CashierError::InvalidWebhookPayload(_)) => StatusCode::BAD_REQUEST,
        // Creation notifications may arrive before the associated local row.
        // Stripe must be able to retry a failed fetch or write.
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(crate) struct CheckoutEvent<'a> {
    pub event_id: &'a str,
    pub id: &'a str,
    pub reference: &'a str,
    pub customer: &'a str,
    pub mode: &'a str,
    pub state: CheckoutState,
    pub subscription: Option<&'a str>,
}

fn checkout_event(event: &rf_stripe_webhooks::Event) -> CashierResult<Option<CheckoutEvent<'_>>> {
    let object = &event.object;
    let Some(reference) = object["client_reference_id"]
        .as_str()
        .filter(|reference| reference.starts_with(CHECKOUT_REFERENCE_PREFIX))
    else {
        return Ok(None);
    };
    let invalid = || CashierError::InvalidWebhookPayload("Invalid Checkout notification".into());
    if object["object"] != "checkout.session" {
        return Err(invalid());
    }
    let id = object["id"].as_str().ok_or_else(invalid)?;
    let customer = stripe_reference(&object["customer"]).ok_or_else(invalid)?;
    validate_stripe_id(id, &["cs_"]).map_err(|_| invalid())?;
    validate_stripe_id(customer, &["cus_"]).map_err(|_| invalid())?;
    let mode = object["mode"].as_str().ok_or_else(invalid)?;
    if !matches!(mode, "subscription" | "payment" | "setup") {
        return Err(invalid());
    }
    let state = match event.event_type.as_str() {
        "checkout.session.async_payment_failed" | "checkout.session.expired" => {
            CheckoutState::Failed
        }
        _ if object["status"] == "complete"
            && (mode == "setup"
                || matches!(
                    object["payment_status"].as_str(),
                    Some("paid" | "no_payment_required")
                )) =>
        {
            CheckoutState::Complete
        }
        "checkout.session.completed"
            if object["status"] == "complete" && object["payment_status"] == "unpaid" =>
        {
            CheckoutState::Pending
        }
        _ => return Err(invalid()),
    };
    let subscription = if state == CheckoutState::Complete && mode == "subscription" {
        let id = stripe_reference(&object["subscription"]).ok_or_else(invalid)?;
        Some(validate_stripe_id(id, &["sub_"]).map_err(|_| invalid())?)
    } else {
        None
    };
    Ok(Some(CheckoutEvent {
        event_id: &event.id,
        id,
        reference,
        customer,
        mode,
        state,
        subscription,
    }))
}

fn stripe_reference(value: &serde_json::Value) -> Option<&str> {
    value.as_str().or_else(|| value.get("id")?.as_str())
}

fn linked_subscription(event: &rf_stripe_webhooks::Event) -> CashierResult<Option<&str>> {
    use WebhookEvent::*;
    let object = &event.object;
    let invalid = || CashierError::InvalidWebhookPayload("Invalid subscription reference".into());
    let reference = match WebhookEvent::from(event.event_type.as_str()) {
        CustomerSubscriptionCreated
        | CustomerSubscriptionUpdated
        | CustomerSubscriptionDeleted
        | CustomerSubscriptionTrialWillEnd => {
            if object["object"] != "subscription" {
                return Err(invalid());
            }
            object.get("id").ok_or_else(invalid)?
        }
        InvoicePaid | InvoicePaymentFailed | InvoicePaymentActionRequired => {
            if object["object"] != "invoice" {
                return Err(invalid());
            }
            // Stripe's newer invoice schema nests the originating subscription.
            let Some(value) = object
                .pointer("/parent/subscription_details/subscription")
                .or_else(|| object.get("subscription"))
                .filter(|v| !v.is_null())
            else {
                return Ok(None);
            };
            value
        }
        _ => return Ok(None),
    };
    let id = stripe_reference(reference).ok_or_else(invalid)?;
    if !(5..=255).contains(&id.len()) {
        return Err(invalid());
    }
    validate_stripe_id(id, &["sub_"])
        .map(Some)
        .map_err(|_| invalid())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod endpoint_tests;
