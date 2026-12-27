//! Customer management

use crate::{validate_stripe_id, SparkError, SparkResult};
use serde::{Deserialize, Serialize};
use stripe::StripeRequest;
use stripe_billing::billing_portal_session::CreateBillingPortalSession;
use stripe_client_core::{RequestBuilder, StripeMethod};
use stripe_core::customer::{
    CreateCustomer, DeleteCustomer, RetrieveCustomer, RetrieveCustomerReturned, UpdateCustomer,
};
use stripe_core::customer_balance_transaction::CreateCustomerCustomerBalanceTransaction;
use stripe_core::{Customer as StripeCustomer, CustomerId};
use stripe_types::Currency;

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
        get_customer(client, id).await
    } else {
        create_customer(client, email, name).await
    }
}

/// Get a customer by ID
pub async fn get_customer(client: &stripe::Client, customer_id: &str) -> SparkResult<Customer> {
    Ok(convert_customer(
        retrieve_customer(client, customer_id).await?,
    ))
}

pub(crate) async fn retrieve_customer(
    client: &stripe::Client,
    customer_id: &str,
) -> SparkResult<StripeCustomer> {
    match RetrieveCustomer::new(validate_stripe_id(customer_id, &["cus_"])?)
        .send(client)
        .await?
    {
        RetrieveCustomerReturned::Customer(customer) => Ok(customer),
        RetrieveCustomerReturned::DeletedCustomer(_) => {
            Err(SparkError::CustomerNotFound(customer_id.to_string()))
        }
    }
}

/// Create a new customer
pub async fn create_customer(
    client: &stripe::Client,
    email: &str,
    name: Option<&str>,
) -> SparkResult<Customer> {
    let mut request = CreateCustomer::new().email(email);
    if let Some(name) = name {
        request = request.name(name);
    }

    let customer = request.send(client).await?;
    Ok(convert_customer(customer))
}

/// Update customer
pub async fn update_customer(
    client: &stripe::Client,
    customer_id: &str,
    email: Option<&str>,
    name: Option<&str>,
) -> SparkResult<Customer> {
    let mut request = UpdateCustomer::new(validate_stripe_id(customer_id, &["cus_"])?);
    if let Some(email) = email {
        request = request.email(email);
    }
    if let Some(name) = name {
        request = request.name(name);
    }

    let customer = request.send(client).await?;
    Ok(convert_customer(customer))
}

/// Delete customer
pub async fn delete_customer(client: &stripe::Client, customer_id: &str) -> SparkResult<()> {
    DeleteCustomer::new(validate_stripe_id(customer_id, &["cus_"])?)
        .send(client)
        .await?;
    Ok(())
}

/// Apply a coupon to customer
pub async fn apply_coupon(
    client: &stripe::Client,
    customer_id: &str,
    coupon_code: &str,
) -> SparkResult<()> {
    let request = ApplyCustomerCoupon {
        customer: validate_stripe_id(customer_id, &["cus_"])?.into(),
        coupon: coupon_code,
    };
    request.customize().send(client).await?;
    Ok(())
}

// The current SDK's customer request omits the legacy coupon parameter.
#[derive(Serialize)]
struct ApplyCustomerCoupon<'a> {
    #[serde(skip)]
    customer: CustomerId,
    coupon: &'a str,
}

impl StripeRequest for ApplyCustomerCoupon<'_> {
    type Output = StripeCustomer;

    fn build(&self) -> RequestBuilder {
        RequestBuilder::new(StripeMethod::Post, format!("/customers/{}", self.customer)).form(self)
    }
}

/// Create a billing portal session
pub async fn create_billing_portal_session(
    client: &stripe::Client,
    customer_id: &str,
    return_url: &str,
) -> SparkResult<String> {
    if !secure_billing_url(return_url) {
        return Err(SparkError::InvalidRequest(
            "Invalid billing return URL".into(),
        ));
    }
    let customer = validate_stripe_id(customer_id, &["cus_"])?;
    let session = CreateBillingPortalSession::new()
        .customer(customer)
        .return_url(return_url)
        .send(client)
        .await?;
    if session.customer != customer || !secure_billing_url(&session.url) {
        return Err(SparkError::InvalidRequest(
            "Invalid billing portal response".into(),
        ));
    }
    Ok(session.url)
}

pub(crate) fn secure_billing_url(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    })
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
    let mut request = CreateCustomerCustomerBalanceTransaction::new(
        validate_stripe_id(customer_id, &["cus_"])?,
        amount,
        Currency::USD,
    );
    if let Some(description) = description {
        request = request.description(description);
    }

    let transaction = request.send(client).await?;
    Ok(transaction.ending_balance)
}

fn convert_customer(customer: StripeCustomer) -> Customer {
    Customer {
        id: customer.id.to_string(),
        email: customer.email.unwrap_or_default(),
        name: customer.name,
        default_payment_method: customer
            .invoice_settings
            .and_then(|settings| settings.default_payment_method)
            .map(|method| method.id().to_string()),
        balance: customer.balance.unwrap_or_default(),
        currency: customer.currency.map(|currency| currency.to_string()),
        created: customer.created,
    }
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
