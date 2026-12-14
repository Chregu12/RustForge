//! Customer management

use crate::{parse_id, SparkError, SparkResult, StripeClient};
use serde::{Deserialize, Serialize};
use stripe_core::{
    customer::{
        CreateCustomer, DeleteCustomer, RetrieveCustomer, RetrieveCustomerReturned, UpdateCustomer,
    },
    CustomerId,
};

/// Customer information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Customer {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub default_payment_method: Option<String>,
    pub balance: i64,
    pub currency: Option<String>,
    pub created: i64,
}

/// Create or get a Stripe customer
pub async fn create_or_get(
    client: &stripe::Client,
    existing_id: Option<&str>,
    email: &str,
    name: Option<&str>,
) -> SparkResult<Customer> {
    if let Some(id) = existing_id {
        // Get existing customer
        get_customer(client, id).await
    } else {
        // Create new customer
        create_customer(client, email, name).await
    }
}

/// Get a customer by ID
pub async fn get_customer(client: &stripe::Client, customer_id: &str) -> SparkResult<Customer> {
    let customer = retrieve(client, customer_id).await?;
    Ok(convert_customer(customer))
}

pub(crate) async fn retrieve(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<stripe_core::Customer> {
    match RetrieveCustomer::new(parse_id::<CustomerId>(customer_id)?)
        .send(client)
        .await?
    {
        RetrieveCustomerReturned::Customer(customer) => Ok(customer),
        RetrieveCustomerReturned::DeletedCustomer(_) => {
            Err(SparkError::CustomerNotFound(customer_id.to_owned()))
        }
    }
}

fn convert_customer(customer: stripe_core::Customer) -> Customer {
    Customer {
        id: customer.id.to_string(),
        email: customer.email.unwrap_or_default(),
        name: customer.name,
        default_payment_method: customer
            .invoice_settings
            .and_then(|s| s.default_payment_method)
            .map(|pm| pm.id().to_string()),
        balance: customer.balance.unwrap_or(0),
        currency: customer.currency.map(|c| c.to_string()),
        created: customer.created,
    }
}

/// Create a new customer
pub async fn create_customer(
    client: &stripe::Client,
    email: &str,
    name: Option<&str>,
) -> SparkResult<Customer> {
    let mut params = CreateCustomer::new().email(email);
    if let Some(name) = name {
        params = params.name(name);
    }
    Ok(convert_customer(params.send(client).await?))
}

/// Update customer
pub async fn update_customer(
    client: &stripe::Client,
    customer_id: &str,
    email: Option<&str>,
    name: Option<&str>,
) -> SparkResult<Customer> {
    let mut params = UpdateCustomer::new(parse_id::<CustomerId>(customer_id)?);
    if let Some(email) = email {
        params = params.email(email);
    }
    if let Some(name) = name {
        params = params.name(name);
    }
    Ok(convert_customer(params.send(client).await?))
}

/// Delete customer
pub async fn delete_customer(client: &stripe::Client, customer_id: &str) -> SparkResult<()> {
    DeleteCustomer::new(parse_id::<CustomerId>(customer_id)?)
        .send(client)
        .await?;
    Ok(())
}

/// Apply a coupon to customer
pub async fn apply_coupon(
    client: &StripeClient,
    customer_id: &str,
    coupon_code: &str,
) -> SparkResult<()> {
    client.apply_coupon(customer_id, coupon_code).await
}

/// Create a billing portal session
pub async fn create_billing_portal_session(
    client: &stripe::Client,
    customer_id: &str,
    return_url: &str,
) -> SparkResult<String> {
    let customer = parse_id::<CustomerId>(customer_id)?;
    let session = stripe_billing::billing_portal_session::CreateBillingPortalSession::new()
        .customer(customer.to_string())
        .return_url(return_url)
        .send(client)
        .await?;
    Ok(session.url)
}

/// Get customer balance
pub async fn get_balance(client: &stripe::Client, customer_id: &str) -> SparkResult<i64> {
    let customer = get_customer(client, customer_id).await?;
    Ok(customer.balance)
}

/// Adjust customer balance
pub async fn adjust_balance(
    client: &stripe::Client,
    customer_id: &str,
    amount: i64,
    description: Option<&str>,
) -> SparkResult<i64> {
    use stripe_core::customer_balance_transaction::CreateCustomerCustomerBalanceTransaction;
    let mut params = CreateCustomerCustomerBalanceTransaction::new(
        parse_id::<CustomerId>(customer_id)?,
        amount,
        stripe_types::Currency::USD,
    );
    if let Some(description) = description {
        params = params.description(description);
    }
    let transaction = params.send(client).await?;
    Ok(transaction.ending_balance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_customer_struct() {
        let customer = Customer {
            id: "cus_123".to_string(),
            email: "test@example.com".to_string(),
            name: Some("Test User".to_string()),
            default_payment_method: None,
            balance: 0,
            currency: Some("usd".to_string()),
            created: 1234567890,
        };

        assert_eq!(customer.id, "cus_123");
        assert_eq!(customer.email, "test@example.com");
    }
}
