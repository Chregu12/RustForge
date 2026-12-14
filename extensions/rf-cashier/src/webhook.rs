//! Verify and accept Stripe snapshot events on a single Axum route.
//!
//! Each endpoint owns its signing secret and callback. `Cashier::webhook()`
//! and `post(webhook_handler)` require an `Extension<WebhookEndpoint>`.
//! [`WebhookEndpoint::route`] installs it on the POST route.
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

use crate::{Cashier, CashierConfig, CashierError, CashierResult};
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
    routing::MethodRouter,
    Extension,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookPayload {
    pub id: String,
    pub event_type: WebhookEvent,
    /// Stripe event data, including `data.object` and any previous attributes.
    pub data: serde_json::Value,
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
        if secret.trim().is_empty() {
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
        Cashier::webhook().layer(Extension(self))
    }
}

/// Verify the original bytes before parsing the event. HTTP 200 means that
/// the receiver accepted the event. HTTP 400 indicates invalid input, 503 a
/// missing endpoint, and 500 a failed delivery. Errors never include secrets,
/// request contents or details from the application callback.
pub async fn webhook_handler(
    endpoint: Option<Extension<WebhookEndpoint>>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let Some(Extension(endpoint)) = endpoint else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let mut values = headers.get_all("stripe-signature").iter();
    let Some(signature) = values.next().and_then(|value| value.to_str().ok()) else {
        return StatusCode::BAD_REQUEST;
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    if values.next().is_some() || !verified(&body, signature, &endpoint.secret, now.as_secs()) {
        return StatusCode::BAD_REQUEST;
    }

    // Keep the event envelope independent of the API version on the endpoint.
    // Unknown event types can still be delivered to the application.
    #[derive(Deserialize)]
    struct Snapshot {
        id: String,
        object: String,
        #[serde(rename = "type")]
        kind: String,
        data: serde_json::Value,
    }
    let Ok(event) = serde_json::from_slice::<Snapshot>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if event.object != "event"
        || event.id.trim().is_empty()
        || event.kind.trim().is_empty()
        || !event.data["object"].is_object()
    {
        return StatusCode::BAD_REQUEST;
    }
    let payload = WebhookPayload {
        id: event.id,
        event_type: WebhookEvent::from(event.kind.as_str()),
        data: event.data,
    };
    match (endpoint.receive)(payload).await {
        Ok(()) => StatusCode::OK,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn verified(body: &[u8], header: &str, secret: &str, now: u64) -> bool {
    let fields = header
        .split(',')
        .filter_map(|part| part.trim().split_once('='));
    let mut times = fields
        .clone()
        .filter_map(|(key, value)| (key == "t").then_some(value));
    let Some(timestamp) = times.next() else {
        return false;
    };
    if times.next().is_some() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(seconds) = timestamp.parse::<u64>() else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);

    // During secret rotation Stripe includes a v1 signature per active key.
    // Use constant-time MAC verification for every full-length candidate.
    let mut matched = false;
    for (key, value) in fields {
        let mut digest = [0; 32];
        if key == "v1" && hex::decode_to_slice(value, &mut digest).is_ok() {
            matched |= mac.clone().verify_slice(&digest).is_ok();
        }
    }
    matched && now.abs_diff(seconds) <= 300
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };
    use tower::ServiceExt;

    const SECRET: &str = "whsec_local";
    const BODY: &str = r#"{"object":"event", "id":"evt_local", "type":"invoice.paid","data":{"object":{"id":"in_local"},"previous_attributes":{"paid":false}}}"#;

    fn signature(body: &str, timestamp: u64) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(format!("{timestamp}.{body}").as_bytes());
        format!(
            "t={timestamp},v1={}",
            hex::encode(mac.finalize().into_bytes())
        )
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn post(app: &Router, path: &str, body: &str, signatures: &[&str]) -> StatusCode {
        let mut request = Request::post(path);
        for value in signatures {
            request = request.header("Stripe-Signature", *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        assert!(to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());
        status
    }

    #[test]
    fn fixed_signature_uses_the_exact_body_and_a_five_minute_window() {
        // Independently generated SHA-256 HMAC over 1800000000.{"ok":true}
        let header =
            "t=1800000000,v1=9991766990368f65e548324ea0fc65a6d105442d06f883ccb3c3a7a67bd659a7";
        let raw = br#"{"ok":true}"#;
        assert!(verified(raw, header, SECRET, 1_800_000_300));
        assert!(verified(raw, header, SECRET, 1_799_999_700));
        assert!(!verified(raw, header, SECRET, 1_800_000_301));
        assert!(!verified(raw, header, SECRET, 1_799_999_699));
        assert!(!verified(br#"{"ok": true}"#, header, SECRET, 1_800_000_000));
        assert!(!verified(raw, header, "wrong", 1_800_000_000));
    }

    #[tokio::test]
    async fn an_unconfigured_route_never_acknowledges_events() {
        let config = CashierConfig {
            webhook_secret: None,
            ..Default::default()
        };
        assert!(WebhookEndpoint::from_config(&config, |_| async { Ok(()) }).is_err());
        assert!(WebhookEndpoint::new("  ", |_| async { Ok(()) }).is_err());
        let app = Router::new().route("/", Cashier::webhook());
        assert_eq!(
            post(&app, "/", BODY, &[&signature(BODY, now())]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn verified_delivery_is_route_local_and_accepts_rotated_signatures() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let endpoint = WebhookEndpoint::new(SECRET, move |event| {
            let sink = sink.clone();
            async move {
                tokio::task::yield_now().await;
                sink.lock().unwrap().push(event);
                Ok(())
            }
        })
        .unwrap();
        let other =
            WebhookEndpoint::new("whsec_other", |_| async { panic!("wrong receiver") }).unwrap();
        let app = Router::new()
            .route("/billing", endpoint.route())
            .route("/other", other.route());
        let header = format!(
            "{},v1={},v0=ignored",
            signature(BODY, now()),
            "0".repeat(64)
        );
        assert_eq!(
            post(&app, "/billing", BODY, &[&header]).await,
            StatusCode::OK
        );
        assert_eq!(
            post(&app, "/other", BODY, &[&header]).await,
            StatusCode::BAD_REQUEST
        );
        let unknown = BODY.replace("invoice.paid", "future.event");
        assert_eq!(
            post(&app, "/billing", &unknown, &[&signature(&unknown, now())]).await,
            StatusCode::OK
        );
        let received = events.lock().unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].id, "evt_local");
        assert!(matches!(received[0].event_type, WebhookEvent::InvoicePaid));
        assert_eq!(received[0].data["object"]["id"], "in_local");
        assert_eq!(received[0].data["previous_attributes"]["paid"], false);
        assert!(
            matches!(&received[1].event_type, WebhookEvent::Other(kind) if kind == "future.event")
        );
    }

    #[tokio::test]
    async fn invalid_requests_do_not_reach_the_receiver() {
        let endpoint =
            WebhookEndpoint::new(SECRET, |_| async { panic!("unexpected delivery") }).unwrap();
        let app = Router::new().route("/", endpoint.route());
        let timestamp = now();
        let header = signature(BODY, timestamp);
        let v0 = header.replace("v1=", "v0=");
        let duplicate = format!("{header},t={timestamp}");
        let expired = signature(BODY, timestamp - 600);
        let future = signature(BODY, timestamp + 600);
        let changed = signature(&BODY.replace("evt_local", "evt_new"), timestamp);
        for values in [
            vec![],
            vec!["t=invalid,v1=invalid"],
            vec![&v0],
            vec![&header, &header],
            vec![&duplicate],
            vec![&expired],
            vec![&future],
            vec![&changed],
        ] {
            assert_eq!(
                post(&app, "/", BODY, &values).await,
                StatusCode::BAD_REQUEST
            );
        }
        for body in [
            "{",
            "{}",
            r#"{"object":"event","id":"evt_1","type":"invoice.paid","data":{}}"#,
        ] {
            assert_eq!(
                post(&app, "/", body, &[&signature(body, timestamp)]).await,
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn failed_acceptance_can_be_retried_without_leaking_internal_errors() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let endpoint = WebhookEndpoint::new(SECRET, move |_| {
            let count = count.clone();
            async move {
                if count.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(CashierError::Other("private queue error".into()));
                }
                Ok(())
            }
        })
        .unwrap();
        let app = Router::new().route("/", endpoint.route());
        let header = signature(BODY, now());
        assert_eq!(
            post(&app, "/", BODY, &[&header]).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(post(&app, "/", BODY, &[&header]).await, StatusCode::OK);
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
    }
}
