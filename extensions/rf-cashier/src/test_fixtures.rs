use serde_json::{json, Value};
use wiremock::MockServer;

pub(crate) fn stripe_subscription(status: &str, quantity: u64) -> Value {
    let start = 1_700_000_000_i64;
    let plan = json!({
        "id": "price_fixture", "object": "plan", "active": true,
        "billing_scheme": "per_unit", "created": start, "currency": "usd",
        "interval": "month", "interval_count": 1, "livemode": false, "usage_type": "licensed"
    });
    let price = json!({
        "id": "price_fixture", "object": "price", "active": true,
        "billing_scheme": "per_unit", "created": start, "currency": "usd",
        "livemode": false, "metadata": {}, "product": "prod_fixture", "type": "recurring"
    });
    let item = json!({
        "id": "si_fixture", "object": "subscription_item", "subscription": "sub_fixture",
        "created": start, "current_period_start": start, "current_period_end": start + 86400,
        "discounts": [], "metadata": {}, "quantity": quantity, "plan": plan, "price": price
    });
    json!({
        "object": "subscription", "id": "sub_fixture", "customer": "cus_fixture",
        "automatic_tax": { "enabled": false }, "billing_mode": { "type": "classic" },
        "billing_schedules": [], "billing_cycle_anchor": start,
        "cancel_at_period_end": false, "collection_method": "charge_automatically",
        "created": start, "currency": "usd", "discounts": [],
        "invoice_settings": { "issuer": { "type": "self" } }, "livemode": false,
        "metadata": {}, "start_date": start, "status": status,
        "items": { "object": "list", "has_more": false, "url": "/v1/subscription_items", "data": [item] }
    })
}

pub(crate) fn client(server: &MockServer) -> stripe::Client {
    {
        rf_tls::install_default_provider().unwrap();
        stripe::ClientBuilder::new("sk_test_fixture")
    }
    .url(server.uri())
    .timeout(std::time::Duration::from_secs(5))
    .build()
    .unwrap()
}
