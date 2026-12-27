//! Axum request tracking. The default capture policy records route templates,
//! transport peers, timings and status codes. Raw URLs, request bodies, query
//! parameters and headers may contain credentials and are excluded.

use crate::watchers::request::{RequestInfo, RequestWatcher};
use crate::{Telescope, TelescopeMiddleware};
use axum::{
    extract::{ConnectInfo, MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};
use tower::{Layer, Service};
use uuid::Uuid;

#[derive(Clone)]
pub struct RequestTracker {
    pub request_id: String,
    pub started_at: Instant,
}

struct Pending {
    watcher: RequestWatcher,
    #[cfg(feature = "distributed-pulse")]
    pulse: Option<(crate::pulse::Pulse, String)>,
    info: RequestInfo,
    started_at: Instant,
}

impl Pending {
    fn start(telescope: &Telescope, request: &mut Request) -> Option<Self> {
        if !telescope.is_enabled() || !telescope.config.watch_requests {
            return None;
        }
        let started_at = Instant::now();
        let route = request
            .extensions()
            .get::<MatchedPath>()
            .map_or("<unmatched>", MatchedPath::as_str);
        let address = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map_or_else(|| "unknown".to_owned(), |peer| peer.0.ip().to_string());
        let info = RequestInfo::new(request.method().as_str(), route, address);
        #[cfg(feature = "distributed-pulse")]
        let pulse = telescope
            .pulse
            .clone()
            .map(|pulse| (pulse, route.to_owned()));
        request.extensions_mut().insert(RequestTracker {
            request_id: Uuid::new_v4().to_string(),
            started_at,
        });
        Some(Self {
            watcher: RequestWatcher::new(telescope.storage().clone()),
            #[cfg(feature = "distributed-pulse")]
            pulse,
            info,
            started_at,
        })
    }

    async fn finish(self, status: u16) {
        let elapsed = self.started_at.elapsed();
        #[cfg(feature = "distributed-pulse")]
        if let Some((pulse, route)) = self.pulse {
            pulse
                .request(&route, elapsed.as_secs_f64() * 1000.0, status)
                .await;
        }
        let info = self
            .info
            .with_status(status)
            .with_duration(elapsed.as_millis() as u64);
        self.watcher.record(info).await;
    }
}

/// Adapter for applications using Axum's `middleware::from_fn`.
pub async fn track_request(
    telescope: Telescope,
) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send>> + Clone {
    move |mut request: Request, next: Next| {
        let pending = Pending::start(&telescope, &mut request);
        Box::pin(async move {
            let response = next.run(request).await;
            if let Some(pending) = pending {
                pending.finish(response.status().as_u16()).await;
            }
            response
        })
    }
}

/// Use with `router.layer(telescope_layer(telescope))` after defining routes.
pub fn telescope_layer(telescope: Telescope) -> TelescopeMiddleware {
    telescope.middleware()
}

impl<S> Layer<S> for TelescopeMiddleware {
    type Service = TelescopeService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TelescopeService {
            inner,
            telescope: self.telescope.clone(),
        }
    }
}

#[derive(Clone)]
pub struct TelescopeService<S> {
    inner: S,
    telescope: Telescope,
}

impl<S> Service<Request> for TelescopeService<S>
where
    S: Service<Request, Response = Response>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        let pending = Pending::start(&self.telescope, &mut request);
        let future = self.inner.call(request);
        Box::pin(async move {
            let result = future.await;
            if let Some(pending) = pending {
                let status = result
                    .as_ref()
                    .map_or(500, |response| response.status().as_u16());
                pending.finish(status).await;
            }
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EntryType;
    use axum::{body::Body, http::StatusCode, routing::get, Extension, Router};
    use tower::ServiceExt;

    #[tokio::test]
    async fn layer_tracks_success_and_error_without_capturing_credentials() {
        let telescope = Telescope::new()
            .enabled_in_production(true)
            .watch_requests();
        let app = Router::new()
            .route(
                "/token/{value}",
                get(|Extension(tracker): Extension<RequestTracker>| async move {
                    assert!(Uuid::try_parse(&tracker.request_id).is_ok());
                    StatusCode::NO_CONTENT
                }),
            )
            .route(
                "/error",
                get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .layer(telescope_layer(telescope.clone()));
        for (path, status) in [
            ("/token/private-path?key=private-query", 204),
            ("/error", 500),
        ] {
            let request = Request::get(path)
                .header("authorization", "Bearer private-token")
                .header("cookie", "session=private-cookie")
                .header("x-forwarded-for", "203.0.113.25")
                .extension(ConnectInfo("127.0.0.1:5001".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
        let entries = telescope.storage().by_type(EntryType::Request).await;
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.content["status"] == 500));
        let success = entries.iter().find(|e| e.content["status"] == 204).unwrap();
        assert_eq!(success.content["path"], "/token/{value}");
        assert_eq!(success.content["ip_address"], "127.0.0.1");
        assert!(!serde_json::to_string(&entries)
            .unwrap()
            .contains("private-"));
    }

    #[tokio::test]
    async fn watching_is_opt_in_and_both_layer_adapters_work() {
        let telescope = Telescope::new().enabled_in_production(true);
        let empty = Request::get("/").body(Body::empty()).unwrap();
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(telescope.middleware());
        assert_eq!(app.oneshot(empty).await.unwrap().status(), 200);
        assert_eq!(telescope.storage().count(None).await, 0);
        let enabled = telescope.watch_requests();
        let adapter = track_request(enabled.clone()).await;
        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(adapter));
        app.oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(enabled.storage().count(None).await, 1);
    }
}
