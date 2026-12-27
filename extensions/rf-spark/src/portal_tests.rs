use super::*;
use crate::billing_tests::{draft_invoice, spark, subscription};
use axum::extract::{Path, Request};
use axum::middleware::Next;
use rf_web::{session_scope, SessionFacade};
use sea_orm::{ConnectionTrait, Database};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{net::TcpListener, task::JoinHandle};
use wiremock::{
    matchers::{body_string_contains, method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

const PADDLE_CUSTOMER: &str = "ctm_00000000000000000000000001";
const PADDLE_SUBSCRIPTION: &str = "sub_00000000000000000000000001";
const PADDLE_INVOICE: &str = "txn_00000000000000000000000001";
const OTHER_PADDLE_INVOICE: &str = "txn_00000000000000000000000002";

struct Site {
    origin: String,
    client: reqwest::Client,
    task: JoinHandle<()>,
}

impl Drop for Site {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn login(Path(provider): Path<String>) -> Redirect {
    SessionFacade::put("billing-fixture", Value::String(provider));
    Redirect::to("/billing")
}

async fn account(mut request: Request, next: Next) -> Response {
    let customer = match SessionFacade::get("billing-fixture")
        .as_ref()
        .and_then(Value::as_str)
    {
        Some("stripe") => PortalCustomer::Stripe("cus_fixture".to_owned()),
        Some("paddle") => PortalCustomer::Paddle(PADDLE_CUSTOMER.to_owned()),
        _ => return next.run(request).await,
    };
    request.extensions_mut().insert(PortalAccount {
        id: 1,
        model: "team",
        customer,
    });
    next.run(request).await
}

impl Site {
    async fn new(portal: BillingPortal) -> Self {
        let app = Router::new()
            .nest("/billing", portal.router())
            .route("/login/{provider}", get(login))
            .layer(middleware::from_fn(account))
            .layer(middleware::from_fn(session_scope));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            origin,
            client,
            task,
        }
    }

    async fn session(&self, provider: &str) -> String {
        let response = self
            .client
            .get(format!("{}/login/{provider}", self.origin))
            .send()
            .await
            .unwrap();
        response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    async fn get(&self, session: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/billing", self.origin))
            .header("cookie", session)
            .send()
            .await
            .unwrap()
    }

    async fn post(&self, session: &str, token: &str, action: &str, id: &str) -> reqwest::Response {
        self.client
            .post(format!("{}/billing", self.origin))
            .header("cookie", session)
            .form(&[("_token", token), ("action", action), ("id", id)])
            .send()
            .await
            .unwrap()
    }

    async fn browser(&self, provider: &str) {
        let Some(chrome) = std::env::var_os("RF_SPARK_FIXTURE_CHROME") else {
            return;
        };
        let origin = self.origin.clone();
        let provider = provider.to_owned();
        let output = tokio::task::spawn_blocking(move || {
            let profile =
                std::env::temp_dir().join(format!("rf-spark-chrome-{}", uuid::Uuid::new_v4()));
            let output = std::process::Command::new(chrome)
                .args([
                    "--headless",
                    "--disable-background-networking",
                    "--disable-component-update",
                    "--disable-sync",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--no-proxy-server",
                    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1",
                    "--timeout=10000",
                    "--dump-dom",
                ])
                .arg(format!("--user-data-dir={}", profile.display()))
                .arg(format!("{origin}/login/{provider}"))
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(profile);
            output
        })
        .await
        .unwrap();
        assert!(output.status.success(), "Chrome failed to render fixture");
        let dom = String::from_utf8(output.stdout).unwrap();
        assert!(
            dom.contains("<h1>Billing</h1>"),
            "{dom}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            dom.contains("Cancel at period end"),
            "{dom}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            dom.contains("Download invoice"),
            "{dom}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn csrf(html: &str) -> &str {
    html.split_once("name=\"_token\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
}

#[tokio::test]
async fn stripe_dashboard_renders_and_checks_ownership_and_session_csrf() {
    let provider = MockServer::start().await;
    let mut owned_subscription = subscription("cus_fixture", None);
    owned_subscription["metadata"]["name"] = "<script>untrusted</script>".into();
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions"))
        .and(query_param("customer", "cus_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"list","data":[owned_subscription],"has_more":false,"url":"/v1/subscriptions"
        })))
        .mount(&provider)
        .await;
    let mut invoice = draft_invoice(2500);
    invoice["customer"] = "cus_fixture".into();
    invoice["invoice_pdf"] = "https://billing.example.test/invoice.pdf".into();
    let mut foreign = invoice.clone();
    foreign["customer"] = "cus_other".into();
    foreign["id"] = "in_foreign".into();
    Mock::given(method("GET"))
        .and(path("/v1/invoices"))
        .and(query_param("customer", "cus_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"list","data":[invoice,foreign],"has_more":false,"url":"/v1/invoices"
        })))
        .mount(&provider)
        .await;
    for (path_, invoice) in [
        ("/v1/invoices/in_fixture", invoice),
        ("/v1/invoices/in_foreign", foreign),
    ] {
        Mock::given(method("GET"))
            .and(path(path_))
            .respond_with(ResponseTemplate::new(200).set_body_json(invoice))
            .expect(1)
            .mount(&provider)
            .await;
    }
    let mut foreign_subscription = subscription("cus_other", None);
    foreign_subscription["id"] = "sub_foreign".into();
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_foreign"))
        .respond_with(ResponseTemplate::new(200).set_body_json(foreign_subscription))
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(owned_subscription))
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/subscriptions/sub_fixture"))
        .and(body_string_contains("cancel_at_period_end=true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(subscription("cus_fixture", Some(2_000_000_000))),
        )
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST")).and(path("/v1/billing_portal/sessions"))
        .and(body_string_contains("customer=cus_fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object":"billing_portal.session","id":"bps_fixture","configuration":"bpc_fixture",
            "created":1700000000,"customer":"cus_fixture","livemode":false,"url":"https://billing.example.test/portal"
        }))).expect(1).mount(&provider).await;

    let portal = BillingPortal::new()
        .with_stripe(
            Arc::new(spark(&provider)),
            "https://app.example.test/billing",
        )
        .unwrap();
    let site = Site::new(portal).await;
    assert_eq!(site.get("").await.status(), StatusCode::UNAUTHORIZED);
    let session = site.session("stripe").await;
    let other_session = site.session("stripe").await;
    let response = site.get(&session).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = response.text().await.unwrap();
    assert!(html.contains("&lt;script&gt;untrusted&lt;/script&gt;"));
    assert!(!html.contains("<script>"));
    assert!(!html.contains("in_foreign"));
    let token = csrf(&html);
    assert_eq!(
        site.post(&other_session, token, "cancel", "sub_fixture")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        site.post(&session, token, "cancel", "sub_foreign")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        site.post(&session, token, "invoice", "in_foreign")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        site.post(&session, token, "cancel", "sub_fixture")
            .await
            .headers()["location"],
        "/billing"
    );
    assert_eq!(
        site.post(&session, token, "invoice", "in_fixture")
            .await
            .headers()["location"],
        "https://billing.example.test/invoice.pdf"
    );
    assert_eq!(
        site.post(&session, token, "portal", "").await.headers()["location"],
        "https://billing.example.test/portal"
    );
    site.browser("stripe").await;
}

#[tokio::test]
async fn paddle_dashboard_renders_owned_database_projection_and_routes_actions() {
    let provider = MockServer::start().await;
    let database = Database::connect("sqlite::memory:").await.unwrap();
    let billing = PaddleBilling::new(database.clone(), "merchant").unwrap();
    billing.create_tables().await.unwrap();
    billing
        .link_customer(PADDLE_CUSTOMER, "team", 1)
        .await
        .unwrap();
    let other_customer = "ctm_00000000000000000000000002";
    billing
        .link_customer(other_customer, "team", 2)
        .await
        .unwrap();
    billing
        .link_subscription(PADDLE_SUBSCRIPTION, PADDLE_CUSTOMER)
        .await
        .unwrap();
    database
        .execute_unprepared("UPDATE cashier_paddle_subscriptions SET status = 'active'")
        .await
        .unwrap();
    database.execute_unprepared(&format!(
        "INSERT INTO cashier_paddle_transactions (merchant, transaction_id, customer_id, currency, grand_total_minor, occurred_at_ns)
         VALUES ('merchant', '{PADDLE_INVOICE}', '{PADDLE_CUSTOMER}', 'USD', 2500, 1700000000000000000),
                ('merchant', '{OTHER_PADDLE_INVOICE}', '{other_customer}', 'USD', 4200, 1700000000000000000)"
    )).await.unwrap();
    Mock::given(method("POST")).and(path(format!("/customers/{PADDLE_CUSTOMER}/portal-sessions")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"customer_id":PADDLE_CUSTOMER,"urls":{"general":{"overview":"https://billing.example.test/paddle"}}}
        }))).expect(1).mount(&provider).await;
    Mock::given(method("GET"))
        .and(path(format!("/transactions/{PADDLE_INVOICE}/invoice")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"url":"https://billing.example.test/paddle.pdf"}
        })))
        .expect(1)
        .mount(&provider)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/subscriptions/{PADDLE_SUBSCRIPTION}/cancel")))
        .and(body_string_contains("next_billing_period"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"id":PADDLE_SUBSCRIPTION,"customer_id":PADDLE_CUSTOMER}
        })))
        .expect(1)
        .mount(&provider)
        .await;
    let api = PaddleApi::with_endpoint(&provider.uri(), "fixture_api_key").unwrap();
    let site = Site::new(BillingPortal::new().with_paddle(billing, api)).await;
    let session = site.session("paddle").await;
    let html = site.get(&session).await.text().await.unwrap();
    assert!(html.contains("Cancel at period end"), "{html}");
    assert!(html.contains("Download invoice"));
    assert!(!html.contains(OTHER_PADDLE_INVOICE));
    let token = csrf(&html);
    assert_eq!(
        site.post(&session, "", "cancel", PADDLE_SUBSCRIPTION)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let foreign = site
        .post(&session, token, "invoice", OTHER_PADDLE_INVOICE)
        .await;
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        site.post(&session, token, "portal", "").await.headers()["location"],
        "https://billing.example.test/paddle"
    );
    assert_eq!(
        site.post(&session, token, "invoice", PADDLE_INVOICE)
            .await
            .headers()["location"],
        "https://billing.example.test/paddle.pdf"
    );
    assert_eq!(
        site.post(&session, token, "cancel", PADDLE_SUBSCRIPTION)
            .await
            .headers()["location"],
        "/billing"
    );
    let after_cancel = site.get(&session).await.text().await.unwrap();
    assert!(after_cancel.contains("Your change was sent to the billing provider."));
    site.browser("paddle").await;

    database.execute_unprepared(
        "UPDATE cashier_paddle_subscriptions SET scheduled_cancellation_at = '2099-01-01T00:00:00Z'"
    ).await.unwrap();
    Mock::given(method("PATCH"))
        .and(path(format!("/subscriptions/{PADDLE_SUBSCRIPTION}")))
        .and(body_string_contains(r#""scheduled_change":null"#))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"id":PADDLE_SUBSCRIPTION,"customer_id":PADDLE_CUSTOMER,"scheduled_change":null}
        })))
        .expect(1)
        .mount(&provider)
        .await;
    let grace = site.get(&session).await.text().await.unwrap();
    assert!(grace.contains("Keep subscription"), "{grace}");
    assert_eq!(
        site.post(&session, csrf(&grace), "resume", PADDLE_SUBSCRIPTION)
            .await
            .headers()["location"],
        "/billing"
    );
    assert_eq!(provider.received_requests().await.unwrap().len(), 4);
}
