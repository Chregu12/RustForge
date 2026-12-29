use std::collections::HashMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use stripe_billing::billing_meter::RetrieveBillingMeter;
use stripe_billing::billing_meter_event::CreateBillingMeterEvent;
use stripe_billing::billing_meter_event_summary::ListIdBillingMeterEventSummary;
use stripe_billing::subscription::RetrieveSubscription;
use stripe_billing::subscription_item::RetrieveSubscriptionItem;
use stripe_billing::{BillingMeterResourceCustomerMappingSettingsType, BillingMeterStatus};

use crate::{validate_stripe_id, SparkError, SparkResult};

/// Aggregated Stripe meter usage within a subscription item's current billing period.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
    pub id: String,
    pub quantity: i64,
    /// Inclusive start of the Stripe summary window.
    pub timestamp: Timestamp,
}

/// Report usage to the meter attached to the subscription item's recurring price.
pub async fn report_usage(
    client: &stripe::Client,
    subscription_item_id: &str,
    quantity: i64,
    timestamp: Option<Timestamp>,
) -> SparkResult<()> {
    MeterUsage::load(client, subscription_item_id, None)
        .await?
        .report(quantity, timestamp, None)
        .await
}

/// Report usage with a caller-supplied Stripe event identifier for safe retries.
pub async fn report_usage_with_identifier(
    client: &stripe::Client,
    subscription_item_id: &str,
    quantity: i64,
    timestamp: Option<Timestamp>,
    identifier: &str,
) -> SparkResult<()> {
    MeterUsage::load(client, subscription_item_id, None)
        .await?
        .report(quantity, timestamp, Some(identifier))
        .await
}

/// List Stripe meter summaries for the current billing period.
///
/// Stripe requires minute-aligned boundaries. The summaries cover completed
/// minutes fully inside the billing period. Stripe processes events asynchronously.
pub async fn list_usage_records(
    client: &stripe::Client,
    subscription_item_id: &str,
) -> SparkResult<Vec<UsageRecord>> {
    MeterUsage::load(client, subscription_item_id, None)
        .await?
        .list()
        .await
}

pub(crate) struct MeterUsage<'a> {
    client: &'a stripe::Client,
    customer: String,
    meter: String,
    period_start: i64,
    period_end: i64,
}

impl<'a> MeterUsage<'a> {
    pub(crate) async fn load(
        client: &'a stripe::Client,
        subscription_item_id: &str,
        expected_customer: Option<&str>,
    ) -> SparkResult<Self> {
        let item_id = validate_stripe_id(subscription_item_id, &["si_"])?;
        let item = RetrieveSubscriptionItem::new(item_id).send(client).await?;
        if item.id.as_str() != item_id {
            return Err(SparkError::SubscriptionError(
                "Unexpected Stripe subscription item".into(),
            ));
        }
        let subscription_id = validate_stripe_id(&item.subscription, &["sub_"])?;
        let subscription = RetrieveSubscription::new(subscription_id)
            .send(client)
            .await?;
        if subscription.id.as_str() != subscription_id {
            return Err(SparkError::SubscriptionError(
                "Unexpected Stripe subscription".into(),
            ));
        }
        let customer = subscription.customer.id().to_string();
        if expected_customer.is_some_and(|expected| expected != customer) {
            return Err(SparkError::SubscriptionError(
                "Subscription item not found for customer".into(),
            ));
        }
        let meter = item
            .price
            .recurring
            .and_then(|recurring| recurring.meter)
            .ok_or_else(|| {
                SparkError::InvalidRequest(
                    "Subscription item's recurring price has no Stripe billing meter".into(),
                )
            })?;
        validate_stripe_id(&meter, &["mtr_"])?;
        Ok(Self {
            client,
            customer,
            meter,
            period_start: item.current_period_start,
            period_end: item.current_period_end,
        })
    }

    pub(crate) async fn report(
        &self,
        quantity: i64,
        timestamp: Option<Timestamp>,
        identifier: Option<&str>,
    ) -> SparkResult<()> {
        let meter = RetrieveBillingMeter::new(self.meter.as_str())
            .send(self.client)
            .await?;
        if meter.status != BillingMeterStatus::Active {
            return Err(SparkError::InvalidRequest(
                "Stripe billing meter is inactive".into(),
            ));
        }

        if meter.customer_mapping.type_ != BillingMeterResourceCustomerMappingSettingsType::ById {
            return Err(SparkError::StripeError(
                "Stripe billing meter does not map customers by ID".into(),
            ));
        }
        if meter.customer_mapping.event_payload_key == meter.value_settings.event_payload_key {
            return Err(SparkError::StripeError(
                "Stripe billing meter uses a single key for customer and value".into(),
            ));
        }
        let payload = HashMap::from([
            (
                meter.customer_mapping.event_payload_key,
                self.customer.clone(),
            ),
            (meter.value_settings.event_payload_key, quantity.to_string()),
        ]);
        let mut request = CreateBillingMeterEvent::new(meter.event_name, payload);
        if let Some(timestamp) = timestamp {
            request = request.timestamp(timestamp.as_second());
        }
        if let Some(identifier) = identifier {
            if identifier.trim().is_empty() {
                return Err(SparkError::InvalidRequest(
                    "Meter event identifier must not be empty".into(),
                ));
            }
            request = request.identifier(identifier);
        }
        request.send(self.client).await?;
        Ok(())
    }

    pub(crate) async fn list(&self) -> SparkResult<Vec<UsageRecord>> {
        let start = self
            .period_start
            .checked_add((60 - self.period_start.rem_euclid(60)) % 60)
            .ok_or_else(|| {
                SparkError::StripeError("Stripe returned an invalid billing period".into())
            })?;
        let end = self.period_end.min(Timestamp::now().as_second());
        let end = end.checked_sub(end.rem_euclid(60)).ok_or_else(|| {
            SparkError::StripeError("Stripe returned an invalid billing period".into())
        })?;
        if end <= start {
            return Ok(Vec::new());
        }

        let request = ListIdBillingMeterEventSummary::new(
            self.meter.as_str(),
            self.customer.as_str(),
            end,
            start,
        )
        .limit(100);
        let mut page = request.send(self.client).await?;
        let mut records = Vec::new();
        let mut previous_cursor = None;
        loop {
            let cursor = page.data.last().map(|summary| summary.id.to_string());
            for summary in page.data {
                let value = summary.aggregated_value;
                if value.fract() != 0.0 || value.abs() > ((1_u64 << 53) - 1) as f64 {
                    return Err(SparkError::StripeError(
                        "Stripe meter aggregate is not an exact integer".into(),
                    ));
                }
                let timestamp = Timestamp::from_second(summary.start_time).map_err(|_| {
                    SparkError::StripeError("Stripe meter summary timestamp is invalid".into())
                })?;
                records.push(UsageRecord {
                    id: summary.id.to_string(),
                    quantity: value as i64,
                    timestamp,
                });
            }
            if !page.has_more {
                return Ok(records);
            }
            let cursor = cursor.ok_or_else(|| {
                SparkError::StripeError(
                    "Stripe returned a meter summary page without a cursor".into(),
                )
            })?;
            if previous_cursor.as_ref() == Some(&cursor) {
                return Err(SparkError::StripeError(
                    "Stripe repeated a meter summary cursor".into(),
                ));
            }
            page = request
                .clone()
                .starting_after(cursor.as_str())
                .send(self.client)
                .await?;
            previous_cursor = Some(cursor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Spark, SparkConfig};
    use serde_json::json;
    use wiremock::{
        matchers::{body_string_contains, method, path, query_param, query_param_is_missing},
        Mock, MockServer, ResponseTemplate,
    };

    const START: i64 = 1_700_000_040;
    const END: i64 = START + 3600;

    async fn mount_subscription(server: &MockServer, meter: Option<&str>, subscription_id: &str) {
        let plan = json!({
            "id": "price_fixture", "object": "plan", "active": true,
            "billing_scheme": "per_unit", "created": START, "currency": "usd",
            "interval": "month", "interval_count": 1, "livemode": false, "usage_type": "metered"
        });
        let price = json!({
            "id": "price_fixture", "object": "price", "active": true,
            "billing_scheme": "per_unit", "created": START, "currency": "usd",
            "livemode": false, "metadata": {}, "product": "prod_fixture", "type": "recurring",
            "recurring": { "interval": "month", "interval_count": 1, "usage_type": "metered", "meter": meter }
        });
        Mock::given(method("GET"))
            .and(path("/v1/subscription_items/si_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "subscription_item", "id": "si_fixture", "subscription": "sub_fixture",
                "created": START, "current_period_start": START + 3, "current_period_end": END - 2,
                "discounts": [], "metadata": {}, "quantity": 1, "plan": plan, "price": price
            })))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/subscriptions/sub_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "subscription", "id": subscription_id, "customer": "cus_fixture",
                "automatic_tax": { "enabled": false }, "billing_mode": { "type": "classic" },
                "billing_schedules": [], "billing_cycle_anchor": START,
                "cancel_at_period_end": false, "collection_method": "charge_automatically",
                "created": START, "currency": "usd", "discounts": [],
                "invoice_settings": { "issuer": { "type": "self" } }, "livemode": false,
                "metadata": {}, "start_date": START, "status": "active",
                "items": { "object": "list", "has_more": false, "url": "/v1/subscription_items", "data": [] }
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    fn stripe_client(server: &MockServer) -> stripe::Client {
        {
            rf_tls::install_default_provider().unwrap();
            stripe::ClientBuilder::new("sk_test_fixture")
        }
        .url(server.uri())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap()
    }

    #[tokio::test]
    async fn sends_meter_event_using_configured_payload_keys() {
        let server = MockServer::start().await;
        mount_subscription(&server, Some("mtr_fixture"), "sub_fixture").await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/meters/mtr_fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "billing.meter", "id": "mtr_fixture", "event_name": "api_calls",
                "display_name": "API calls", "status": "active", "created": START, "updated": START,
                "default_aggregation": { "formula": "sum" },
                "customer_mapping": { "type": "by_id", "event_payload_key": "customer_key" },
                "value_settings": { "event_payload_key": "count_key" },
                "status_transitions": {}, "livemode": false
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/billing/meter_events"))
            .and(body_string_contains("payload[customer_key]=cus_fixture"))
            .and(body_string_contains("payload[count_key]=7"))
            .and(body_string_contains("event_name=api_calls"))
            .and(body_string_contains(format!("timestamp={START}")))
            .and(body_string_contains("identifier=request-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "billing.meter_event", "event_name": "api_calls", "identifier": "request-123",
                "created": START, "timestamp": START, "livemode": false,
                "payload": { "customer_key": "cus_fixture", "count_key": "7" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let spark = Spark::with_sdk(
            SparkConfig {
                stripe_key: "sk_test_fixture".into(),
                ..SparkConfig::default()
            },
            stripe_client(&server),
            &server.uri(),
        );
        spark
            .customer("account", "cus_fixture")
            .report_usage_with_identifier(
                "si_fixture",
                7,
                Timestamp::from_second(START).ok(),
                "request-123",
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn lists_meter_summaries_with_customer_period_and_pagination() {
        let server = MockServer::start().await;
        mount_subscription(&server, Some("mtr_fixture"), "sub_fixture").await;
        for (index, id) in ["mtrusg_first", "mtrusg_second"].into_iter().enumerate() {
            let mock = Mock::given(method("GET"))
                .and(path("/v1/billing/meters/mtr_fixture/event_summaries"))
                .and(query_param("customer", "cus_fixture"))
                .and(query_param("start_time", (START + 60).to_string()))
                .and(query_param("end_time", (END - 60).to_string()));
            let mock = if index == 0 {
                mock.and(query_param_is_missing("starting_after"))
            } else {
                mock.and(query_param("starting_after", "mtrusg_first"))
            };
            let start_time = START + 60 + index as i64 * 60;
            mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "object": "list", "url": "/v1/billing/meters/mtr_fixture/event_summaries",
                "has_more": index == 0,
                "data": [{
                    "object": "billing.meter_event_summary", "id": id, "meter": "mtr_fixture",
                    "start_time": start_time, "end_time": start_time + 60,
                    "aggregated_value": 7 + index, "livemode": false
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        }
        let summaries = list_usage_records(&stripe_client(&server), "si_fixture")
            .await
            .unwrap();
        assert_eq!(
            summaries
                .iter()
                .map(|record| record.quantity)
                .collect::<Vec<_>>(),
            [7, 8]
        );
        assert_eq!(summaries[0].timestamp.as_second(), START + 60);
    }

    #[tokio::test]
    async fn rejects_other_customers_and_subscription_items_without_meters() {
        let other_customer = MockServer::start().await;
        mount_subscription(&other_customer, Some("mtr_fixture"), "sub_fixture").await;
        let spark = Spark::with_sdk(
            SparkConfig {
                stripe_key: "sk_test_fixture".into(),
                ..SparkConfig::default()
            },
            stripe_client(&other_customer),
            &other_customer.uri(),
        );
        assert!(matches!(
            spark
                .customer("account", "cus_other")
                .report_usage("si_fixture", 3, None)
                .await,
            Err(SparkError::SubscriptionError(_))
        ));
        assert_eq!(other_customer.received_requests().await.unwrap().len(), 2);

        let no_meter = MockServer::start().await;
        mount_subscription(&no_meter, None, "sub_fixture").await;
        assert!(matches!(
            report_usage(&stripe_client(&no_meter), "si_fixture", 3, None).await,
            Err(SparkError::InvalidRequest(_))
        ));
        assert_eq!(no_meter.received_requests().await.unwrap().len(), 2);

        let wrong_subscription = MockServer::start().await;
        mount_subscription(&wrong_subscription, Some("mtr_fixture"), "sub_other").await;
        assert!(matches!(
            report_usage(&stripe_client(&wrong_subscription), "si_fixture", 3, None).await,
            Err(SparkError::SubscriptionError(_))
        ));
        assert_eq!(
            wrong_subscription.received_requests().await.unwrap().len(),
            2
        );
    }
}
