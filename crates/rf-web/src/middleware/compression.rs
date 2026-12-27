//! Compression middleware

use axum::{
    body::HttpBody,
    http::{header, Response},
};
use tower_http::compression::{
    predicate::{DefaultPredicate, Predicate},
    CompressionLayer,
};

/// Create compression layer
///
/// Use Tower's default predicate for gzip, brotli and deflate. For
/// applications serving progressive responses use [`streaming_compression_layer`].
///
/// # Example
///
/// ```rust,no_run
/// use rf_web::compression_layer;
/// use axum::Router;
///
/// let app: Router = Router::new()
///     .layer(compression_layer());
/// ```
pub fn compression_layer() -> CompressionLayer {
    CompressionLayer::new().gzip(true).br(true).deflate(true)
}

#[derive(Clone, Copy)]
struct BufferedResponse;

impl Predicate for BufferedResponse {
    fn should_compress<B: HttpBody>(&self, response: &Response<B>) -> bool {
        // Compressors can buffer an entire sequence of small frames. A
        // producer waiting for an acknowledgement would then deadlock with
        // a client waiting for its first chunk. A Content-Length header
        // alone does not mean the body is buffered (e.g. file downloads).
        let headers = response.headers();
        response.body().size_hint().exact().is_some()
            && !headers.contains_key(header::TRAILER)
            && !headers.contains_key(header::CONTENT_DISPOSITION)
            && headers.get_all(header::CACHE_CONTROL).iter().all(|value| {
                value.to_str().is_ok_and(|directives| {
                    !directives
                        .split(',')
                        .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
                })
            })
    }
}

/// Standard application layer. Preserve incremental delivery for streams of
/// unknown length, responses with trailers, and file attachments. Honor
/// `Cache-Control: no-transform` even when the client accepts compression.
pub fn streaming_compression_layer() -> CompressionLayer<impl Predicate> {
    compression_layer().compress_when(DefaultPredicate::new().and(BufferedResponse))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_compression_layer_works() {
        let app = Router::new()
            .route("/test", get(|| async { "OK" }))
            .layer(compression_layer());

        let request = Request::builder()
            .uri("/test")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_large_response_compression() {
        let large_body = "x".repeat(2048); // > 1KB
        let app = Router::new()
            .route("/large", get(|| async move { large_body.clone() }))
            .layer(compression_layer());

        let request = Request::builder()
            .uri("/large")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
    }

    #[tokio::test]
    async fn application_compresses_buffered_text_and_respects_progressive_delivery() {
        let routes = Router::new()
            .route("/text", get(|| async { "a".repeat(2048) }))
            .route(
                "/private",
                get(|| async {
                    Response::builder()
                        .header(header::CACHE_CONTROL, "private")
                        .header(header::CACHE_CONTROL, "max-age=0, No-Transform")
                        .body(Body::from("x".repeat(2048)))
                        .unwrap()
                }),
            )
            .route(
                "/download",
                get(|| async {
                    (
                        [(header::CONTENT_DISPOSITION, "attachment")],
                        "x".repeat(2048),
                    )
                }),
            )
            .route(
                "/stream",
                get(|| async {
                    Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
                        "x".repeat(2048),
                    )]))
                }),
            );
        let app = crate::RouterBuilder::new().merge(routes).build();
        for uri in ["/text", "/private", "/download", "/stream"] {
            let request = Request::builder()
                .uri(uri)
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            if uri == "/text" {
                assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
            } else {
                assert!(
                    !response.headers().contains_key(header::CONTENT_ENCODING),
                    "{uri}"
                );
                let data = axum::body::to_bytes(response.into_body(), 2048)
                    .await
                    .unwrap();
                assert_eq!(data.len(), 2048);
            }
        }
    }
}
