//! Request authorization for the legacy Horizon HTTP surface.

use axum::{
    extract::Request,
    http::{header, HeaderValue, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::IntoResponse,
    Router,
};
use std::sync::Arc;

const WRITE_INTENT: &str = "x-rustforge-horizon-intent";
type Authorize = dyn Fn(&Request) -> bool + Send + Sync;

/// An application-supplied authorization check for legacy Horizon endpoints.
///
/// Authenticate upstream and consult the verified identity in this callback.
/// The callback runs for each request, including WebSocket upgrades. Writes
/// also require `X-RustForge-Horizon-Intent: write`.
#[derive(Clone)]
pub struct LegacyGate {
    authorize: Arc<Authorize>,
    browser_origin: Option<HeaderValue>,
}

impl LegacyGate {
    /// Create a gate for the application's authenticated requests.
    pub fn new(authorize: impl Fn(&Request) -> bool + Send + Sync + 'static) -> Self {
        Self {
            authorize: Arc::new(authorize),
            browser_origin: None,
        }
    }

    /// Allow one exact browser origin, including its scheme and optional port.
    ///
    /// Configure the public origin explicitly when serving behind a reverse proxy.
    pub fn with_browser_origin(mut self, origin: &str) -> anyhow::Result<Self> {
        let uri: Uri = origin.parse()?;
        let valid = match (uri.scheme_str(), uri.authority()) {
            (Some(scheme @ ("http" | "https")), Some(authority)) => {
                !authority.as_str().contains('@') && origin == format!("{scheme}://{authority}")
            }
            _ => false,
        };
        anyhow::ensure!(valid, "Horizon browser origin must be an HTTP(S) origin");
        self.browser_origin = Some(origin.parse()?);
        Ok(self)
    }

    fn allows(&self, request: &Request) -> bool {
        if !(self.authorize)(request) {
            return false;
        }

        let mut origins = request.headers().get_all(header::ORIGIN).iter();
        if let Some(origin) = origins.next() {
            if self.browser_origin.as_ref() != Some(origin) || origins.next().is_some() {
                return false;
            }
        }

        if matches!(*request.method(), Method::GET | Method::HEAD) {
            return true;
        }

        let mut intent = request.headers().get_all(WRITE_INTENT).iter();
        intent.next().is_some_and(|value| value == "write") && intent.next().is_none()
    }

    pub(crate) fn protect(self, router: Router) -> Router {
        router.route_layer(middleware::from_fn(move |request: Request, next: Next| {
            let allowed = self.allows(&request);
            async move {
                let mut response = if allowed {
                    next.run(request).await
                } else {
                    StatusCode::FORBIDDEN.into_response()
                };
                let headers = response.headers_mut();
                headers.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
                headers.insert(
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                );
                response
            }
        }))
    }
}
