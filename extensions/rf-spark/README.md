# Spark billing dashboard

Enable the `rf-spark/portal` feature for an Axum dashboard that supports
Stripe and Paddle. It shows subscriptions, pending cancellation dates, and
invoices. Customers can schedule or undo cancellation and open the provider's
hosted payment-settings or invoice pages.

```rust,no_run
# use std::sync::Arc;
# use axum::{Router, middleware};
# use rf_spark::{Spark, SparkError, portal::BillingPortal};
# fn mount(spark: Arc<Spark>) -> Result<Router, SparkError> {
let portal = BillingPortal::new()
    .with_stripe(spark, "https://app.example.com/billing")?;
let app = Router::new()
    .nest("/billing", portal.router())
    .layer(middleware::from_fn(rf_web::session_scope));
# Ok(app)
# }
```

For Paddle, call `with_paddle` with an existing `PaddleBilling` and `PaddleApi`.
Create the billing tables and mount the signed webhook separately. The Paddle
dashboard lists up to 50 projected subscriptions and 50 completed transactions.
A signed webhook updates displayed Paddle status after a provider accepts an
action. Stripe reads account data from the provider.

Add your authenticated middleware **inside the session layer and outside the
billing router**. Authorize access to the user or team’s billing record and
insert `PortalAccount { id, model, customer }` into that request's extensions.
Load `id`, `model` and `PortalCustomer` from trusted data. Paddle uses the same
identity set when linking its provider customer with Cashier. Without an
account extension the route returns 401. POST requests use session-bound CSRF
tokens. Use `session_scope_with` with your application’s persistent session
store across multiple nodes. For a production deployment, configure HTTPS and a
Secure session cookie.

Stripe and Paddle control the appearance and functionality of their hosted
pages. The Rust server uses the framework's pure ML-KEM TLS 1.3 policy for
provider requests. Hosting availability and provider account setup are
deployment prerequisites.

Run the loopback dashboard tests with
`cargo test --locked -p rf-spark --features portal portal::tests`.
Set `RF_SPARK_FIXTURE_CHROME` to the path of a Chrome executable to also
render the local Stripe and Paddle dashboards in headless mode.
