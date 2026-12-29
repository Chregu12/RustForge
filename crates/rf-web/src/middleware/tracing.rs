//! Tracing middleware for request/response logging

use axum::{extract::MatchedPath, http::Request};
use rf_core::RequestContext;
use tower_http::classify::ServerErrorsAsFailures;
use tower_http::trace::{DefaultOnResponse, TraceLayer};
use tracing::Level;

type RequestSpan = fn(&Request<axum::body::Body>) -> tracing::Span;

fn request_span(request: &Request<axum::body::Body>) -> tracing::Span {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let trace_id = request
        .extensions()
        .get::<RequestContext>()
        .map(|ctx| ctx.trace_id());
    tracing::info_span!("http.request", method = %request.method(), route, trace_id)
}

/// Create tracing middleware layer
///
/// Logs the HTTP method, matched route, trace ID, response status and latency.
///
/// # Example
///
/// ```rust,no_run
/// use rf_web::tracing_layer;
/// use axum::Router;
///
/// let app: Router = Router::new()
///     .layer(tracing_layer());
/// ```
pub fn tracing_layer(
) -> TraceLayer<tower_http::classify::SharedClassifier<ServerErrorsAsFailures>, RequestSpan> {
    TraceLayer::new_for_http()
        .make_span_with(request_span as RequestSpan)
        .on_response(DefaultOnResponse::new().level(Level::INFO))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_tracing_layer_works() {
        let app = Router::new()
            .route("/test", get(|| async { "OK" }))
            .layer(tracing_layer());

        let request = Request::builder().uri("/test").body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }
}
