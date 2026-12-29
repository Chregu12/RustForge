use super::*;
use crate::test_fixtures::{client, stripe_subscription};
use crate::{CashierConfig, CheckoutBuilder, SubscriptionStatus};
use axum::{routing::post, Router};
use hmac::{Hmac, Mac};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};
use serde_json::{json, Value};
use sha2::Sha256;
use std::sync::Arc;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use wiremock::{
    matchers::{body_string_contains, header_regex, method, path},
    Mock, MockServer, ResponseTemplate,
};

const SECRET: &str = "whsec_fixture";

fn signed(body: &[u8]) -> String {
    let timestamp = OffsetDateTime::now_utc().unix_timestamp();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{timestamp}.").as_bytes());
    mac.update(body);
    format!(
        "t={timestamp},v1={}",
        hex::encode(mac.finalize().into_bytes())
    )
}

async fn deliver(addr: std::net::SocketAddr, event: &Value, expected: u16) {
    let body = serde_json::to_vec(event).unwrap();
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket.write_all(format!(
        "POST /stripe HTTP/1.1\r\nHost: {addr}\r\nStripe-Signature: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        signed(&body), body.len()
    ).as_bytes()).await.unwrap();
    socket.write_all(&body).await.unwrap();
    let mut result = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        socket.read_to_string(&mut result),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        result.starts_with(&format!("HTTP/1.1 {expected} ")),
        "{result}"
    );
    assert!(!result.contains("fixture"));
}

#[tokio::test]
async fn no_unverified_input_reaches_the_database_or_payment_client() {
    let config = CashierConfig::new("sk_test_private", "pk_test_private").webhook_secret(SECRET);
    assert!(!format!("{config:?}").contains("private"));
    assert!(!format!("{config:?}").contains(SECRET));
    let denied = || panic!("invalid requests must be rejected before database or API access");
    let invoice=br#"{"id":"evt_fixture","type":"invoice.paid","api_version":"2024-06-20","data":{"object":{"id":"in_fixture","object":"invoice"}}}"#;
    let mut headers = HeaderMap::new();
    assert_eq!(
        handle(&headers, invoice, None, denied).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        handle(&headers, invoice, Some(""), denied).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        handle(&headers, invoice, Some(SECRET), denied).await,
        StatusCode::BAD_REQUEST
    );
    headers.insert("stripe-signature", signed(invoice).parse().unwrap());
    assert_eq!(
        handle(&headers, invoice, Some(SECRET), denied).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        handle(&headers, b"{}", Some(SECRET), denied).await,
        StatusCode::BAD_REQUEST
    );
    headers.append("stripe-signature", signed(invoice).parse().unwrap());
    assert_eq!(
        handle(&headers, invoice, Some(SECRET), denied).await,
        StatusCode::BAD_REQUEST
    );
}

async fn exercise(database: DatabaseConnection) {
    let config = Arc::new(CashierConfig {
        subscription_table: "billing_subs".into(),
        subscription_item_table: "billing_items".into(),
        ..CashierConfig::new("sk_test_fixture", "pk_test_fixture").webhook_secret(SECRET)
    });
    let store = SubscriptionStore::new(&database, &config);
    store.create_tables().await.unwrap();
    store.create_tables().await.unwrap();
    let stripe = MockServer::start().await;
    let api = client(&stripe);
    let webhook_api = api.clone();
    let db = database.clone();
    let cfg = config.clone();
    let app = Router::new().route(
        "/stripe",
        post(move |headers: HeaderMap, body: Bytes| {
            let (cfg, db, api) = (cfg.clone(), db.clone(), webhook_api.clone());
            async move {
                handle(&headers, &body, Some(SECRET), || {
                    Ok((SubscriptionStore::new(&db, &cfg), api))
                })
                .await
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let created = json!({"id":"evt_created","type":"customer.subscription.created","data":{"object":{
        "object":"subscription","id":"sub_fixture","metadata":{"user_id":"700"},"status":"active"
    }}});
    // A creation event can precede the local checkout transaction.
    deliver(addr, &created, 503).await;
    assert!(stripe.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST"))
        .and(path("/v1/checkout/sessions"))
        .and(header_regex("idempotency-key", "^rf_cashier_[0-9a-f]{64}$"))
        .and(body_string_contains("client_reference_id=rf_cashier_"))
        .and(body_string_contains("customer=cus_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "checkout.session", "id": "cs_fixture",
            "automatic_tax": { "enabled": false }, "created": 1_700_000_000_i64,
            "custom_fields": [], "custom_text": {}, "expires_at": 1_700_001_000_i64,
            "livemode": false, "mode": "subscription", "payment_method_types": ["card"],
            "payment_status": "unpaid", "shipping_options": [],
            "url": "https://checkout.example.test/session"
        })))
        .expect(1)
        .mount(&stripe)
        .await;
    let checkout = CheckoutBuilder::new(42, "price_fixture")
        .for_billable_type("account")
        .success_url("https://app.example.test/checkout/done")
        .create_tracked_with(&store, &api, "usd", "cus_fixture", "invoice-123")
        .await
        .unwrap();
    let repeated = CheckoutBuilder::new(42, "price_fixture")
        .for_billable_type("account")
        .success_url("https://app.example.test/checkout/done")
        .create_tracked_with(&store, &api, "usd", "cus_fixture", "invoice-123")
        .await
        .unwrap();
    assert_eq!(checkout.id, repeated.id);
    assert_eq!(checkout.url, repeated.url);
    assert!(CheckoutBuilder::new(42, "price_fixture")
        .for_billable_type("account")
        .success_url("https://app.example.test/checkout/done")
        .quantity(2)
        .create_tracked_with(&store, &api, "usd", "cus_fixture", "invoice-123")
        .await
        .is_err());
    let requests = stripe.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let reference = requests[0].headers["idempotency-key"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(checkout.id, "cs_fixture");
    assert_eq!(checkout.url, "https://checkout.example.test/session");
    assert!(store
        .checkout_for("user", 42, &checkout.id)
        .await
        .unwrap()
        .is_none());
    stripe.verify().await;
    stripe.reset().await;

    let mut checkout_event = json!({"id":"evt_checkout_waiting","type":"checkout.session.completed","data":{"object":{
        "object":"checkout.session","id":checkout.id,"customer":"cus_fixture",
        "mode":"subscription","status":"complete","payment_status":"unpaid",
        "client_reference_id":reference,"subscription":"sub_fixture","metadata":{"user_id":"700"}
    }}});
    deliver(addr, &checkout_event, 200).await;
    assert!(store.list_for(42, None, None).await.unwrap().is_empty());
    assert_eq!(
        store
            .checkout_for("account", 42, &checkout.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        CheckoutState::Pending
    );

    checkout_event["id"] = json!("evt_checkout_success");
    checkout_event["type"] = json!("checkout.session.async_payment_succeeded");
    checkout_event["data"]["object"]["payment_status"] = json!("paid");
    checkout_event["data"]["object"]["customer"] = json!("cus_other");
    deliver(addr, &checkout_event, 400).await;
    assert!(stripe.received_requests().await.unwrap().is_empty());

    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(stripe_subscription("trialing", 1)))
        .expect(1)
        .mount(&stripe)
        .await;
    checkout_event["data"]["object"]["customer"] = json!("cus_fixture");
    deliver(addr, &checkout_event, 200).await;
    deliver(addr, &checkout_event, 200).await;
    let status = store
        .checkout_for("account", 42, &checkout.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, CheckoutState::Complete);
    assert_eq!(status.subscription_id.as_deref(), Some("sub_fixture"));

    checkout_event["id"] = json!("evt_checkout_late_failure");
    checkout_event["type"] = json!("checkout.session.async_payment_failed");
    deliver(addr, &checkout_event, 200).await;
    assert_eq!(
        store
            .checkout_for("account", 42, &checkout.id)
            .await
            .unwrap()
            .unwrap(),
        status
    );
    stripe.verify().await;
    stripe.reset().await;

    // A provider outage leaves the event retryable and the old snapshot intact.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&stripe)
        .await;
    deliver(addr, &created, 503).await;
    assert_eq!(
        store.list_for(42, Some("account"), None).await.unwrap()[0].stripe_status,
        SubscriptionStatus::Trialing
    );
    stripe.reset().await;
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 4)))
        .expect(1)
        .mount(&stripe)
        .await;
    deliver(addr, &created, 200).await;
    deliver(addr, &created, 200).await;
    let rows = store.list_for(42, Some("account"), None).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].quantity, 4);
    assert_eq!(rows[0].stripe_status, SubscriptionStatus::Active);
    assert!(store.list_for(700, None, None).await.unwrap().is_empty());
    assert_eq!(stripe.received_requests().await.unwrap().len(), 1);
    stripe.reset().await;
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(stripe_subscription("active", 4)))
        .expect(1)
        .mount(&stripe)
        .await;
    let mut changed = stripe_subscription("active", 4);
    changed["items"]["data"][0]["price"]["id"] = json!("price_upgrade");
    Mock::given(method("POST"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .and(body_string_contains("items[0][id]=si_fixture"))
        .and(body_string_contains("items[0][price]=price_upgrade"))
        .and(body_string_contains("proration_behavior=always_invoice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(changed))
        .expect(1)
        .mount(&stripe)
        .await;
    let mut owned = store
        .subscription_for_id("account", 42, "sub_fixture")
        .await
        .unwrap();
    owned
        .change_price_with(
            &store,
            &api,
            "price_upgrade",
            crate::StripeProration::InvoiceImmediately,
        )
        .await
        .unwrap();
    assert_eq!(owned.stripe_price.as_deref(), Some("price_upgrade"));
    stripe.verify().await;
    stripe.reset().await;
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(stripe_subscription("canceled", 2)))
        .expect(3)
        .mount(&stripe)
        .await;
    assert!(store
        .subscription_for_id("other-account", 42, "sub_fixture")
        .await
        .is_err());
    let mut subscription = store
        .subscription_for_id("account", 42, "sub_fixture")
        .await
        .unwrap();
    let mut scheduled = stripe_subscription("active", 2);
    scheduled["cancel_at_period_end"] = json!(true);
    scheduled["cancel_at"] = json!(OffsetDateTime::now_utc().unix_timestamp() + 3600);
    Mock::given(method("POST"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .and(body_string_contains("cancel_at_period_end=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(scheduled))
        .expect(1)
        .mount(&stripe)
        .await;
    subscription.cancel_with(&store, &api, false).await.unwrap();
    assert!(subscription.on_grace_period());

    Mock::given(method("DELETE"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(stripe_subscription("canceled", 2)))
        .expect(1)
        .mount(&stripe)
        .await;
    subscription.cancel_with(&store, &api, true).await.unwrap();
    assert!(!subscription.is_active());

    let cancelled = json!({"id":"evt_canceled","type":"customer.subscription.deleted","data":{"object":{
        "object":"subscription","id":"sub_fixture"
    }}});
    deliver(addr, &cancelled, 200).await;
    // Late payment events use the current provider state. They cannot restore
    // access to a canceled subscription, regardless of their API version.
    for (id, reference) in [
        ("evt_legacy", json!({"subscription":"sub_fixture"})),
        (
            "evt_current",
            json!({"parent":{"subscription_details":{"subscription":{"id":"sub_fixture"}}}}),
        ),
    ] {
        let mut object = reference;
        object["object"] = json!("invoice");
        object["id"] = json!("in_fixture");
        deliver(
            addr,
            &json!({"id":id,"type":"invoice.paid","data":{"object":object}}),
            200,
        )
        .await;
    }
    let rows = store.list_for(42, None, None).await.unwrap();
    assert_eq!(rows[0].stripe_status, SubscriptionStatus::Canceled);
    assert_eq!(rows[0].quantity, 2);
    assert!(!rows[0].is_active());
    deliver(addr,&json!({"id":"evt_bad","type":"customer.subscription.updated","data":{"object":{"object":"subscription","id":"invalid"}}}),400).await;
    stripe.verify().await;
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn sqlite_signed_webhook_refreshes_once_and_reconciles_out_of_order_delivery() {
    let database = Database::connect("sqlite::memory:").await.unwrap();
    exercise(database).await;
}

#[tokio::test]
#[ignore = "requires RF_CASHIER_TEST_POSTGRES_URL with a loopback PostgreSQL database"]
async fn postgres_signed_webhook_refreshes_once_and_reconciles_out_of_order_delivery() {
    let url = std::env::var("RF_CASHIER_TEST_POSTGRES_URL").unwrap();
    let host = url.split_once("://").unwrap().1.split('/').next().unwrap();
    assert!(host.rsplit('@').next().unwrap().starts_with("127.0.0.1:"));
    let admin = Database::connect(&url).await.unwrap();
    let schema = format!("rf_cashier_{}", uuid::Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(&url);
    options
        .set_schema_search_path(schema.clone())
        .sqlx_logging(false);
    let database = Database::connect(options).await.unwrap();
    exercise(database).await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
