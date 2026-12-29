use super::*;
use serde_json::{json, Value};
use wiremock::{
    matchers::{body_string_contains, method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

pub(super) fn spark(provider: &MockServer) -> Spark {
    rf_tls::install_default_provider().unwrap();
    let secret = "sk_test_fixture";
    let base = provider.uri();
    let sdk = stripe::ClientBuilder::new(secret)
        .url(&base)
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    Spark::with_sdk(
        SparkConfig {
            stripe_key: secret.into(),
            ..SparkConfig::default()
        },
        sdk,
        &base,
    )
}

pub(super) fn subscription(customer: &str, cancel_at: Option<i64>) -> Value {
    json!({
        "object":"subscription","id":"sub_fixture","customer":customer,
        "automatic_tax":{"enabled":false},"billing_cycle_anchor":1700000000,
        "billing_mode":{"type":"classic"},"billing_schedules":[],
        "cancel_at_period_end":cancel_at.is_some(),"cancel_at":cancel_at,
        "collection_method":"charge_automatically","created":1700000000,"currency":"usd",
        "discounts":[],"invoice_settings":{"issuer":{"type":"self"}},
        "items":{"object":"list","url":"/v1/subscription_items","data":[],"has_more":false},
        "livemode":false,"metadata":{"name":"primary"},"start_date":1700000000,"status":"active"
    })
}

async fn subscription_fixture(provider: &MockServer, subscription: Value) {
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions"))
        .and(query_param("customer", "cus_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"list","url":"/v1/subscriptions","has_more":false,"data":[subscription]
        })))
        .expect(1)
        .mount(provider)
        .await;
}

#[tokio::test]
async fn scheduled_cancellation_and_resume_use_the_customer_subscription() {
    let provider = MockServer::start().await;
    let deadline = jiff::Timestamp::now().as_second() + 3600;
    subscription_fixture(&provider, subscription("cus_fixture", None)).await;
    Mock::given(method("POST"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .and(body_string_contains("cancel_at_period_end=true"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(subscription("cus_fixture", Some(deadline))),
        )
        .expect(1)
        .mount(&provider)
        .await;
    let spark = spark(&provider);
    let customer = spark.customer("local-user", "cus_fixture");
    customer.cancel_subscription("primary").await.unwrap();

    provider.reset().await;
    subscription_fixture(&provider, subscription("cus_fixture", Some(deadline))).await;
    Mock::given(method("POST"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .and(body_string_contains("cancel_at_period_end=false"))
        .respond_with(ResponseTemplate::new(200).set_body_json(subscription("cus_fixture", None)))
        .expect(1)
        .mount(&provider)
        .await;
    customer.resume_subscription("primary").await.unwrap();
}

#[tokio::test]
async fn resume_does_not_mutate_foreign_or_expired_subscriptions() {
    for record in [
        subscription("cus_other", None),
        subscription("cus_fixture", Some(1700000000)),
    ] {
        let provider = MockServer::start().await;
        subscription_fixture(&provider, record).await;
        let spark = spark(&provider);
        assert!(spark
            .customer("local-user", "cus_fixture")
            .resume_subscription("primary")
            .await
            .is_err());
        assert_eq!(provider.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn portal_redirect_requires_customer_binding_and_https() {
    for (owner, url, valid) in [
        ("cus_fixture", "https://billing.example.test/portal", true),
        ("cus_other", "https://billing.example.test/portal", false),
        ("cus_fixture", "http://billing.example.test/portal", false),
    ] {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/billing_portal/sessions"))
            .and(body_string_contains("customer=cus_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"billing_portal.session","id":"bps_fixture","configuration":"bpc_fixture",
                "created":1700000000,"customer":owner,"livemode":false,"url":url
            })))
            .expect(1)
            .mount(&provider)
            .await;
        let spark = spark(&provider);
        let customer = spark.customer("local-user", "cus_fixture");
        assert!(customer
            .billing_portal_url("http://app.example.test")
            .await
            .is_err());
        let opened = customer
            .billing_portal_url("https://app.example.test")
            .await;
        assert_eq!(opened.as_deref().ok(), valid.then_some(url));
        assert_eq!(provider.received_requests().await.unwrap().len(), 1);
    }
}

pub(super) fn draft_invoice(total: i64) -> Value {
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
async fn invoice_pdf_is_available_only_to_the_owner_over_https() {
    for (owner, url, valid) in [
        (
            "cus_fixture",
            "https://billing.example.test/invoice.pdf",
            true,
        ),
        (
            "cus_other",
            "https://billing.example.test/invoice.pdf",
            false,
        ),
        (
            "cus_fixture",
            "http://billing.example.test/invoice.pdf",
            false,
        ),
    ] {
        let provider = MockServer::start().await;
        let mut invoice = draft_invoice(1500);
        invoice["customer"] = owner.into();
        invoice["invoice_pdf"] = url.into();
        Mock::given(method("GET"))
            .and(path("/v1/invoices/in_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(invoice))
            .expect(1)
            .mount(&provider)
            .await;
        let spark = spark(&provider);
        let pdf = spark
            .customer("local-user", "cus_fixture")
            .download_invoice("in_fixture")
            .await;
        assert_eq!(pdf.as_deref().ok(), valid.then_some(url));
    }
}

#[tokio::test]
async fn foreign_payment_method_is_never_detached() {
    let provider = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/payment_methods/pm_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"payment_method","id":"pm_fixture","customer":"cus_other","created":1700000000,
            "livemode":false,"type":"card","billing_details":{}
        })))
        .expect(1)
        .mount(&provider)
        .await;
    let spark = spark(&provider);
    let result = spark
        .customer("local-user", "cus_fixture")
        .delete_payment_method("pm_fixture")
        .await;
    assert!(matches!(result, Err(SparkError::InvalidRequest(_))));
    assert_eq!(provider.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn refund_checks_payment_owner_before_sending_the_amount() {
    for (owner, status, allowed) in [
        ("cus_fixture", "succeeded", true),
        ("cus_fixture", "failed", true),
        ("cus_other", "succeeded", false),
    ] {
        let provider = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/payment_intents/pi_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"payment_intent","id":"pi_fixture","customer":owner,"amount":1234,
                "amount_capturable":0,"amount_received":1234,"capture_method":"automatic",
                "confirmation_method":"automatic","created":1700000000,"currency":"usd",
                "livemode":false,"metadata":{},"payment_method_types":["card"],"status":"succeeded"
            })))
            .expect(1)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/refunds"))
            .and(body_string_contains("payment_intent=pi_fixture"))
            .and(body_string_contains("amount=234"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object":"refund","id":"re_fixture","amount":234,"created":1700000000,
                "currency":"usd","metadata":{},"payment_intent":"pi_fixture","status":status
            })))
            .expect(u64::from(allowed))
            .mount(&provider)
            .await;
        let spark = spark(&provider);
        let result = spark
            .customer("local-user", "cus_fixture")
            .refund("pi_fixture", Some(Decimal::new(234, 2)))
            .await;
        match (allowed, status) {
            (true, "succeeded") => result.unwrap(),
            (true, _) => assert!(matches!(result, Err(SparkError::StripeError(_)))),
            (false, _) => assert!(matches!(result, Err(SparkError::InvalidRequest(_)))),
        }
        assert_eq!(
            provider.received_requests().await.unwrap().len(),
            1 + usize::from(allowed)
        );
    }
}
