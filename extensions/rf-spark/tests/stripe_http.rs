use std::time::Duration;

use rf_spark::{
    customer::{apply_coupon, create_customer, get_customer},
    invoice::get_upcoming,
    payment::{create_charge, PaymentStatus},
    InvoiceBuilder, SparkError,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use wiremock::{
    matchers::{body_string_contains, header, method, path},
    Mock, MockServer, ResponseTemplate,
};

fn client(server: &MockServer) -> stripe::Client {
    {
        rf_tls::install_default_provider().unwrap();
        stripe::ClientBuilder::new("sk_test_fixture")
    }
    .url(server.uri())
    .timeout(Duration::from_secs(5))
    .build()
    .unwrap()
}

fn stripe_error(status: u16, code: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "error": { "type": "invalid_request_error", "code": code, "message": "fixture error" }
    }))
}

#[tokio::test]
async fn creates_customer_and_handles_deleted_and_invalid_ids() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/customers"))
        .and(header("stripe-version", "2026-09-30.endive"))
        .and(header("authorization", "Bearer sk_test_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "customer", "id": "cus_fixture", "created": 1_700_000_000_i64,
            "livemode": false, "email": "test@example.com", "name": "Local Customer",
            "balance": -300, "currency": "usd"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/customers/cus_deleted"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "customer", "id": "cus_deleted", "deleted": true
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let created = create_customer(&client, "test@example.com", Some("Local Customer"))
        .await
        .unwrap();
    assert_eq!(created.id, "cus_fixture");
    assert_eq!(created.balance, -300);
    assert_eq!(created.created, 1_700_000_000);
    assert!(matches!(
        get_customer(&client, "cus_deleted").await,
        Err(SparkError::CustomerNotFound(id)) if id == "cus_deleted"
    ));
    assert!(matches!(
        get_customer(&client, "cus_fixture/other").await,
        Err(SparkError::InvalidRequest(_))
    ));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let mut form = requests[0].url.clone();
    form.set_query(Some(std::str::from_utf8(&requests[0].body).unwrap()));
    let fields = form
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(fields.get("email").unwrap(), "test@example.com");
    assert_eq!(fields.get("name").unwrap(), "Local Customer");
}

#[tokio::test]
async fn applies_customer_coupon_through_the_stripe_client() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/customers/cus_fixture"))
        .and(body_string_contains("coupon=YEAR-END"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "customer", "id": "cus_fixture", "created": 1_700_000_000_i64,
            "livemode": false
        })))
        .expect(1)
        .mount(&server)
        .await;

    apply_coupon(&client(&server), "cus_fixture", "YEAR-END")
        .await
        .unwrap();
}

#[tokio::test]
async fn invoice_preview_distinguishes_no_upcoming_invoice_from_api_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/invoices/create_preview"))
        .and(body_string_contains("customer=cus_no_upcoming"))
        .respond_with(stripe_error(404, "invoice_upcoming_none"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/invoices/create_preview"))
        .and(body_string_contains("customer=cus_fixture"))
        .respond_with(stripe_error(400, "parameter_invalid_string_blank"))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    assert!(get_upcoming(&client, "cus_no_upcoming")
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        get_upcoming(&client, "cus_fixture").await,
        Err(SparkError::StripeError(message)) if message == "HTTP 400"
    ));
}

fn draft_invoice(total: i64) -> Value {
    json!({
        "object": "invoice", "id": "in_fixture", "amount_due": total, "amount_overpaid": 0,
        "amount_paid": 0, "amount_remaining": total, "amount_shipping": 0, "attempt_count": 0,
        "attempted": false, "automatic_tax": { "enabled": false },
        "collection_method": "charge_automatically", "created": 1_700_000_000_i64,
        "currency": "usd", "default_tax_rates": [], "discounts": [], "issuer": { "type": "self" },
        "lines": { "object": "list", "url": "/v1/invoices/in_fixture/lines", "data": [], "has_more": false },
        "livemode": false, "payment_settings": {}, "period_end": 1_700_000_000_i64,
        "period_start": 1_700_000_000_i64, "post_payment_credit_notes_amount": 0,
        "pre_payment_credit_notes_amount": 0, "starting_balance": 0, "status": "draft",
        "status_transitions": {}, "subtotal": total, "total": total
    })
}

#[tokio::test]
async fn creates_draft_before_attaching_items_and_enabling_auto_advance() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/invoices"))
        .and(body_string_contains("customer=cus_fixture"))
        .and(body_string_contains("auto_advance=false"))
        .and(body_string_contains("automatic_tax[enabled]=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(draft_invoice(0)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/invoiceitems"))
        .and(body_string_contains("invoice=in_fixture"))
        .and(body_string_contains("amount=1500"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "invoiceitem", "amount": 1500, "currency": "usd", "customer": "cus_fixture",
            "date": 1_700_000_000_i64, "discountable": true, "id": "ii_fixture",
            "invoice": "in_fixture", "livemode": false,
            "period": { "start": 1_700_000_000_i64, "end": 1_700_000_000_i64 },
            "proration": false, "quantity": 1, "quantity_decimal": "1"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/invoiceitems"))
        .and(body_string_contains("invoice=in_fixture"))
        .and(body_string_contains("pricing[price]=price_fixture"))
        .and(body_string_contains("quantity=2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "invoiceitem", "amount": 200, "currency": "usd", "customer": "cus_fixture",
            "date": 1_700_000_000_i64, "discountable": true, "id": "ii_priced",
            "invoice": "in_fixture", "livemode": false,
            "period": { "start": 1_700_000_000_i64, "end": 1_700_000_000_i64 },
            "proration": false, "quantity": 2, "quantity_decimal": "2"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/invoices/in_fixture"))
        .and(body_string_contains("auto_advance=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(draft_invoice(1700)))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let invoice = InvoiceBuilder::new(&client, "cus_fixture")
        .automatic_tax(true)
        .add_custom_item(Decimal::new(1500, 2), "Test item")
        .unwrap()
        .add_item("price_fixture", 2)
        .create()
        .await
        .unwrap();
    assert_eq!(invoice.id, "in_fixture");
    assert_eq!(invoice.total, Decimal::new(1700, 2));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/v1/invoices",
            "/v1/invoiceitems",
            "/v1/invoiceitems",
            "/v1/invoices/in_fixture"
        ]
    );
}

#[tokio::test]
async fn charges_with_minor_units_and_maps_payment_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/payment_intents"))
        .and(body_string_contains("customer=cus_fixture"))
        .and(body_string_contains("amount=1234"))
        .and(body_string_contains("currency=usd"))
        .and(body_string_contains("confirm=true"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "payment_intent", "id": "pi_fixture", "amount": 1234, "amount_capturable": 0,
            "amount_received": 1234, "capture_method": "automatic", "confirmation_method": "automatic",
            "created": 1_700_000_000_i64, "currency": "usd", "livemode": false,
            "metadata": {}, "payment_method_types": ["card"], "status": "succeeded"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let charge = create_charge(
        &client,
        "cus_fixture",
        Decimal::new(1234, 2),
        "usd",
        "Fixture",
    )
    .await
    .unwrap();
    assert_eq!(charge.id, "pi_fixture");
    assert_eq!(charge.status, PaymentStatus::Succeeded);
    assert!(matches!(
        create_charge(
            &client,
            "cus_fixture",
            Decimal::ONE,
            "not-a-currency",
            "Fixture"
        )
        .await,
        Err(SparkError::InvalidRequest(_))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
