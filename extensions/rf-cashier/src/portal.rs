//! Stripe Billing Portal

use crate::errors::CashierResult;
use serde::{Deserialize, Serialize};

/// Billing portal session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortalSession {
    pub id: String,
    pub url: String,
}

impl PortalSession {
    /// Create a billing portal session
    pub async fn create(customer_id: &str, return_url: &str) -> CashierResult<Self> {
        let client = crate::config::get_config().stripe_client();

        let customer: stripe_core::CustomerId = crate::errors::parse_id(customer_id)?;
        let session = stripe_billing::billing_portal_session::CreateBillingPortalSession::new()
            .customer(customer.to_string())
            .return_url(return_url)
            .send(&client)
            .await?;

        Ok(Self {
            id: session.id.to_string(),
            url: session.url,
        })
    }
}
