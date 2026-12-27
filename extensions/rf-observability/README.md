# RustForge observability

This beta extension sends traces to an OTLP/gRPC collector, records
Prometheus metrics and installs a tracing subscriber. Initialize it once
inside Tokio, before serving requests. Drain requests before shutting it
down. A process can install only one global tracing subscriber.

## Axum application

The example uses Axum 0.8, Tokio with its macros and signal features, and
`anyhow`. With the default configuration a collector listens separately on
`http://localhost:4317`. Set `OTEL_ENABLED=false` to run with logging alone.

```rust,no_run
use axum::{middleware, routing::get, Router};
use rf_observability::{
    init_observability, shutdown_observability, ObservabilityConfig,
    SpanBuilder, TracingMiddleware,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    init_observability(ObservabilityConfig::from_env()).await?;

    let app = Router::new()
        .route("/orders/{id}", get(|| async {
            SpanBuilder::new("order.load")
                .with_bool_attribute("cache.hit", false)
                .in_span(async { "order" })
                .await
        }))
        .layer(middleware::from_fn(TracingMiddleware::middleware));

    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await;
    shutdown_observability().await?;
    result?;
    Ok(())
}
```

The HTTP middleware uses the W3C trace parent when one is present. It labels
requests with the matched route, such as `/orders/{id}`, and uses `unmatched`
for missing routes and `OTHER` for unknown methods. It records the numeric
status code and flags server errors. The in-flight gauge covers handler
execution, including cancellation. It ends when the handler returns its
response, before the client consumes the response body.

Use `tracing_middleware::current_trace_id()` and `current_span_id()` inside
a span for correlation. They return `None` outside an instrumented span.
Use `SpanBuilder::in_span_sync` for synchronous work. Keep credentials,
request bodies, URLs with query parameters and user identifiers out of
custom labels, attributes and logs.

## Configuration

`ObservabilityConfig::from_env()` reads the following variables. For
programmatic settings, construct the same config and change its fields
before calling `init_observability`.

| Variable | Default | Effect |
| --- | --- | --- |
| `OTEL_ENABLED` | `true` | Install the OTLP exporter with the logging subscriber. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `http://localhost:4317` | gRPC collector origin. Plain HTTP is limited to loopback. HTTPS defaults to WebPKI roots. |
| `OTEL_EXPORTER_OTLP_TLS` | `false` | Require an HTTPS endpoint when true. |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | Ratio for root traces. Parent sampling decisions propagate to their children. |
| `OTEL_SERVICE_NAME` | `rustforge` | Value of the resource attribute `service.name`. |
| `ENVIRONMENT` | `development` | Value of `deployment.environment.name`. |
| `RUST_LOG` | `info` | Filter both logs and spans. Keep info spans enabled for this middleware. |
| `LOG_JSON` | `false` | Write JSON logs. |
| `PROMETHEUS_ENABLED` | `true` | Initialize the default registry on startup. Accessing `METRICS` also initializes it. |
| `PROMETHEUS_ENDPOINT` | `/metrics` | Suggested path for a separately mounted scrape handler. |

Remote collectors require verified HTTP/2 over TLS 1.3 with pure ML-KEM-768.
Use `init_telemetry_with_private_roots` to supply a private CA bundle.
The default exporter timeout is ten seconds. Programmatic batching
settings control queue capacity, delay and batch size. The first
successful initialization owns the settings for the process lifetime.
A successful startup does not establish connectivity to the collector.
Run a test request and verify its arrival before rollout. Shutdown flushes
pending spans. Repeated shutdown calls are safe. Restart the process to
install a new subscriber.

## Metrics and health checks

`METRICS` registers collectors in the default Prometheus registry. Mount
a restricted scrape endpoint using `rf-metrics` or `prometheus::gather()`.
The extension does not expose HTTP endpoints by itself. The HTTP series
are `rustforge_http_requests_total`, `rustforge_http_request_duration_seconds`
and `rustforge_http_requests_in_flight`. The `record_command`,
`record_cache_hit` and `record_cache_miss` helpers accept stable labels.

Use `rf-health` for readiness and liveness routes. The local
`HealthCheckRegistry` is available for applications implementing
`HealthCheckProvider` and producing their own `HealthStatusReport`.

## Verify the pipeline

Run `cargo test --locked -p rf-observability` from the workspace root.
The integration test starts a local OTLP/gRPC receiver, sends Axum
requests and verifies the exported resource, parent IDs, typed span
attributes, HTTP labels and shutdown on a single-thread Tokio runtime.
