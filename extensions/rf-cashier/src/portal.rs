//! Stripe Billing Portal

use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use serde::{Deserialize, Serialize};
use stripe_billing::billing_portal_session::CreateBillingPortalSession;

/// Billing portal session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalSession {
    pub id: String,
    pub url: String,
}

impl PortalSession {
    /// Create a billing portal session
    pub async fn create(customer_id: &str, return_url: &str) -> CashierResult<Self> {
        Self::create_with_client(
            &crate::config::get_config().try_stripe_client()?,
            customer_id,
            return_url,
        )
        .await
    }

    async fn create_with_client(
        client: &stripe::Client,
        customer_id: &str,
        return_url: &str,
    ) -> CashierResult<Self> {
        if !valid_url(return_url) {
            return Err(CashierError::Other(
                "Invalid billing portal return URL".into(),
            ));
        }
        validate_stripe_id(customer_id, &["cus_"])?;
        let session = CreateBillingPortalSession::new()
            .customer(customer_id)
            .return_url(return_url)
            .send(client)
            .await?;

        if session.customer != customer_id || !valid_url(&session.url) {
            return Err(CashierError::StripeError(
                "Invalid hosted portal URL".into(),
            ));
        }
        Ok(Self {
            id: session.id.to_string(),
            url: session.url,
        })
    }
}

fn valid_url(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{body_string_contains, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn stripe_portal_links_the_requested_customer_and_return_url() {
        let provider = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/billing_portal/sessions"))
            .and(body_string_contains("customer=cus_fixture"))
            .and(body_string_contains("return_url="))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"bps_fixture","object":"billing_portal.session","configuration":"bpc_fixture",
                "created":1700000000,"customer":"cus_fixture","livemode":false,
                "url":"https://billing.example.test/portal"
            })))
            .expect(1)
            .mount(&provider)
            .await;
        let client = crate::test_fixtures::client(&provider);
        assert!(
            PortalSession::create_with_client(&client, "cus_fixture", "http://example.test")
                .await
                .is_err()
        );
        let portal = PortalSession::create_with_client(
            &client,
            "cus_fixture",
            "https://app.example.test/account",
        )
        .await
        .unwrap();
        assert_eq!(portal.url, "https://billing.example.test/portal");
        provider.verify().await;
    }
}
