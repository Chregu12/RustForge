//! Stripe SDK client with the one versioned customer operation still used by Spark.

use crate::{SparkError, SparkResult};

pub(crate) const STRIPE_BASE: &str = "https://api.stripe.com/";

/// Pass this to `customer::apply_coupon`. Other operations accept the inner
/// SDK client through deref coercion.
#[derive(Clone)]
pub struct StripeClient {
    inner: stripe::Client,
    secret: String,
    base: String,
}

impl std::ops::Deref for StripeClient {
    type Target = stripe::Client;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl StripeClient {
    /// Use the same secret for the SDK and customer-level coupons.
    pub fn new(secret: impl Into<String>) -> Self {
        let secret = secret.into();
        rf_tls::install_default_provider().expect("Stripe transport initialization failed");
        Self::from_sdk(stripe::Client::new(&secret), secret, STRIPE_BASE)
    }

    pub(crate) fn from_sdk(inner: stripe::Client, secret: String, base: &str) -> Self {
        Self {
            inner,
            secret,
            base: format!("{}/", base.trim_end_matches('/')),
        }
    }

    /// Access the underlying SDK client for generic request builders.
    pub fn sdk(&self) -> &stripe::Client {
        &self.inner
    }

    // The generated UpdateCustomer no longer exposes the coupon field.
    // https://docs.stripe.com/api/customers/update?api-version=2024-06-20
    pub async fn apply_coupon(&self, customer: &str, coupon: &str) -> SparkResult<()> {
        let id = crate::validate_stripe_id(customer, &["cus_"])?;
        if coupon.trim().is_empty() {
            return Err(SparkError::InvalidRequest(
                "Invalid customer or coupon".into(),
            ));
        }
        let endpoint = reqwest::Url::parse(&format!("{}v1/customers/{id}", self.base))
            .map_err(|_| SparkError::ConfigError("Invalid Stripe billing endpoint".into()))?;
        let client = rf_tls::http_client_builder_for(&endpoint)
            .map_err(|_| SparkError::ConfigError("Cannot initialize coupon TLS".into()))?
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|_| SparkError::StripeError("Cannot initialize coupon client".into()))?;
        let response = client
            .post(endpoint)
            .bearer_auth(&self.secret)
            .header("Stripe-Version", "2024-06-20")
            .form(&[("coupon", coupon)])
            .send()
            .await
            .map_err(|_| SparkError::StripeError("Customer coupon request failed".into()))?;
        if !response.status().is_success() {
            return Err(SparkError::StripeError(format!(
                "Customer coupon rejected (HTTP {})",
                response.status().as_u16()
            )));
        }
        #[derive(serde::Deserialize)]
        struct Applied {
            id: String,
            discount: Discount,
        }
        #[derive(serde::Deserialize)]
        struct Discount {
            coupon: Coupon,
        }
        #[derive(serde::Deserialize)]
        struct Coupon {
            id: String,
        }
        let result: Applied = response.json().await.map_err(|_| {
            SparkError::StripeError("Stripe did not confirm the customer coupon".into())
        })?;
        if result.id != customer || result.discount.coupon.id != coupon {
            return Err(SparkError::StripeError(
                "Unexpected customer coupon response".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Spark, SparkConfig, SubscriptionStatus};
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Form, Json, Router,
    };
    use serde_json::json;
    use std::collections::HashMap;

    type Fields = Form<HashMap<String, String>>;

    async fn mock_spark(routes: Router) -> Spark {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let secret = "sk_test_local_fixture";
        rf_tls::install_default_provider().unwrap();
        let sdk = stripe::ClientBuilder::new(secret)
            .url(&base)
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

    #[tokio::test]
    async fn customer_coupon_is_versioned_and_checked_for_success() {
        let routes = Router::new().route(
            "/v1/customers/cus_test",
            post(|headers: HeaderMap, Form(fields): Fields| async move {
                assert_eq!(headers["stripe-version"], "2024-06-20");
                assert_eq!(headers["authorization"], "Bearer sk_test_local_fixture");
                assert_eq!(fields.len(), 1);
                match fields["coupon"].as_str() {
                    "offer+one & two" => Json(
                        json!({"id":"cus_test","discount":{"coupon":{"id":"offer+one & two"}}}),
                    ),
                    "wrong" => Json(json!({"id":"cus_other","discount":{"coupon":{"id":"wrong"}}})),
                    _ => Json(json!({"id":"cus_test","discount":null})),
                }
            }),
        );
        let spark = mock_spark(routes).await;
        let customer = spark.customer("1", "cus_test");
        customer.apply_coupon("offer+one & two").await.unwrap();
        assert!(customer.apply_coupon("wrong").await.is_err());
        assert!(customer.apply_coupon("unconfirmed").await.is_err());
        assert!(customer.apply_coupon("").await.is_err());
        assert!(spark
            .customer("1", "cus_missing")
            .apply_coupon("offer")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn customer_and_subscription_use_current_sdk_requests() {
        let routes = Router::new()
            .route("/v1/customers", post(|headers: HeaderMap, Form(fields): Fields| async move {
                assert_ne!(headers["stripe-version"], "2024-06-20");
                assert_eq!(fields["email"], "a@example.org");
                assert_eq!(fields["name"], "Ada");
                Json(json!({"object":"customer","id":"cus_test","created":123, "livemode":false,
                            "email":"a@example.org","name":"Ada","balance":100}))
            }))
            .route("/v1/customers/cus_deleted",get(|| async {
                Json(json!({"object":"customer","id":"cus_deleted","deleted":true}))
            }))
            .route("/v1/subscriptions", post(|Form(fields): Fields| async move {
                assert_eq!(fields["customer"], "cus_test");
                assert_eq!(fields["items[0][price]"], "price_test");
                assert_eq!(fields["items[0][quantity]"], "2");
                assert_eq!(fields["discounts[0][coupon]"], "discount1");
                assert_eq!(fields["metadata[name]"], "monthly");
                assert_eq!(fields["metadata[org]"], "RF");
                assert_eq!(fields["trial_period_days"], "7");
                Json(json!({
                    "object":"subscription","id":"sub_test","customer":"cus_test",
                    "automatic_tax":{"enabled":false},"billing_cycle_anchor":123,
                    "billing_mode":{"type":"classic"},"billing_schedules":[],
                    "cancel_at_period_end":false, "collection_method":"charge_automatically",
                    "created":123, "currency":"usd", "discounts":[], "livemode":false,
                    "invoice_settings":{"issuer":{"type":"self"}}, "metadata":{"name":"monthly"},
                    "items":{"object":"list","data":[],"has_more":false,"url":"/v1/subscription_items"},
                    "start_date":123, "status":"trialing", "trial_end":604923
                }))
            }));
        let spark = mock_spark(routes).await;
        let customer = spark
            .user("1")
            .create_or_get_customer("a@example.org", Some("Ada"))
            .await
            .unwrap();
        assert_eq!(customer.balance, 100);
        assert!(matches!(
            crate::customer::get_customer(spark.stripe(), "cus_deleted").await,
            Err(SparkError::CustomerNotFound(_))
        ));
        let sub = spark
            .customer("1", &customer.id)
            .new_subscription("monthly", "price_test")
            .quantity(2)
            .with_coupon("discount1")
            .with_metadata("org", "RF")
            .with_trial_days(7)
            .create()
            .await
            .unwrap();
        assert_eq!(sub.stripe_status, SubscriptionStatus::Trialing);
        assert_eq!(sub.trial_ends_at.unwrap().as_second(), 604923);
    }

    #[tokio::test]
    async fn subscription_lists_report_invalid_required_and_optional_dates() {
        let routes = Router::new().route(
            "/v1/subscriptions",
            get(|axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| async move {
                let mut subscription = json!({
                    "object": "subscription", "id": "sub_test", "customer": "cus_test",
                    "automatic_tax": {"enabled": false}, "billing_cycle_anchor": 123,
                    "billing_mode": {"type": "classic"}, "billing_schedules": [],
                    "cancel_at_period_end": false, "collection_method": "charge_automatically",
                    "created": 123, "currency": "usd", "discounts": [], "livemode": false,
                    "invoice_settings": {"issuer": {"type": "self"}}, "metadata": {},
                    "items": {"object": "list", "data": [], "has_more": false, "url": "/v1/subscription_items"},
                    "start_date": 123, "status": "trialing"
                });
                // Provider responses can include an unrelated account. Its
                // timestamp must never affect or appear in this account's result.
                let mut unrelated = subscription.clone();
                unrelated["customer"] = json!("cus_other");
                unrelated["created"] = json!(i64::MAX);
                subscription["customer"] = json!(query["customer"]);
                match query["customer"].as_str() {
                    "cus_created" => subscription["created"] = json!(i64::MAX),
                    "cus_trial" => subscription["trial_end"] = json!(i64::MAX),
                    "cus_ended" => subscription["ended_at"] = json!(i64::MIN),
                    _ => {}
                }
                Json(json!({
                    "object": "list", "data": [unrelated, subscription], "has_more": false,
                    "url": "/v1/subscriptions"
                }))
            }),
        );
        let spark = mock_spark(routes).await;
        let found = crate::subscription::list_subscriptions(spark.stripe(), "cus_valid")
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].created_at.as_second(), 123);
        assert!(found[0].trial_ends_at.is_none());
        assert!(found[0].ends_at.is_none());

        for (customer_id, field) in [
            ("cus_created", "subscription creation"),
            ("cus_trial", "subscription trial end"),
            ("cus_ended", "subscription end"),
        ] {
            let error = crate::subscription::list_subscriptions(spark.stripe(), customer_id)
                .await
                .unwrap_err();
            assert!(matches!(error, SparkError::StripeError(message) if message.contains(field)));
        }
    }

    #[tokio::test]
    async fn charges_and_invoice_previews_use_typed_requests() {
        let routes = Router::new()
            .route("/v1/payment_intents",post(|Form(fields): Fields| async move {
                assert_eq!(fields["customer"], "cus_test");
                assert_eq!(fields["amount"], "1250");
                assert_eq!(fields["currency"], "usd");
                assert_eq!(fields["confirm"], "true");
                Json(json!({"id":"pi_test","object":"payment_intent", "amount":1250,
                    "amount_capturable":0,"amount_received":1250,"capture_method":"automatic",
                    "confirmation_method":"automatic","created":123,"currency":"usd","livemode":false,
                    "metadata":{},"payment_method_types":["card"],"status":"succeeded"}))
            }))
            .route("/v1/invoices/create_preview",post(|Form(fields): Fields| async move {
                let code = if fields["customer"]=="cus_test" { "invoice_upcoming_none" } else { "invalid_currency" };
                (StatusCode::BAD_REQUEST,Json(json!({"error":{"type":"invalid_request_error","code":code,"message":"test fixture"}})))
            }));
        let spark = mock_spark(routes).await;
        let customer = spark.customer("1", "cus_test");
        let payment = customer
            .charge(rust_decimal::Decimal::new(1250, 2), "Deposit")
            .await
            .unwrap();
        assert_eq!(payment.status, crate::payment::PaymentStatus::Succeeded);
        assert!(customer.upcoming_invoice().await.unwrap().is_none());
        assert!(spark
            .customer("1", "cus_other")
            .upcoming_invoice()
            .await
            .is_err());
    }
}
