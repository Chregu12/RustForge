//! Inertia middleware for Axum
//!
//! Handles version checking, shared props injection, and response formatting.
//!
//! The middleware is the **required** companion to handlers that return [`crate::render::Inertia`].
//! It has access to the request context that [`IntoResponse`] does not, and uses it to:
//!
//! * Detect browser vs. XHR requests and render HTML or JSON accordingly.
//! * Merge shared props into every Inertia response.
//! * Inject the real request URI and configured asset version.
//! * Return 409 + `X-Inertia-Location` on asset-version mismatch.

use crate::{
    config::InertiaConfig,
    props::SharedProps,
    response::{InertiaResponse, PendingInertia},
};
use axum::{
    extract::{OriginalUri, Request},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use tower::{Layer, Service};

/// Handler-based Inertia middleware, for use with
/// [`axum::middleware::from_fn_with_state`]. For a Tower layer, use
/// [`InertiaMiddlewareLayer`].
#[derive(Clone)]
pub struct InertiaMiddleware {
    config: Arc<InertiaConfig>,
    shared_props: Arc<SharedProps>,
    head_html: Arc<str>,
    json_bootstrap: bool,
    renderer: Option<Arc<crate::ssr::SsrClient>>,
}

impl InertiaMiddleware {
    pub fn new(config: InertiaConfig) -> Self {
        let ssr = config.ssr_enabled.then(|| {
            config
                .ssr_url
                .as_ref()
                .map_or_else(crate::ssr::SsrConfig::default, |url| {
                    crate::ssr::SsrConfig::new(url.clone())
                })
        });
        let middleware = Self {
            config: Arc::new(config),
            shared_props: Arc::new(SharedProps::new()),
            head_html: Arc::from(""),
            json_bootstrap: false,
            renderer: None,
        };
        match ssr {
            Some(ssr) => middleware.with_ssr(ssr),
            None => middleware,
        }
    }

    pub fn layer(config: InertiaConfig) -> InertiaMiddlewareLayer {
        InertiaMiddlewareLayer::new(config)
    }

    pub fn shared_props(&self) -> &SharedProps {
        &self.shared_props
    }

    pub fn config(&self) -> &InertiaConfig {
        &self.config
    }

    /// Add trusted application-owned HTML to Inertia browser responses.
    /// Validated Vite manifest tags can be passed here.
    pub fn with_head_html(mut self, html: impl Into<Arc<str>>) -> Self {
        self.head_html = html.into();
        self
    }

    /// Render the initial page object in the JSON script required by Inertia 3.
    pub fn with_json_bootstrap(mut self) -> Self {
        self.json_bootstrap = true;
        self
    }

    /// Enable the Inertia 3 renderer for document requests. Rendering failures
    /// fall back to the browser bootstrap. Enable the `ssr` Cargo feature.
    pub fn with_ssr(mut self, configuration: crate::ssr::SsrConfig) -> Self {
        self.json_bootstrap = true;
        self.renderer = Some(Arc::new(crate::ssr::SsrClient::new(configuration)));
        self
    }

    pub async fn handle(&self, req: Request, next: Next) -> Response {
        let page = PageRequest::from_request(&req);
        self.finish(page, next.run(req).await).await
    }

    async fn finish(&self, page: PageRequest, mut response: Response) -> Response {
        let Some(pending) = response.extensions_mut().remove::<PendingInertia>() else {
            // Following a PUT, PATCH or DELETE redirect must use GET.
            if page.inertia
                && response.status() == StatusCode::FOUND
                && matches!(page.method, Method::PUT | Method::PATCH | Method::DELETE)
            {
                *response.status_mut() = StatusCode::SEE_OTHER;
                append_vary(response.headers_mut());
            }
            return response;
        };

        let version = self.config.get_version();
        let stale = page.inertia
            && page.method == Method::GET
            && page
                .headers
                .get("X-Inertia-Version")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|client| client != version);
        if stale {
            let mut response =
                (StatusCode::CONFLICT, [("X-Inertia-Location", page.url)]).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            append_vary(response.headers_mut());
            return response;
        }

        let shared = self.shared_props.all().await;
        let props = shared.merge(pending.inertia_response.props);
        let inertia = InertiaResponse {
            props,
            url: pending.explicit_url.unwrap_or(page.url),
            version,
            ..pending.inertia_response
        };

        let mut rendered = if page.inertia {
            let inertia =
                if InertiaResponse::matches_partial_component(&page.headers, &inertia.component) {
                    inertia.filter_partial_props(&page.headers)
                } else {
                    inertia
                };
            let mut json = inertia.into_json_response();
            json.headers_mut()
                .insert("X-Inertia", HeaderValue::from_static("true"));
            json
        } else {
            let rendered = match &self.renderer {
                Some(renderer) => renderer.render(&inertia).await.ok(),
                None => None,
            };
            let shell = if let Some(rendered) = rendered {
                Ok(inertia.into_server_html(&self.config.root_view, &self.head_html, rendered))
            } else if self.json_bootstrap {
                inertia.into_html_with_json_bootstrap(&self.config.root_view, &self.head_html)
            } else {
                inertia.into_html_with_head(&self.config.root_view, &self.head_html)
            };
            match shell {
                Ok(html) => html,
                Err(_) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to render Inertia page",
                    )
                        .into_response()
                }
            }
        };
        let (mut original, _) = response.into_parts();
        original.headers.remove(header::CONTENT_TYPE);
        original.headers.remove(header::CONTENT_LENGTH);
        original.headers.remove(header::CONTENT_ENCODING);
        rendered.headers_mut().extend(original.headers);
        rendered.extensions_mut().extend(original.extensions);
        *rendered.status_mut() = original.status;
        append_vary(rendered.headers_mut());
        rendered
    }
}

fn append_vary(headers: &mut HeaderMap) {
    headers.append(header::VARY, HeaderValue::from_static(
        "X-Inertia, X-Inertia-Version, X-Inertia-Partial-Component, X-Inertia-Partial-Data, X-Inertia-Partial-Except",
    ));
}

struct PageRequest {
    inertia: bool,
    headers: HeaderMap,
    method: Method,
    url: String,
}

impl PageRequest {
    fn from_request(request: &Request) -> Self {
        let uri = request
            .extensions()
            .get::<OriginalUri>()
            .map_or_else(|| request.uri(), |uri| &uri.0);
        // The response only carries the public path and query, even behind a
        // proxy or when the request uses an absolute-form target.
        let url = uri.path_and_query().map_or("/", |target| target.as_str());
        let url = if url.starts_with("//") || url.contains('\\') {
            "/"
        } else {
            url
        }
        .to_owned();
        Self {
            inertia: InertiaResponse::is_inertia_request(request.headers()),
            headers: request.headers().clone(),
            method: request.method().clone(),
            url,
        }
    }
}

/// Tower layer for Inertia responses.
#[derive(Clone)]
pub struct InertiaMiddlewareLayer(InertiaMiddleware);

impl InertiaMiddlewareLayer {
    pub fn new(config: InertiaConfig) -> Self {
        Self(InertiaMiddleware::new(config))
    }

    pub fn shared_props(&self) -> &SharedProps {
        self.0.shared_props()
    }

    /// Add trusted manifest tags to the HTML shell. JSON responses carry
    /// the page object and are never wrapped in HTML.
    pub fn with_head_html(self, html: impl Into<Arc<str>>) -> Self {
        Self(self.0.with_head_html(html))
    }
    /// Enable Inertia 3's JSON script bootstrap for HTML visits.
    pub fn with_json_bootstrap(self) -> Self {
        Self(self.0.with_json_bootstrap())
    }
    /// Use a trusted SSR renderer for HTML document requests.
    pub fn with_ssr(self, configuration: crate::ssr::SsrConfig) -> Self {
        Self(self.0.with_ssr(configuration))
    }
}

impl<S> Layer<S> for InertiaMiddlewareLayer {
    type Service = InertiaMiddlewareService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        InertiaMiddlewareService {
            inner,
            middleware: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub struct InertiaMiddlewareService<S> {
    inner: S,
    middleware: InertiaMiddleware,
}

impl<S> Service<Request> for InertiaMiddlewareService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let page = PageRequest::from_request(&req);
        let response = self.inner.call(req);
        let middleware = self.middleware.clone();
        Box::pin(async move {
            let response = response.await?;
            Ok(middleware.finish(page, response).await)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_middleware_creation() {
        let config = InertiaConfig::new().version("v1.0.0");
        let middleware = InertiaMiddleware::new(config);

        assert_eq!(middleware.config.get_version(), "v1.0.0");
    }

    #[test]
    fn test_layer_creation() {
        let config = InertiaConfig::new();
        let _layer = InertiaMiddlewareLayer::new(config);
        // Just verify it can be created without panicking
    }

    #[tokio::test]
    async fn test_shared_props() {
        let config = InertiaConfig::new();
        let middleware = InertiaMiddleware::new(config);

        middleware.shared_props().add("app_name", "RustForge").await;

        let props = middleware.shared_props().all().await;
        assert!(props.has("app_name"));
    }
}
