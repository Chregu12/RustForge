# Additional / Extended Packages

These four extensions are classified as beta. They have working
implementations with documented gaps and are outside the v1 API contract.
See the [workspace tiers](../TIERS.md) and [stable core](../STABLE_CORE.md).

## Use a local checkout

The dependency paths below assume your application is next to a directory
named `RustForge`. Use the current checkout for the APIs shown here.
See the [installation guide](Installation.md).

## rf-pest — BDD-style test runner

**Tier:** beta · [Source](../../extensions/rf-pest)

A Pest PHP-inspired testing DSL layered on top of `rf-testing`. Provides
`test()` / `test_async()` free functions, `describe()` / `it()` BDD blocks, and
a fluent `expect()` assertion API. Unit tests in the crate itself pass under
`cargo test`.

**What actually works:**

- `expect(&value).to_equal(&expected)` and `.not().to_equal(...)` negation
- Boolean checks: `.to_be_true()`, `.to_be_false()`
- Option checks: `.to_be_some()`, `.to_be_none()`
- Result checks: `.to_be_ok()`, `.to_be_err()`
- String checks: `.to_contain()`, `.to_start_with()`, `.to_end_with()`, `.to_match(regex)`
- Collection checks: `.to_have_count()`, `.to_contain_item()`, `.to_be_empty()`
- Numeric checks: `.to_be_greater_than()`, `.to_be_less_than()`, `.to_be_between()`
- `describe("Suite", |ctx| { ctx.it("case", || { ... }); })`
- `TestRunner` collects and runs registered tests with colored output

**Limitations / gaps:**

- No integration with `cargo test`'s native harness; `TestRunner::run()` is a
  standalone runner that must be called from a `main` function or a single
  `#[test]` entry point.
- Async tests use the extension's runner and runtime. See the
  [test registration implementation](../../extensions/rf-pest/src/test_fn.rs).

**Usage:**

```toml
[dev-dependencies]
rf-pest = { path = "../RustForge/extensions/rf-pest" }
```

```rust
use rf_pest::prelude::*;

#[test]
fn suite() {
    expect(&(2 + 2)).to_equal(&4);
    expect(&"Hello World".to_string()).to_contain("World");
    expect(&Some(42)).to_be_some();

    describe("arithmetic", |ctx| {
        ctx.it("adds correctly", || {
            expect(&(1 + 1)).to_equal(&2);
        });
    });
    let result = TestRunner::new().filter("arithmetic").run();
    assert_eq!(result.passed, 1);
    assert_eq!(result.failed, 0);
}
```

---

## rf-cashier — Stripe subscription billing

**Tier:** beta · [Source](../../extensions/rf-cashier)

Cashier wraps async-stripe 1.0.0-rc.10 for customer records, payments,
subscriptions, checkout sessions, the Stripe Billing Portal and invoices.
Use `STRIPE_SECRET` or `Cashier::configure(CashierConfig)` for outbound
Stripe API calls. The extension re-exports the resource crates
`stripe_core`, `stripe_payment` and `stripe_billing`. See the
[Cashier API and SDK migration notes](../../extensions/rf-cashier/src/lib.rs).

### Receive Stripe snapshot events

```toml
[dependencies]
rf-cashier = { path = "../RustForge/extensions/rf-cashier" }
axum = "0.8"
```

Pass your async delivery callback to `WebhookEndpoint::new` and mount the
POST route. Each endpoint has its own signing secret and callback.

```rust
use axum::Router;
use rf_cashier::{CashierResult, WebhookEndpoint, WebhookPayload};
use std::future::Future;

fn routes<F, Fut>(enqueue: F) -> Result<Router, Box<dyn std::error::Error>>
where
    F: Fn(WebhookPayload) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = CashierResult<()>> + Send + 'static,
{
    let secret = std::env::var("STRIPE_WEBHOOK_SECRET")?;
    let endpoint = WebhookEndpoint::new(secret, enqueue)?;
    Ok(Router::new().route("/stripe/webhook", endpoint.route()))
}
```

The handler verifies the original request bytes against `Stripe-Signature`
with a five-minute timestamp window, then parses the snapshot envelope.
Unknown event types reach your callback as `WebhookEvent::Other`.
`Cashier::webhook()` and `post(webhook_handler)` require an
`Extension<WebhookEndpoint>`. The `endpoint.route()` method installs it.

| Result | HTTP status |
| --- | --- |
| Callback accepted the event | 200 |
| Invalid signature or snapshot envelope | 400 |
| Callback failed | 500 |
| Endpoint configuration unavailable | 503 |

### Application responsibilities

- Deduplicate by `WebhookPayload::id` and return `Ok(())` only after
  durably recording or enqueuing the event. Stripe can retry deliveries.
  Use a synchronized server clock for signature verification. Thin events
  need a separate endpoint. See the
  [webhook API and delivery notes](../../extensions/rf-cashier/src/webhook.rs).
- Persist customer and subscription IDs. The subscription lookup and
  creation hooks need application database integration. Implement
  `Billable` explicitly or call the builders directly.
- Outbound billing calls require Stripe credentials. The webhook tests
  use local Axum requests and verify signatures, callback delivery and
  failure handling without a Stripe account.
- If an invoice operation fails after draft creation, inspect the draft in
  Stripe before retrying.

## rf-mcp — Model Context Protocol server

**Tier:** beta · [Source](../../extensions/rf-mcp)

Exposes a [Model Context Protocol](https://modelcontextprotocol.io/) server that
AI assistants (Claude, etc.) can connect to in order to call your application's
tools, read resources, and use prompt templates. Transport is stdio (JSON-RPC over
stdin/stdout), which is the standard MCP transport for local tool servers.

**What actually works:**

- `ToolRegistry` — register async handlers that accept `serde_json::Value` and
  return `McpResult<serde_json::Value>`
- `ResourceRegistry` — register URI-template handlers that serve text or binary
  content
- `PromptRegistry` — register named prompt templates with argument interpolation
- `McpServer` — dispatches `initialize`, `tools/list`, `tools/call`,
  `resources/list`, `resources/read`, `prompts/list`, `prompts/get` JSON-RPC
  methods per the MCP spec
- `StdioTransport` — reads newline-delimited JSON from stdin, writes to stdout
- `Mcp` facade with `Mcp::tool()`, `Mcp::resource()`, `Mcp::prompt()`,
  `Mcp::serve().await`

**Limitations / gaps:**

- Only stdio transport is implemented; HTTP/SSE transport (needed for remote
  servers) is not present.
- No integration test in CI against a real MCP client; conformance with the
  latest MCP spec revision is unverified.
- `Mcp::tool()` in the facade signature differs from the lib.rs doc-comment
  example (which showed a closure argument) — the real API uses a builder
  chain: `Mcp::tool("name").description("...").handler(|input| async { ... })`.

**Usage:**

```toml
[dependencies]
rf-mcp = { path = "../RustForge/extensions/rf-mcp" }
```

```rust
use rf_mcp::{Mcp, McpResult};

#[tokio::main]
async fn main() -> McpResult<()> {
    // Register a tool
    Mcp::tool("greet")
        .description("Return a greeting")
        .handler(|input| {
            Box::pin(async move {
                let name = input["name"].as_str().unwrap_or("World");
                Ok(serde_json::json!({ "greeting": format!("Hello, {name}!") }))
            })
        })
        .register();

    // Start stdio MCP server (blocks until stdin closes)
    Mcp::serve().await
}
```

---

## rf-nightwatch — Application monitoring and alerting

**Tier:** beta · [Source](../../extensions/rf-nightwatch)

A Laravel-Nightwatch-inspired monitoring layer. Provides health checks, metrics
recording (counter / gauge / histogram backed by the `metrics` crate), alert
rules, an event recorder, and an axum router that exposes a `/health` JSON
endpoint and a basic dashboard.

**What actually works:**

- `CheckRegistry` — register async health checks; `Nightwatch::run_checks().await`
  returns `Vec<(String, CheckResult)>`; `Nightwatch::is_healthy().await` returns
  `bool`
- `CheckResult::pass()`, `CheckResult::warn()`, `CheckResult::fail()` constructors
- `MetricsRegistry` — `Nightwatch::counter("name").increment()`,
  `Nightwatch::gauge("name").set(f64)`,
  `Nightwatch::histogram("name").record(f64)`
- `AlertRegistry` — `Nightwatch::alert("name")` returns an `AlertBuilder` for
  condition-based alerting
- `Monitor` / `Recorder` for event recording
- `nightwatch_routes()` returns an `axum::Router` you can nest into your app
- `Nightwatch::serve("0.0.0.0:9090").await` runs a standalone monitoring server

**Limitations / gaps:**

- Alert notification delivery (email, Slack, etc.) is defined in the type
  structure but no transport backend is wired in; calling `.notify()` records
  the alert rule but does not actually send a notification.
- Dashboard HTML is minimal; no live auto-refresh.
- Metrics are recorded via the `metrics` crate facade but there is no Prometheus
  exporter endpoint bundled — use `rf-metrics` (stable) for that.
- No CI integration test; all paths require a running service to exercise.

**Usage:**

```toml
[dependencies]
rf-nightwatch = { path = "../RustForge/extensions/rf-nightwatch" }
```

```rust
use rf_nightwatch::{Nightwatch, CheckResult};
use axum::Router;

// Replace these example checks with real probes.
Nightwatch::check("database", || async {
    CheckResult::pass("Connected")
}).register();

Nightwatch::check("cache", || async {
    CheckResult::pass("Redis available")
}).register();

// Embed in your existing app
let app = Router::new()
    .nest("/nightwatch", Nightwatch::router())
    // ... your other routes
    ;

// — or run a dedicated monitoring server —
// Nightwatch::serve("0.0.0.0:9090").await.unwrap();
```

---

## Related pages

- [Features](Features.md)
- [Workspace tiers](../TIERS.md)
- [Downstream dependencies](../RELEASING.md)
- [Installation](Installation.md)
