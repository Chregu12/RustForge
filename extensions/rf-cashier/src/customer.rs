//! Customer management

use crate::errors::{validate_stripe_id, CashierError, CashierResult};
use stripe_core::customer::{CreateCustomer, RetrieveCustomer, RetrieveCustomerReturned};
use stripe_core::Customer as StripeCustomer;

/// Builder for customer operations
pub struct CustomerBuilder {
    #[allow(dead_code)]
    billable_id: i64,
    name: Option<String>,
    email: Option<String>,
    metadata: std::collections::HashMap<String, String>,
}

impl CustomerBuilder {
    /// Create a new customer builder
    pub fn new(billable_id: i64) -> Self {
        Self {
            billable_id,
            name: None,
            email: None,
            metadata: std::collections::HashMap::new(),
        }
    }

    /// Set customer name
    pub fn name(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    /// Set customer email
    pub fn email(mut self, email: &str) -> Self {
        self.email = Some(email.to_string());
        self
    }

    /// Add metadata
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }

    /// Create the customer
    pub async fn create(self) -> CashierResult<StripeCustomer> {
        let client = crate::config::get_config().try_stripe_client()?;

        let mut request = CreateCustomer::new();
        if let Some(email) = self.email {
            request = request.email(email);
        }
        if let Some(name) = self.name {
            request = request.name(name);
        }
        if !self.metadata.is_empty() {
            request = request.metadata(self.metadata);
        }

        Ok(request.send(&client).await?)
    }
}

pub(crate) async fn retrieve_customer(
    client: &stripe::Client,
    customer_id: &str,
) -> CashierResult<StripeCustomer> {
    match RetrieveCustomer::new(validate_stripe_id(customer_id, &["cus_"])?)
        .send(client)
        .await?
    {
        RetrieveCustomerReturned::Customer(customer) => Ok(customer),
        RetrieveCustomerReturned::DeletedCustomer(_) => {
            Err(CashierError::CustomerNotFound(customer_id.to_string()))
        }
    }
}
