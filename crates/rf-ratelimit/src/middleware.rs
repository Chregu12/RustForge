//! Axum middleware for rate limiting

use crate::{LimitResult, RateLimiter};
use axum::{
    extract::Request,
    http::{HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

/// Rate limit middleware layer
///
/// # Default key extractor
///
/// The TCP peer from `ConnectInfo<SocketAddr>` identifies a direct client.
/// RustForge's `Application::serve` supplies it. When serving Axum yourself,
/// use `.into_make_service_with_connect_info::<SocketAddr>()`. Without a
/// transport address requests share the `"unknown"` bucket.
///
/// Forwarded headers are ignored unless you call
/// [`RateLimitLayer::with_trusted_proxies`]. Use
/// [`RateLimitLayer::with_key_extractor`] for another identity such as an
/// authenticated account ID.
///
/// # Example
///
/// ```no_run
/// use rf_ratelimit::*;
/// use std::sync::Arc;
/// use axum::{Router, routing::get};
///
/// async fn get_users() -> &'static str { "users" }
/// let config = RateLimitConfig::per_minute(60);
/// let limiter = Arc::new(MemoryRateLimiter::new(config));
/// let layer = RateLimitLayer::new(limiter).fail_closed();
///
/// let app: Router = Router::new()
///     .route("/api/users", get(get_users))
///     .layer(axum::middleware::from_fn(move |req, next| {
///         layer.clone().handle(req, next)
///     }));
/// ```
#[derive(Clone)]
pub struct RateLimitLayer {
    limiter: Arc<dyn RateLimiter>,
    key_extractor: Arc<dyn Fn(&Request) -> String + Send + Sync>,
    fail_closed: bool,
}

fn peer_address(request: &Request) -> Option<IpAddr> {
    request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|peer| peer.ip().to_canonical())
}

fn peer_key(peer: Option<IpAddr>) -> String {
    match peer {
        Some(ip) => ip.to_string(),
        None => {
            tracing::warn!("No ConnectInfo<SocketAddr> available, sharing one rate-limit bucket");
            "unknown".into()
        }
    }
}

impl RateLimitLayer {
    /// Limit by direct peer address. By default, limiter errors are logged and
    /// the request continues. Use [`Self::fail_closed`] on protected routes.
    pub fn new(limiter: Arc<dyn RateLimiter>) -> Self {
        Self {
            limiter,
            key_extractor: Arc::new(|req| peer_key(peer_address(req))),
            fail_closed: false,
        }
    }

    /// Only trust `X-Forwarded-For` entries added by the given proxies.
    ///
    /// Each listed proxy must append the address of its own peer or replace
    /// the incoming header with a verified address. Walk the chain from right
    /// to left up to the first untrusted peer. A malformed hop stops traversal.
    /// This replaces any custom extractor. `X-Real-IP` is never inferred.
    pub fn with_trusted_proxies(self, proxies: impl IntoIterator<Item = IpAddr>) -> Self {
        let trusted: HashSet<_> = proxies.into_iter().map(|ip| ip.to_canonical()).collect();
        self.with_key_extractor(move |req| {
            let Some(mut peer) = peer_address(req) else {
                return peer_key(None);
            };
            for header in req.headers().get_all("x-forwarded-for").iter().rev() {
                let Ok(value) = header.to_str() else { break };
                for hop in value.rsplit(',') {
                    if !trusted.contains(&peer) {
                        return peer.to_string();
                    }
                    let Ok(ip) = hop.trim().parse::<IpAddr>() else {
                        return peer.to_string();
                    };
                    peer = ip.to_canonical();
                }
            }
            peer.to_string()
        })
    }

    /// Return HTTP 503 without calling the handler when the backend fails.
    pub fn fail_closed(mut self) -> Self {
        self.fail_closed = true;
        self
    }

    /// Set custom key extraction function
    pub fn with_key_extractor<F>(mut self, extractor: F) -> Self
    where
        F: Fn(&Request) -> String + Send + Sync + 'static,
    {
        self.key_extractor = Arc::new(extractor);
        self
    }

    /// Handle middleware request
    pub async fn handle(self, req: Request, next: Next) -> Response {
        let key = (self.key_extractor)(&req);

        match self.limiter.check(&key).await {
            Ok(result) => {
                if result.allowed {
                    // Request allowed - add headers and continue
                    let mut response = next.run(req).await;
                    add_rate_limit_headers(response.headers_mut(), &result);
                    response
                } else {
                    // Rate limit exceeded
                    rate_limit_exceeded_response(&result)
                }
            }
            Err(e) => {
                tracing::error!("Rate limit check failed: {}", e);
                if self.fail_closed {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({
                            "error": "Rate limit service unavailable"
                        })),
                    )
                        .into_response();
                }
                next.run(req).await
            }
        }
    }
}

/// Add rate limit headers to response
fn add_rate_limit_headers(headers: &mut HeaderMap, result: &LimitResult) {
    if let Ok(value) = HeaderValue::from_str(&result.limit.to_string()) {
        headers.insert("X-RateLimit-Limit", value);
    }
    if let Ok(value) = HeaderValue::from_str(&result.remaining.to_string()) {
        headers.insert("X-RateLimit-Remaining", value);
    }
    if let Ok(value) = HeaderValue::from_str(&result.reset_at.as_second().to_string()) {
        headers.insert("X-RateLimit-Reset", value);
    }
}

/// Create rate limit exceeded response with `application/json` content-type.
fn rate_limit_exceeded_response(result: &LimitResult) -> Response {
    let body = serde_json::json!({
        "error": "Rate limit exceeded",
        "message": "Too many requests. Please try again later.",
        "retry_after": result.retry_after,
        "limit": result.limit,
        "remaining": result.remaining,
    });

    // axum::Json sets Content-Type: application/json automatically.
    let mut response = (StatusCode::TOO_MANY_REQUESTS, axum::Json(body)).into_response();

    add_rate_limit_headers(response.headers_mut(), result);

    // Add Retry-After header
    if let Some(retry_after) = result.retry_after {
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response.headers_mut().insert("Retry-After", value);
        }
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;

    #[tokio::test]
    async fn test_rate_limit_headers() {
        let result = LimitResult {
            allowed: true,
            limit: 5,
            remaining: 3,
            reset_after: 60,
            reset_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(60),
            retry_after: None,
        };

        let mut headers = HeaderMap::new();
        add_rate_limit_headers(&mut headers, &result);

        assert_eq!(headers.get("X-RateLimit-Limit").unwrap(), "5");
        assert_eq!(headers.get("X-RateLimit-Remaining").unwrap(), "3");
        assert!(headers.contains_key("X-RateLimit-Reset"));
    }

    /// Fix (1): 429 response must carry Content-Type: application/json.
    #[tokio::test]
    async fn test_rate_limit_exceeded_response_is_json() {
        let result = LimitResult {
            allowed: false,
            limit: 10,
            remaining: 0,
            reset_after: 60,
            reset_at: jiff::Timestamp::now() + jiff::SignedDuration::from_secs(60),
            retry_after: Some(60),
        };

        let response = rate_limit_exceeded_response(&result);

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key("Retry-After"));
        assert_eq!(response.headers().get("Retry-After").unwrap(), "60");

        // Content-Type must be application/json, NOT text/plain.
        let ct = response
            .headers()
            .get("content-type")
            .expect("429 response must have Content-Type header")
            .to_str()
            .unwrap();
        assert!(
            ct.contains("application/json"),
            "Content-Type must be application/json, got: {ct}"
        );
        // Rate-limit info headers must also be present on the 429.
        assert!(response.headers().contains_key("X-RateLimit-Limit"));
        assert!(response.headers().contains_key("X-RateLimit-Remaining"));
        assert!(response.headers().contains_key("X-RateLimit-Reset"));
    }

    fn ip_layer() -> RateLimitLayer {
        RateLimitLayer::new(Arc::new(crate::MemoryRateLimiter::new(
            crate::RateLimitConfig::per_minute(10),
        )))
    }

    fn forwarded(peer: Option<&str>, hops: &[&str]) -> Request {
        let mut builder = HttpRequest::builder().header("x-real-ip", "198.51.100.8");
        for hop in hops {
            builder = builder.header("x-forwarded-for", *hop);
        }
        if let Some(addr) = peer {
            builder = builder.extension(axum::extract::ConnectInfo(
                addr.parse::<SocketAddr>().unwrap(),
            ));
        }
        builder.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn direct_clients_cannot_override_their_transport_address() {
        let layer = ip_layer();
        let req = forwarded(Some("[::ffff:192.0.2.10]:3939"), &["198.51.100.42"]);
        assert_eq!((layer.key_extractor)(&req), "192.0.2.10");
        let missing = forwarded(None, &["198.51.100.42"]);
        assert_eq!((layer.key_extractor)(&missing), "unknown");
        let trusted = layer.with_trusted_proxies(["192.0.2.1".parse().unwrap()]);
        assert_eq!((trusted.key_extractor)(&req), "192.0.2.10");
        assert_eq!((trusted.key_extractor)(&missing), "unknown");
    }

    #[test]
    fn forwarded_chain_stops_at_first_untrusted_peer_and_rejects_malformed_hops() {
        let layer = ip_layer()
            .with_trusted_proxies(["192.0.2.1".parse().unwrap(), "192.0.2.2".parse().unwrap()]);
        let peer = Some("192.0.2.1:443");
        let req = forwarded(peer, &["203.0.113.2, 2001:db8::5", "192.0.2.2"]);
        assert_eq!((layer.key_extractor)(&req), "2001:db8::5");
        let invalid = forwarded(peer, &["203.0.113.2, invalid, 192.0.2.2"]);
        assert_eq!((layer.key_extractor)(&invalid), "192.0.2.2");
        assert_eq!((layer.key_extractor)(&forwarded(peer, &[])), "192.0.2.1");
    }

    #[test]
    fn test_with_key_extractor_isolates_clients() {
        use crate::{MemoryRateLimiter, RateLimitConfig};
        let config = RateLimitConfig::per_minute(10);
        let limiter = std::sync::Arc::new(MemoryRateLimiter::new(config));
        let layer = RateLimitLayer::new(limiter).with_key_extractor(|req| {
            req.headers()
                .get("x-client-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("anon")
                .to_string()
        });

        let req_a = HttpRequest::builder()
            .header("x-client-id", "client-A")
            .body(axum::body::Body::empty())
            .unwrap();
        let req_b = HttpRequest::builder()
            .header("x-client-id", "client-B")
            .body(axum::body::Body::empty())
            .unwrap();

        assert_eq!((layer.key_extractor)(&req_a), "client-A");
        assert_eq!((layer.key_extractor)(&req_b), "client-B");
    }
}
