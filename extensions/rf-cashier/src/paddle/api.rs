use super::{validate_id, PaddleBilling};
use crate::{Billable, CashierError, CashierResult};
use reqwest::{Client, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;

/// Select the Paddle Billing account environment used by the API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaddleEnvironment {
    Sandbox,
    Production,
}

/// Server-side Paddle API access. Use credentials for the same account as the billing store.
#[derive(Clone)]
pub struct PaddleApi {
    client: Client,
    origin: Url,
    key: String,
}

impl PaddleApi {
    pub fn new(environment: PaddleEnvironment, api_key: impl Into<String>) -> CashierResult<Self> {
        let origin = match environment {
            PaddleEnvironment::Sandbox => "https://sandbox-api.paddle.com",
            PaddleEnvironment::Production => "https://api.paddle.com",
        };
        Self::with_endpoint(origin, api_key)
    }

    /// Override the API origin for a local provider fixture.
    /// Plain HTTP is accepted only on loopback.
    pub fn with_endpoint(endpoint: &str, api_key: impl Into<String>) -> CashierResult<Self> {
        let api_key = api_key.into();
        if api_key.is_empty() || !api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(CashierError::ConfigError("Invalid Paddle API key".into()));
        }
        let origin = Url::parse(endpoint)
            .map_err(|_| CashierError::ConfigError("Invalid Paddle API origin".into()))?;
        if !rf_tls::allows_http_endpoint(&origin)
            || origin.host().is_none()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(CashierError::ConfigError(
                "Invalid Paddle API origin".into(),
            ));
        }
        let client = rf_tls::http_client_builder_for(&origin)
            .map_err(|e| CashierError::ConfigError(e.to_string()))?
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| CashierError::ConfigError("Cannot initialize Paddle API client".into()))?;
        Ok(Self {
            client,
            origin,
            key: api_key,
        })
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> CashierResult<T> {
        let request = self.request(reqwest::Method::POST, path).json(body);
        Self::send(request).await
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = self
            .origin
            .join(path)
            .expect("Paddle API paths are validated");
        self.client
            .request(method, url)
            .bearer_auth(&self.key)
            .header("Paddle-Version", "1")
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> CashierResult<T> {
        let response = self.request(reqwest::Method::GET, path).send().await;
        let delay = match &response {
            Ok(response) if matches!(response.status().as_u16(), 429 | 502 | 503 | 504) => {
                match response.headers().get(reqwest::header::RETRY_AFTER) {
                    Some(value) => value
                        .to_str()
                        .ok()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|seconds| *seconds <= 2)
                        .map(Duration::from_secs),
                    None => Some(Duration::from_millis(100)),
                }
            }
            Err(error) if error.is_connect() || error.is_timeout() => {
                Some(Duration::from_millis(100))
            }
            _ => None,
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
            Self::send(self.request(reqwest::Method::GET, path)).await
        } else {
            Self::decode(response).await
        }
    }

    async fn send<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> CashierResult<T> {
        Self::decode(request.send().await).await
    }

    async fn decode<T: DeserializeOwned>(
        response: reqwest::Result<reqwest::Response>,
    ) -> CashierResult<T> {
        #[derive(Deserialize)]
        struct Response<T> {
            data: T,
        }
        let response = response.map_err(|_| CashierError::PaddleError("request failed".into()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(CashierError::PaddleError(format!("HTTP {status}")));
        }
        let response: Response<T> = response
            .json()
            .await
            .map_err(|_| CashierError::PaddleError("invalid response".into()))?;
        Ok(response.data)
    }
}

/// A provider price selected by the host application. Recurring prices start subscriptions.
#[derive(Debug, Clone, Serialize)]
pub struct PaddlePrice {
    pub price_id: String,
    pub quantity: u32,
}

/// The transaction can be opened through its hosted checkout URL or passed to Paddle.js.
#[derive(Debug, Clone, Serialize)]
pub struct PaddleCheckout {
    pub transaction_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaddleCancellation {
    Immediately,
    NextBillingPeriod,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PaddleProration {
    ProratedImmediately,
    ProratedNextBillingPeriod,
    FullImmediately,
    FullNextBillingPeriod,
    DoNotBill,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PaddleRefund {
    pub id: String,
    pub transaction_id: String,
    pub status: String,
}

/// A positive refund amount, in minor units, for one Paddle transaction item.
#[derive(Debug, Clone)]
pub struct PaddleRefundItem {
    pub item_id: String,
    pub amount_minor: i64,
}

fn secure_provider_url(url: String) -> CashierResult<String> {
    if Url::parse(&url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    }) {
        Ok(url)
    } else {
        Err(CashierError::PaddleError("invalid provider link".into()))
    }
}

impl PaddleBilling {
    /// Create a Paddle transaction for a customer already linked to this billable.
    /// Persisted receipts and subscriptions are updated by signed webhooks.
    pub async fn checkout(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        customer_id: &str,
        items: &[PaddlePrice],
    ) -> CashierResult<PaddleCheckout> {
        validate_id(customer_id, "ctm_")?;
        if !self
            .belongs(
                customer_id,
                billable.billable_type(),
                billable.billable_id(),
            )
            .await?
        {
            return Err(CashierError::CustomerNotFound(customer_id.into()));
        }
        validate_items(items)?;

        #[derive(Deserialize)]
        struct Transaction {
            id: String,
            customer_id: String,
            checkout: CheckoutUrl,
        }
        #[derive(Deserialize)]
        struct CheckoutUrl {
            url: String,
        }
        let response: Transaction = api
            .post(
                "transactions",
                &serde_json::json!({
                    "customer_id": customer_id,
                    "collection_mode": "automatic",
                    "items": items,
                }),
            )
            .await?;
        validate_id(&response.id, "txn_")?;
        let valid_url = Url::parse(&response.checkout.url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        });
        if response.customer_id != customer_id || !valid_url {
            return Err(CashierError::PaddleError(
                "unexpected checkout response".into(),
            ));
        }
        Ok(PaddleCheckout {
            transaction_id: response.id,
            url: response.checkout.url,
        })
    }

    /// Request cancellation for a subscription owned by this billable.
    /// The signed lifecycle webhook records scheduled or effective cancellation.
    pub async fn cancel_subscription(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        subscription_id: &str,
        when: PaddleCancellation,
    ) -> CashierResult<()> {
        validate_id(subscription_id, "sub_")?;
        let subscription = self
            .subscription_for(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(subscription_id.into()))?;
        #[derive(Deserialize)]
        struct Subscription {
            id: String,
            customer_id: String,
        }
        let response: Subscription = api
            .post(
                &format!("subscriptions/{subscription_id}/cancel"),
                &serde_json::json!({"effective_from": when}),
            )
            .await?;
        if response.id != subscription_id || response.customer_id != subscription.customer_id {
            return Err(CashierError::PaddleError(
                "unexpected cancellation response".into(),
            ));
        }
        Ok(())
    }
}

impl PaddleBilling {
    /// Keep an owned subscription active by removing its scheduled cancellation.
    /// The signed lifecycle webhook updates the local subscription snapshot.
    pub async fn remove_scheduled_cancellation(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        subscription_id: &str,
    ) -> CashierResult<()> {
        validate_id(subscription_id, "sub_")?;
        let subscription = self
            .subscription_for(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(subscription_id.into()))?;
        if !subscription.on_grace_period() {
            return Err(CashierError::PaddleError(
                "subscription has no pending cancellation".into(),
            ));
        }
        #[derive(Deserialize)]
        struct CancellationUpdate {
            id: String,
            customer_id: String,
            scheduled_change: serde_json::Value,
        }
        let updated: CancellationUpdate = PaddleApi::send(
            api.request(
                reqwest::Method::PATCH,
                &format!("subscriptions/{subscription_id}"),
            )
            .json(&serde_json::json!({"scheduled_change": null})),
        )
        .await?;
        if updated.id != subscription_id
            || updated.customer_id != subscription.customer_id
            || !updated.scheduled_change.is_null()
        {
            return Err(CashierError::PaddleError(
                "unexpected cancellation update response".into(),
            ));
        }
        Ok(())
    }

    /// Create a temporary portal URL for an owned customer.
    pub async fn portal_url(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        customer_id: &str,
    ) -> CashierResult<String> {
        validate_id(customer_id, "ctm_")?;
        if !self
            .belongs(
                customer_id,
                billable.billable_type(),
                billable.billable_id(),
            )
            .await?
        {
            return Err(CashierError::CustomerNotFound(customer_id.into()));
        }
        #[derive(Deserialize)]
        struct Portal {
            customer_id: String,
            urls: PortalUrls,
        }
        #[derive(Deserialize)]
        struct PortalUrls {
            general: PortalOverview,
        }
        #[derive(Deserialize)]
        struct PortalOverview {
            overview: String,
        }
        let portal: Portal = api
            .post(
                &format!("customers/{customer_id}/portal-sessions"),
                &serde_json::json!({}),
            )
            .await?;
        if portal.customer_id != customer_id {
            return Err(CashierError::PaddleError(
                "unexpected portal customer".into(),
            ));
        }
        secure_provider_url(portal.urls.general.overview)
    }

    /// Replace the subscription's complete item list with explicit proration.
    pub async fn replace_subscription_items(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        subscription_id: &str,
        items: &[PaddlePrice],
        proration: PaddleProration,
    ) -> CashierResult<()> {
        validate_id(subscription_id, "sub_")?;
        let subscription = self
            .subscription_for(
                billable.billable_type(),
                billable.billable_id(),
                subscription_id,
            )
            .await?
            .ok_or_else(|| CashierError::SubscriptionNotFound(subscription_id.into()))?;
        validate_items(items)?;
        #[derive(Deserialize)]
        struct Subscription {
            id: String,
            customer_id: String,
        }
        let response: Subscription = PaddleApi::send(
            api.request(
                reqwest::Method::PATCH,
                &format!("subscriptions/{subscription_id}"),
            )
            .json(&serde_json::json!({"items":items, "proration_billing_mode":proration})),
        )
        .await?;
        if response.id != subscription_id || response.customer_id != subscription.customer_id {
            return Err(CashierError::PaddleError(
                "unexpected subscription response".into(),
            ));
        }
        Ok(())
    }

    /// Issue a temporary PDF invoice link.
    pub async fn invoice_url(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        transaction_id: &str,
    ) -> CashierResult<String> {
        self.check_transaction_owner(billable, transaction_id)
            .await?;
        #[derive(Deserialize)]
        struct InvoiceLink {
            url: String,
        }
        let link: InvoiceLink = api
            .get(&format!("transactions/{transaction_id}/invoice"))
            .await?;
        secure_provider_url(link.url)
    }

    /// Request a full Paddle refund. The provider may return pending approval.
    pub async fn refund_transaction(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        transaction_id: &str,
        reason: &str,
    ) -> CashierResult<PaddleRefund> {
        self.create_refund(
            api,
            billable,
            transaction_id,
            reason,
            serde_json::json!({"type":"full"}),
        )
        .await
    }

    /// Request a partial refund for specific transaction line items.
    pub async fn refund_items(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        transaction_id: &str,
        reason: &str,
        items: &[PaddleRefundItem],
    ) -> CashierResult<PaddleRefund> {
        if !(1..=100).contains(&items.len()) {
            return Err(CashierError::Other("Expected 1 to 100 refund items".into()));
        }
        let mut ids = std::collections::HashSet::new();
        let mut records = Vec::with_capacity(items.len());
        for item in items {
            validate_id(&item.item_id, "txnitm_")?;
            if item.amount_minor <= 0 || !ids.insert(item.item_id.as_str()) {
                return Err(CashierError::Other(
                    "Invalid or repeated refund item".into(),
                ));
            }
            records.push(serde_json::json!({
                "item_id":item.item_id, "type":"partial", "amount":item.amount_minor.to_string(),
            }));
        }
        self.create_refund(
            api,
            billable,
            transaction_id,
            reason,
            serde_json::json!({"type":"partial","items":records}),
        )
        .await
    }

    async fn create_refund(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        transaction_id: &str,
        reason: &str,
        mut body: serde_json::Value,
    ) -> CashierResult<PaddleRefund> {
        self.check_transaction_owner(billable, transaction_id)
            .await?;
        if reason.trim().is_empty() || reason.len() > 500 {
            return Err(CashierError::Other("Invalid refund reason".into()));
        }
        body["transaction_id"] = transaction_id.into();
        body["action"] = "refund".into();
        body["reason"] = reason.into();
        let refund: PaddleRefund = api.post("adjustments", &body).await?;
        validate_id(&refund.id, "adj_")?;
        if refund.transaction_id != transaction_id {
            return Err(CashierError::PaddleError(
                "unexpected refund transaction".into(),
            ));
        }
        Ok(refund)
    }

    /// Read the latest status of a refund for a completed transaction owned by this billable.
    pub async fn refund_status(
        &self,
        api: &PaddleApi,
        billable: &impl Billable,
        transaction_id: &str,
        refund_id: &str,
    ) -> CashierResult<PaddleRefund> {
        self.check_transaction_owner(billable, transaction_id)
            .await?;
        validate_id(refund_id, "adj_")?;
        let refund: PaddleRefund = api.get(&format!("adjustments/{refund_id}")).await?;
        if refund.transaction_id != transaction_id || refund.id != refund_id {
            return Err(CashierError::PaddleError(
                "unexpected refund response".into(),
            ));
        }
        Ok(refund)
    }

    async fn check_transaction_owner(
        &self,
        billable: &impl Billable,
        transaction_id: &str,
    ) -> CashierResult<()> {
        validate_id(transaction_id, "txn_")?;
        self.transaction_for(
            billable.billable_type(),
            billable.billable_id(),
            transaction_id,
        )
        .await?
        .ok_or_else(|| CashierError::PaymentFailed("Transaction not found".into()))?;
        Ok(())
    }
}

fn validate_items(items: &[PaddlePrice]) -> CashierResult<()> {
    if items.is_empty() || items.iter().any(|item| item.quantity == 0) {
        return Err(CashierError::Other(
            "Paddle checkout needs at least one item with a positive quantity".into(),
        ));
    }
    for item in items {
        validate_id(&item.price_id, "pri_")?;
    }

    Ok(())
}
