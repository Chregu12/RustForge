//! Real OTLP/gRPC export to a loopback collector. This test runs in a dedicated
//! process because the OpenTelemetry provider and subscriber are process-global.

use axum::{
    body::{to_bytes, Body},
    http::Request,
    middleware,
    routing::get,
    Router,
};
use opentelemetry_proto::tonic::{
    collector::trace::v1::{
        trace_service_server::{TraceService, TraceServiceServer},
        ExportTraceServiceRequest, ExportTraceServiceResponse,
    },
    common::v1::any_value::Value,
    trace::v1::Span,
};
use rf_observability::{
    tracing_middleware::current_trace_id, SpanBuilder, TracingMiddleware, METRICS,
};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_stream::wrappers::TcpListenerStream;
use tower::ServiceExt;

struct Collector(mpsc::UnboundedSender<Span>);

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        for resource in request.into_inner().resource_spans {
            let labels = &resource.resource.as_ref().unwrap().attributes;
            for (key, expected) in [
                ("service.name", "order-test"),
                ("deployment.environment.name", "ci"),
            ] {
                assert!(labels.iter().any(|label| label.key == key
                    && label.value.as_ref().and_then(|v| v.value.as_ref())
                        == Some(&Value::StringValue(expected.into()))));
            }
            for scope in resource.scope_spans {
                for span in scope.spans {
                    self.0.send(span).unwrap();
                }
            }
        }
        Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
    }
}

use opentelemetry::global;
use opentelemetry::trace::{TraceContextExt, Tracer};

use rf_observability::OtelConfig;

#[tokio::test]
async fn init_telemetry_installs_real_global_tracer_and_records_spans() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TraceServiceServer::new(Collector(tx)))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let config = OtelConfig {
        enabled: true,
        endpoint: format!("http://{address}"),
        use_tls: false,
        sample_rate: 1.0,
        timeout_seconds: 3,
        batch_config: Default::default(),
    };

    // Invalid settings must leave the process free to retry initialization.
    let mut invalid = config.clone();
    invalid.batch_config.max_export_batch_size = 0;
    assert!(rf_observability::init_telemetry(&invalid).is_err());
    invalid = config.clone();
    invalid.use_tls = true;
    assert!(rf_observability::init_telemetry(&invalid).is_err());
    rf_observability::shutdown_telemetry().await.unwrap();
    rf_observability::init_observability(rf_observability::ObservabilityConfig {
        otel: config.clone(),
        service_name: "order-test".into(),
        environment: "ci".into(),
        log_json: true,
        ..Default::default()
    })
    .await
    .unwrap();
    rf_observability::init_telemetry(&config).expect("init_telemetry should build a real pipeline");

    // The global provider must now be the real SDK provider: a tracer obtained
    // from it produces spans with a valid (sampled, non-empty) span context.
    let tracer = global::tracer("telemetry-pipeline-probe");

    let recorded_valid = tracer.in_span("probe-span", |cx| {
        let span_ctx = cx.span().span_context().clone();
        // A no-op tracer returns an invalid/empty span context; a real SDK
        // tracer with a ratio(1.0) sampler always yields a valid one.
        assert!(
            span_ctx.is_valid(),
            "expected a valid span context from a real installed tracer provider"
        );
        assert!(
            span_ctx.is_sampled(),
            "span should be sampled with sample_rate = 1.0"
        );
        assert_ne!(
            span_ctx.trace_id(),
            opentelemetry::trace::TraceId::INVALID,
            "trace id must be non-zero for a real tracer"
        );
        assert_ne!(
            span_ctx.span_id(),
            opentelemetry::trace::SpanId::INVALID,
            "span id must be non-zero for a real tracer"
        );
        span_ctx.is_valid()
    });

    assert!(recorded_valid, "a real span should have been recorded");

    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let app = Router::new()
        .route(
            "/orders/{id}",
            get(|| async {
                SpanBuilder::new("order.load")
                    .with_int_attribute("order.lines", 3)
                    .in_span(async {
                        tokio::task::yield_now().await;
                        SpanBuilder::new("order.decode")
                            .with_bool_attribute("cache.hit", true)
                            .in_span_sync(|| current_trace_id().expect("request span"))
                    })
                    .await
            }),
        )
        .route(
            "/error",
            get(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        )
        .route(
            "/pending",
            get(move || async move {
                signal.notify_one();
                std::future::pending::<String>().await
            }),
        )
        .fallback(|| async { axum::http::StatusCode::NOT_FOUND })
        .layer(middleware::from_fn(TracingMiddleware::middleware));
    let request = Request::builder()
        .uri("/orders/private-id?filter=private-query")
        .header(
            "traceparent",
            "00-11111111111111111111111111111111-2222222222222222-01",
        )
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(
        to_bytes(response.into_body(), 64).await.unwrap(),
        "11111111111111111111111111111111"
    );
    assert_eq!(
        METRICS
            .http_requests_total
            .with_label_values(&["GET", "/orders/{id}", "200"])
            .get(),
        1
    );
    let unhandled = Request::builder()
        .uri("/unknown/private-id")
        .method("CUSTOM")
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(unhandled).await.unwrap();
    assert_eq!(
        METRICS
            .http_requests_total
            .with_label_values(&["OTHER", "unmatched", "404"])
            .get(),
        1
    );

    let failed = Request::builder()
        .uri("/error")
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(failed).await.unwrap();
    let pending = Request::builder()
        .uri("/pending")
        .body(Body::empty())
        .unwrap();
    let task = tokio::spawn(app.oneshot(pending));
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    assert_eq!(METRICS.http_requests_in_flight.get(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(METRICS.http_requests_in_flight.get(), 0);

    // A blocking provider shutdown on this single-thread runtime would prevent export.
    timeout(
        Duration::from_secs(8),
        rf_observability::shutdown_telemetry(),
    )
    .await
    .unwrap()
    .unwrap();
    rf_observability::shutdown_telemetry().await.unwrap();
    let spans = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(spans.iter().any(|span| span.name == "probe-span"));
    assert!(spans
        .iter()
        .any(|span| span.status.as_ref().is_some_and(|status| status.code
            == opentelemetry_proto::tonic::trace::v1::status::StatusCode::Error as i32)));
    let order = spans
        .iter()
        .find(|span| span.trace_id.as_slice() == [0x11; 16] && span.name == "http.server")
        .expect("missing HTTP server span");
    assert_eq!(order.parent_span_id.as_slice(), [0x22; 8]);
    assert_eq!(
        order.kind,
        opentelemetry_proto::tonic::trace::v1::span::SpanKind::Server as i32
    );
    let field = |span: &Span, key: &str| {
        span.attributes
            .iter()
            .find(|a| a.key == key)
            .and_then(|a| a.value.as_ref()?.value.clone())
    };
    assert_eq!(
        field(order, "http.route"),
        Some(Value::StringValue("/orders/{id}".into()))
    );
    assert_eq!(
        field(order, "http.response.status_code"),
        Some(Value::IntValue(200))
    );
    let load = spans.iter().find(|s| s.name == "order.load").unwrap();
    let decode = spans.iter().find(|s| s.name == "order.decode").unwrap();
    assert_eq!(load.parent_span_id, order.span_id);
    assert_eq!(decode.parent_span_id, load.span_id);
    assert_eq!(field(load, "order.lines"), Some(Value::IntValue(3)));
    assert_eq!(field(decode, "cache.hit"), Some(Value::BoolValue(true)));
    assert!(!format!("{spans:?}").contains("private-"));
    server.abort();
}
