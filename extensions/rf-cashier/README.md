# Cashier billing

## Stripe subscriptions and events

Use [Cashier](src/lib.rs) for subscriptions linked to a billable model in
your application. Choose a stable billable type and a numeric owner ID. Link
the Stripe customer before accepting subscription payments. A webhook cannot
determine a local tenant or owner from customer-supplied metadata.

### Stripe Checkout

Call `billable.checkout(price).subscription_name("pro")` and then
`success_url(url).create_tracked(customer_id, operation_id).await`. Obtain the customer ID
and price from server-side billing records. Keep a stable operation ID for
a single purchase attempt. Retrying the same operation returns the recorded
Checkout, and different inputs for an existing operation are rejected.
`BillableExt::create_checkout` obtains the customer ID directly from the
billable when the default subscription name and options are suitable.

Configure Stripe to deliver `checkout.session.completed`,
`checkout.session.async_payment_succeeded`,
`checkout.session.async_payment_failed`, and `checkout.session.expired`.
Read the local projection via `Cashier::checkout_for` using the authenticated
billable. A delayed payment remains pending until payment success arrives.
For subscriptions, Cashier verifies the Stripe customer on the retrieved
subscription and commits the subscription, its items and completion receipt
together. Use `Cashier::cancel_subscription_for` to request immediate or
end-of-period cancellation on a subscription owned by that billable.

The existing `CheckoutBuilder::create` API still creates an untracked
Checkout. Use `create_tracked` to receive durable local attribution.

### Portal, tax, invoices and refunds

Use `BillableExt::billing_portal_url` with the billable's Stripe customer
and an HTTPS return URL. `CheckoutBuilder::automatic_tax(true)` enables
Stripe Tax for payment and subscription Checkout. Configure the provider's
tax settings and customer location data first. `InvoiceBuilder` uses the
configured currency and supports `automatic_tax` and `days_until_due` on
invoices sent to customers. The provider advances invoices according to
the configured collection method and auto-advance setting.

`BillableExt::refund_payment` accepts a Stripe payment intent and an optional
partial amount in minor units. It verifies the payment's customer and
sends an idempotency key derived from the supplied operation ID. Preserve
the operation ID across retries of the same refund.
`Cashier::change_subscription_price_for` checks the subscription owner and
sets the first item's price with the supplied `StripeProration` policy.

## Configure the application

1. Use separate Stripe keys for each environment. `CashierConfig::default()`
   reads `STRIPE_SECRET`, `STRIPE_KEY` and `STRIPE_WEBHOOK_SECRET`. The last
   value is the endpoint signing secret. Supply it separately from the API
   key. Validate the configuration before boot. The first call to
   `Cashier::configure` or `Cashier::config` initializes the process-wide value.
2. Enable the SeaORM driver for the application's database. During migration
   call `Cashier::create_subscription_tables(&database).await?`. By default
   this creates `subscriptions`, `subscription_items` and
   `subscriptions_webhooks`, and `subscriptions_checkouts`. With custom table
   names the auxiliary tables use the subscription table name plus
   `_webhooks` and `_checkouts`. The helper creates missing tables. Review existing
   schemas and unique indexes separately.
3. Install the connection with `Cashier::configure_database(database)?`.
   Mount `Cashier::webhook()` as a POST handler, for example with
   `Router::new().route("/stripe/webhook", Cashier::webhook())`. Keep a
   request size limit and pass the original bytes and Stripe-Signature
   header through the proxy. Exempt only this authenticated endpoint from
   browser-specific CSRF checks.

## Responses and recovery

The handler [verifies the signed bytes](../rf-stripe-webhooks/src/lib.rs)
and checks the timestamp. Synchronize host clocks. For a supported event it
retrieves the current subscription from Stripe. Delayed invoice events
therefore cannot directly override a newer subscription state. The
[store](src/store.rs) commits the subscription, its items and the event
receipt in one transaction.

| Response | Meaning and operator action |
| --- | --- |
| 200 | A linked subscription was reconciled or the event was processed earlier. |
| 204 | An unsupported event or a one-off invoice required no subscription update. |
| 400 | Check the original bytes, signature header, timestamp and event structure. |
| 503 | Check configuration, owner linkage, provider and database availability. Retry after recovering. |

Use `Subscription::refresh` to reconcile a local subscription directly. If the
remote creation succeeds before a local failure, retry with identical input
while the idempotency key remains valid. Check the existing remote subscription
before retrying after that window. The application owns receipt retention and
alerting on unresolved retries.

## Verification

Run the SQLite case and the optional PostgreSQL case from the workspace root.
For the second command set `RF_CASHIER_TEST_POSTGRES_URL` to a disposable
database on `127.0.0.1` with an explicit port.

```sh
bash scripts/run-required-test.sh -p rf-cashier --lib -- --exact webhook::tests::sqlite_signed_webhook_refreshes_once_and_reconciles_out_of_order_delivery
bash scripts/run-required-test.sh -p rf-cashier --lib -- --ignored --exact webhook::tests::postgres_signed_webhook_refreshes_once_and_reconciles_out_of_order_delivery
```

The [HTTP fixture](src/webhook/tests.rs) exercises signed delivery, a failed
provider lookup, redelivery, duplicate detection and cancellation. Complete
a staging run with your own test endpoint before enabling billing. See
[Stripe webhook delivery](https://docs.stripe.com/webhooks).


## Paddle Billing checkout, cancellation and webhooks

Use `rf_cashier::paddle::PaddleBilling` for local Paddle Billing subscriptions
and completed transactions. Give each Paddle account and environment its own
stable namespace. Use the same namespace for notification destinations
belonging to the same account. Supply each route's notification destination
secret separately.

```rust,no_run
use axum::Router;
use rf_cashier::{paddle::PaddleBilling, CashierResult};
use sea_orm::DatabaseConnection;

async fn paddle_routes(
    database: DatabaseConnection,
    destination_secret: &str,
) -> CashierResult<Router> {
    let paddle = PaddleBilling::new(database, "my-paddle-production")?;
    paddle.create_tables().await?;
    Ok(Router::new().route("/paddle/webhook", paddle.webhook(destination_secret)?))
}
```

Construct `PaddleApi::new(PaddleEnvironment::Sandbox, api_key)` for a
sandbox account or select `Production` for production. Use an API key from
the same account as the notification destination and billing namespace.
`PaddleBilling::checkout` creates an automatic-collection transaction for a
verified billable customer. Use the returned transaction ID with Paddle.js
or redirect to the returned checkout URL. Configure the default payment link
in Paddle before using hosted checkout. The signed transaction completion
notification creates the receipt. Use `PaddleBilling::cancel_subscription`
with `PaddleCancellation::Immediately` or `NextBillingPeriod` to request a
cancellation. The signed subscription snapshot records its effective date
and status. A transport failure can leave a request's outcome unknown. Query
the provider and reconcile the resulting transaction before creating a new one.

For owned Paddle resources, use `portal_url` and `invoice_url` for temporary
links, and `replace_subscription_items` with an explicit proration policy
for a plan change. `refund_transaction` requests a full refund on a completed
transaction and returns Paddle's adjustment status. A pending approval is
an outstanding request. Use `refund_items` for partial amounts on individual
transaction items, in minor units. Use `refund_status` to read the provider's latest
decision. Invoice and refund-status reads retry a transient provider error
once with a short delay. For a write with an unknown outcome, reconcile in
the provider before requesting a new operation. Keep temporary portal and invoice links out of logs
and durable records.

Run `create_tables` from the application's migrations before serving the route.
This creates four namespaced Paddle tables. The application must enable the
SeaORM database driver. The Stripe tables, config, and API remain separate.

Link the Paddle customer from trusted application code with
`link_customer(customer_id, billable_type, billable_id)` or
`link_billable(customer_id, &billable)`. Cashier uses that existing billable
model type and numeric ID for all reads and writes. Webhook `custom_data`
never selects the local owner. An existing customer or subscription binding
cannot be reassigned through these APIs. Use `link_subscription` to record a
known association explicitly. Supported signed snapshots can also bind a
subscription to an already linked customer.

- Subscription lifecycle events update the local status, billing period end,
  and scheduled cancellation. They are applied in `occurred_at` order.
  Cancellation wins an equal timestamp and is terminal. Other equal
  timestamps leave the first applied projection in place.
  [Paddle cancellation behavior](https://developer.paddle.com/build/subscriptions/cancel-subscriptions/)
- `transaction.completed` books each transaction ID once. The ledger records
  Paddle's `details.totals.grand_total` in currency minor units after credits
  and before payments. When the transaction arrives first, it can reserve a
  subscription binding, whose status remains unset until a lifecycle event
  supplies a snapshot. The transaction does not activate an entitlement.
- Use `subscription_for` and `transaction_for` with the billable model type and
  ID to read the projection and ledger. Local app code decides access.

The webhook verifies HMAC-SHA256 against the original request bytes and checks
the five-second signing timestamp tolerance. Keep the application host clock
synchronized. Each supported event's receipt and changes commit in one
transaction. Redeliveries of the same event use Paddle's `event_id`, including
when the notification ID differs. Reusing an event ID with different billing
data is rejected. Only the receipt and normalized billing data are stored.

| Response | Meaning |
| --- | --- |
| 200 | Applied, already received, stale, or an authenticated unsupported event. |
| 400 | Missing or invalid signature, expired signing timestamp, malformed payload, or conflicting binding. |
| 503 | Local customer linkage or persistence is unavailable. Paddle can retry. |

The handler sets a 2 MiB body limit. If a payment precedes local registration,
link the correct customer and redeliver it. The same transaction ID still
produces only one ledger record. The application owns monitoring, event
receipt retention, and handling refunds or adjustments. The module covers
Paddle Billing inbound webhooks. Checkout, provider API calls, refunds, payment
collection, payouts, and Paddle Classic are outside this module.

[Verify Paddle webhook signatures](https://developer.paddle.com/webhooks/about/signature-verification/) ·
[Paddle delivery and event ordering](https://developer.paddle.com/webhooks/about/how-webhooks-work/) ·
[Paddle subscription snapshots](https://developer.paddle.com/webhooks/subscriptions/subscription-updated/) ·
[Paddle completed transactions](https://developer.paddle.com/webhooks/transactions/transaction-completed/)

Run the real Axum/SQLite Loopback tests from the workspace root.

```sh
cargo test --offline --locked -p rf-cashier paddle::webhook::tests
```

For the PostgreSQL concurrency test, set `RF_CASHIER_TEST_POSTGRES_URL` to a
disposable database on `127.0.0.1` with an explicit port. The test uses an
isolated schema and observes both webhook transactions waiting on PostgreSQL
locks before releasing them. It checks one receipt and booking for duplicate
delivery and that the newer subscription snapshot wins.

```sh
cargo test --offline --locked -p rf-cashier --lib -- --ignored --exact paddle::webhook::tests::postgres::postgres_paddle_serializes_duplicate_deliveries_and_out_of_order_snapshots
```


### Stripe transport

Use `CashierConfig::try_stripe_client()` to initialize the Stripe SDK. This
installs the RustForge rustls provider before the SDK builds its HTTPS connector.
The workspace selects Stripe's AWS-LC and WebPKI Rustls features. In downstream
workspaces, keep `async-stripe/default-tls` disabled across all dependents.
The SDK gives that feature priority over Rustls. Cashier's constructor uses
the SDK's HTTPS Stripe API endpoint. Callers injecting a raw SDK client own its
endpoint, TLS backend and process-provider configuration.


Use `BillableExt::payment_for_confirmation` from an authenticated route to
read the owning user's PaymentIntent and complete required confirmation through
Stripe.js. Send the client secret only to that user. One-time charges use
the configured currency and a positive amount in minor units. Use the resulting verified
webhook and provider status for fulfillment decisions.

For Paddle, `PaddleSubscription::on_grace_period` checks that a scheduled
cancellation is still pending. Call
`PaddleBilling::remove_scheduled_cancellation` during that window. The call
does not retry a failed mutation or change the stored snapshot before a signed
provider event arrives. Stripe errors expose the HTTP status from structured
provider errors and a short category for transport, timeout, configuration
or response failures. Provider response bodies and messages stay out of the
application error.
