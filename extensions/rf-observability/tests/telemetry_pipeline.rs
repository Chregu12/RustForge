//! The test owns the process-wide subscriber and a loopback OTLP/gRPC collector.
use axum::{
    body::{to_bytes, Body},
    http::Request,
    middleware,
    routing::get,
    Router,
};
use opentelemetry::{
    global,
    trace::{TraceContextExt, Tracer},
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    trace_service_server::{TraceService, TraceServiceServer},
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use rf_observability::{
    init_telemetry, shutdown_telemetry, tracing_middleware::current_trace_id, OtelConfig,
    TracingMiddleware, METRICS,
};
use std::time::Duration;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{transport::Server, Response, Status};
use tower::ServiceExt;

struct Collector(mpsc::UnboundedSender<ExportTraceServiceRequest>);

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.0
            .send(request.into_inner())
            .map_err(|_| Status::unavailable("collector closed"))?;
        Ok(Response::new(ExportTraceServiceResponse::default()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_telemetry_installs_real_global_tracer_and_records_spans() {
    // This integration binary has a single test and owns its subscriber.
    std::env::set_var("RUST_LOG", "info");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = OtelConfig {
        endpoint: format!("http://{}", listener.local_addr().unwrap()),
        timeout_seconds: 3,
        ..Default::default()
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let collector = tokio::spawn(
        Server::builder()
            .add_service(TraceServiceServer::new(Collector(tx)))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = stopped.await;
            }),
    );

    // A bad configuration must not install a partial global subscriber.
    assert!(init_telemetry(&OtelConfig {
        use_tls: true,
        ..config.clone()
    })
    .is_err());
    let mut invalid = config.clone();
    invalid.batch_config.max_queue_size = 0;
    assert!(init_telemetry(&invalid).is_err());
    init_telemetry(&config).unwrap();
    init_telemetry(&config).unwrap();

    global::tracer("telemetry-probe").in_span("probe-span", |cx| {
        let span = cx.span();
        assert!(span.span_context().is_valid());
        assert!(span.span_context().is_sampled());
    });

    let waiting = Router::new()
        .route("/pending", get(std::future::pending::<()>))
        .layer(middleware::from_fn(TracingMiddleware::middleware));
    let pending_request = waiting.oneshot(
        Request::builder()
            .uri("/pending")
            .body(Body::empty())
            .unwrap(),
    );
    let mut pending_request = Box::pin(pending_request);
    assert!(matches!(
        std::future::poll_fn(|cx| {
            use std::{future::Future, task::Poll};
            Poll::Ready(pending_request.as_mut().poll(cx))
        })
        .await,
        std::task::Poll::Pending
    ));
    assert_eq!(METRICS.http_requests_in_flight.get(), 1);
    drop(pending_request);
    assert_eq!(METRICS.http_requests_in_flight.get(), 0);

    let app = Router::new()
        .route("/users/{id}", get(|| async { current_trace_id().unwrap() }))
        .layer(middleware::from_fn(TracingMiddleware::middleware));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/users/4321?private=abc")
                .header(
                    "traceparent",
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap(),
        "0af7651916cd43dd8448eb211c80319c"
    );
    assert_eq!(METRICS.http_requests_in_flight.get(), 0);
    assert_eq!(
        METRICS
            .http_requests_total
            .with_label_values(&["GET", "/users/{id}", "200"])
            .get(),
        1
    );

    timeout(Duration::from_secs(10), shutdown_telemetry())
        .await
        .unwrap()
        .unwrap();
    shutdown_telemetry().await.unwrap();
    let mut seen_probe = false;
    let mut seen_http = false;
    timeout(Duration::from_secs(5), async {
        while !(seen_probe && seen_http) {
            let batch = rx
                .recv()
                .await
                .expect("collector closed before receiving both spans");
            for span in batch
                .resource_spans
                .into_iter()
                .flat_map(|r| r.scope_spans)
                .flat_map(|s| s.spans)
            {
                if span.name == "probe-span" {
                    seen_probe = true;
                }
                if span.name == "http.request" && !span.parent_span_id.is_empty() {
                    assert_eq!(
                        span.parent_span_id,
                        [0xb7, 0xad, 0x6b, 0x71, 0x69, 0x20, 0x33, 0x31]
                    );
                    let attributes = format!("{:?}", span.attributes);
                    assert!(attributes.contains("/users/{id}"));
                    assert!(!attributes.contains("4321"));
                    assert!(!attributes.contains("private=abc"));
                    seen_http = true;
                }
            }
        }
    })
    .await
    .expect("OTLP exporter did not flush both spans");
    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), collector)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
