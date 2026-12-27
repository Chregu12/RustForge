use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    Router,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};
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

#[tokio::test]
async fn an_unconfigured_route_never_acknowledges_events() {
    let config = CashierConfig {
        webhook_secret: None,
        ..Default::default()
    };
    assert!(WebhookEndpoint::from_config(&config, |_| async { Ok(()) }).is_err());
    assert!(WebhookEndpoint::new("  ", |_| async { Ok(()) }).is_err());
    let app = Router::new().route("/", axum::routing::post(webhook_endpoint_handler));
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
    assert!(matches!(&received[1].event_type, WebhookEvent::Other(kind) if kind == "future.event"));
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
