use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use stripe::{IdempotencyKey, RequestStrategy, StripeRequest};
use stripe_core::refund::CreateRefund;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Refund {
    pub id: String,
    pub amount: i64,
    pub currency: String,
    pub status: Option<String>,
}

pub(crate) async fn refund_for(
    client: &stripe::Client,
    customer: &str,
    payment_intent: &str,
    amount: Option<i64>,
    operation_id: &str,
) -> CashierResult<Refund> {
    let customer = validate_stripe_id(customer, &["cus_"])?;
    let payment_intent = validate_stripe_id(payment_intent, &["pi_"])?;
    if amount.is_some_and(|amount| amount <= 0)
        || operation_id.trim().is_empty()
        || operation_id.len() > 255
    {
        return Err(CashierError::Other(
            "Invalid refund amount or operation ID".into(),
        ));
    }
    crate::payment::payment_for(client, customer, payment_intent).await?;
    let fingerprint = serde_json::to_vec(&(customer, payment_intent, operation_id))
        .map_err(|error| CashierError::Other(error.to_string()))?;
    let key = IdempotencyKey::new(format!(
        "rf-refund-{}",
        hex::encode(Sha256::digest(fingerprint))
    ))
    .map_err(|error| CashierError::Other(error.to_string()))?;
    let mut request = CreateRefund::new().payment_intent(payment_intent);
    if let Some(amount) = amount {
        request = request.amount(amount);
    }
    let refund = request
        .customize()
        .request_strategy(RequestStrategy::Idempotent(key))
        .send(client)
        .await?;
    Ok(Refund {
        id: refund.id.to_string(),
        amount: refund.amount,
        currency: refund.currency.to_string(),
        status: refund.status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{body_string_contains, header_regex, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn stripe_refund_requires_payment_ownership_and_sends_an_idempotency_key() {
        let provider = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/payment_intents/pi_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"pi_fixture","object":"payment_intent","amount":500,
                "amount_capturable":0,"amount_received":500,"capture_method":"automatic",
                "confirmation_method":"automatic","created":1700000000,"currency":"usd",
                "customer":"cus_owner","livemode":false,"metadata":{},
                "payment_method_types":["card"],"status":"succeeded"
            })))
            .expect(2)
            .mount(&provider)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/refunds"))
            .and(body_string_contains("payment_intent=pi_fixture"))
            .and(body_string_contains("amount=200"))
            .and(header_regex("idempotency-key", "^rf-refund-[a-f0-9]{64}$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"re_fixture","object":"refund","amount":200,
                "created":1700000000,"currency":"usd","status":"succeeded"
            })))
            .expect(1)
            .mount(&provider)
            .await;
        let client = crate::test_fixtures::client(&provider);
        assert!(refund_for(
            &client,
            "cus_other",
            "pi_fixture",
            Some(200),
            "refund-fixture"
        )
        .await
        .is_err());
        let refund = refund_for(
            &client,
            "cus_owner",
            "pi_fixture",
            Some(200),
            "refund-fixture",
        )
        .await
        .unwrap();
        assert_eq!(refund.id, "re_fixture");
        assert_eq!(refund.amount, 200);
        provider.verify().await;
    }
}
