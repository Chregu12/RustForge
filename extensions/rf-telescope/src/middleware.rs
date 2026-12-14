//! Middleware for HTTP request tracking

use crate::watchers::request::{RequestInfo, RequestWatcher};
use crate::Telescope;
use axum::{
    extract::{MatchedPath, Request, State},
    http::Method,
    middleware::{self, FromFnLayer, Next},
    response::Response,
};
use std::{future::Future, pin::Pin, time::Instant};

/// Extension for storing request tracking information
#[derive(Clone)]
pub struct RequestTracker {
    pub request_id: String,
    pub started_at: Instant,
}

type TrackingFuture = Pin<Box<dyn Future<Output = Response> + Send>>;
type TrackingFn = fn(State<Telescope>, Request, Next) -> TrackingFuture;

/// Middleware function to track HTTP requests with Telescope
pub async fn track_request(
    telescope: Telescope,
) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send>> + Clone {
    move |req, next| Box::pin(track_request_impl(telescope.clone(), req, next))
}

async fn track_request_impl(telescope: Telescope, req: Request, next: Next) -> Response {
    if !telescope.is_enabled() || !telescope.config.watch_requests {
        return next.run(req).await;
    }

    let started_at = Instant::now();
    let method = match *req.method() {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "OTHER",
    };
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str);
    let info = RequestInfo::new(method, path, "unknown");

    let response = next.run(req).await;
    let duration_ms = started_at.elapsed().as_millis() as u64;
    let info = info
        .with_status(response.status().as_u16())
        .with_duration(duration_ms);
    RequestWatcher::new(telescope.storage().clone())
        .record(info)
        .await;

    response
}

fn track_request_with_state(
    State(telescope): State<Telescope>,
    req: Request,
    next: Next,
) -> TrackingFuture {
    Box::pin(track_request_impl(telescope, req, next))
}

/// Add Telescope request tracking using `Router::layer` after registering routes.
///
/// Entries record the matched route template (or `unmatched`), standard HTTP
/// method, response status, and timing. Custom HTTP methods are recorded as
/// `OTHER`.
pub fn telescope_layer(
    telescope: Telescope,
) -> FromFnLayer<TrackingFn, Telescope, (State<Telescope>, Request)> {
    middleware::from_fn_with_state(telescope, track_request_with_state as TrackingFn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryType;
    use axum::{
        body::{to_bytes, Body},
        http::{header, StatusCode},
        routing::{any, get},
        Router,
    };
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn router(telescope: Telescope) -> Router {
        Router::new()
            .route("/users/{id}", any(|| async { "Hello, World!" }))
            .route(
                "/error",
                get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "Error") }),
            )
            .layer(telescope_layer(telescope))
    }

    #[tokio::test]
    async fn records_requests_with_safe_metadata_and_preserves_responses() {
        let telescope = Telescope::new().watch_requests();
        let app = router(telescope.clone());
        let request = Request::builder()
            .uri("/users/private-id?token=secret-query")
            .header(header::AUTHORIZATION, "Bearer secret-auth")
            .header(header::COOKIE, "session=secret-cookie")
            .header("x-forwarded-for", "192.0.2.1")
            .body(Body::from("secret-body"))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 64).await.unwrap(),
            "Hello, World!"
        );

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/error")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(to_bytes(response.into_body(), 64).await.unwrap(), "Error");

        let entries = telescope.storage().by_type(EntryType::Request).await;
        assert_eq!(entries.len(), 2);
        let success = &entries
            .iter()
            .find(|entry| entry.content["status"] == 200)
            .unwrap()
            .content;
        assert_eq!(success["method"], "GET");
        assert_eq!(success["path"], "/users/{id}");
        assert_eq!(success["headers"], json!({}));
        assert_eq!(success["query_params"], json!({}));
        assert_eq!(success["ip_address"], "unknown");
        assert!(success["user_id"].is_null());
        assert!(success["session_id"].is_null());
        assert!(success["duration_ms"].is_u64());
        assert!(!success.to_string().contains("secret"));
        assert!(!success.to_string().contains("private-id"));
        assert!(entries
            .iter()
            .any(|entry| { entry.content["status"] == 500 && entry.content["path"] == "/error" }));
    }

    #[tokio::test]
    async fn does_not_record_when_telescope_or_request_watching_is_disabled() {
        let mut disabled = Telescope::new().watch_requests();
        Arc::make_mut(&mut disabled.config).enabled = false;
        for telescope in [Telescope::new(), disabled] {
            let response = router(telescope.clone())
                .oneshot(
                    Request::builder()
                        .uri("/users/42")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(telescope.storage().all().await.is_empty());
        }
    }

    #[tokio::test]
    async fn records_unmatched_paths_and_custom_methods_without_raw_values() {
        let telescope = Telescope::new().watch_requests();
        let response = router(telescope.clone())
            .oneshot(
                Request::builder()
                    .method("PRIVATE-METHOD")
                    .uri("/missing/private-id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let entries = telescope.storage().by_type(EntryType::Request).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content["method"], "OTHER");
        assert_eq!(entries[0].content["path"], "unmatched");
        assert_eq!(entries[0].content["status"], 404);
    }
}
