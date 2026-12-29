#![allow(dead_code)] // fields/methods retained for planned functionality, not read internally yet
//! # Server-Side Rendering (SSR) for Inertia.js
//!
//! This module enables server-side rendering of Inertia.js pages by forwarding
//! the page component, props, and URL to an external SSR server (e.g. a Node.js
//! process running `@inertiajs/server`) and returning the rendered HTML.
//!
//! ## Enabling SSR
//!
//! Add the `ssr` Cargo feature to your dependency:
//!
//! ```toml
//! [dependencies]
//! rf-inertia = { version = "*", features = ["ssr"] }
//! ```
//!
//! ## Running an SSR Server
//!
//! Start the Inertia SSR server alongside your Rust application:
//!
//! ```sh
//! node bootstrap/ssr/ssr.js
//! ```
//!
//! By default it listens on `http://127.0.0.1:13714/render`.
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_inertia::ssr::{SsrClient, SsrConfig};
//! use rf_inertia::response::InertiaResponse;
//! use rf_inertia::props::Props;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let ssr = SsrClient::new(SsrConfig::default());
//!
//! let inertia_response = InertiaResponse::new(
//!     "Dashboard/Index",
//!     Props::new(),
//!     "/dashboard",
//!     "1.0.0",
//! );
//!
//! let rendered = ssr.render(&inertia_response).await?;
//! println!("{}", rendered.body);
//! # Ok(())
//! # }
//! ```

use crate::{error::InertiaError, response::InertiaResponse};
use serde::{Deserialize, Serialize};

/// Configuration for the SSR server connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsrConfig {
    /// Full URL of the running Inertia SSR server.
    ///
    /// Defaults to `http://127.0.0.1:13714/render`.
    pub url: String,

    /// Request timeout in seconds. Defaults to `5`.
    pub timeout_secs: u64,
}

impl Default for SsrConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:13714/render".to_string(),
            timeout_secs: 5,
        }
    }
}

impl SsrConfig {
    /// Create a new SSR configuration pointing at the given URL.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Default::default()
        }
    }

    /// Read `INERTIA_SSR_URL` and `INERTIA_SSR_TIMEOUT` from the environment.
    pub fn from_env() -> Self {
        let url = std::env::var("INERTIA_SSR_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:13714/render".to_string());
        let timeout_secs = std::env::var("INERTIA_SSR_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5);
        Self { url, timeout_secs }
    }
}

/// Response returned by the Inertia SSR server.
#[derive(Debug, Deserialize)]
pub struct SsrRendered {
    /// HTML for the `<head>` section (scripts, meta tags, etc.).
    pub head: Vec<String>,
    /// Rendered component HTML for the `<body>`.
    pub body: String,
}

// ─── SSR Client ───────────────────────────────────────────────────────────────

/// Client that communicates with an Inertia SSR server.
///
/// When the `ssr` Cargo feature is **enabled** this uses `reqwest` to POST the
/// page data to the SSR server and return the pre-rendered HTML.
///
/// When the feature is **disabled** all methods fall back gracefully by
/// returning the standard client-side Inertia bootstrap HTML so the application
/// continues to work without SSR.
pub struct SsrClient {
    #[cfg(feature = "ssr")]
    transport: Result<(reqwest::Url, reqwest::Client), String>,
}

impl SsrClient {
    /// Create an SSR client. Invalid endpoints produce a render error before any request.
    pub fn new(config: SsrConfig) -> Self {
        #[cfg(feature = "ssr")]
        {
            let transport = ssr_transport(&config);
            Self { transport }
        }
        #[cfg(not(feature = "ssr"))]
        {
            let _ = config;
            Self {}
        }
    }

    /// Create an SSR client configured from environment variables.
    pub fn from_env() -> Self {
        Self::new(SsrConfig::from_env())
    }

    /// Render an [`InertiaResponse`] using the SSR server.
    ///
    /// Returns the full pre-rendered HTML string.
    ///
    /// # Errors
    ///
    /// Returns [`InertiaError`] if:
    /// - The SSR server is unreachable (connection refused / timeout).
    /// - The server returns an HTTP error status.
    /// - The response body cannot be parsed.
    pub async fn render(&self, page: &InertiaResponse) -> crate::error::Result<SsrRendered> {
        #[cfg(feature = "ssr")]
        {
            let (endpoint, client) = self
                .transport
                .as_ref()
                .map_err(|reason| InertiaError::Render(reason.clone()))?;
            let response = client
                .post(endpoint.clone())
                .json(page)
                .send()
                .await
                .map_err(|e| {
                    InertiaError::Render(format!("SSR server request failed: {}", e.without_url()))
                })?;

            if !response.status().is_success() {
                return Err(InertiaError::Render(format!(
                    "SSR server returned status {}",
                    response.status()
                )));
            }

            let mut response = response;
            let mut data = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| {
                InertiaError::Render(format!(
                    "Failed to read SSR server response: {}",
                    e.without_url()
                ))
            })? {
                if chunk.len() > 2 * 1024 * 1024 - data.len() {
                    return Err(InertiaError::Render(
                        "SSR server response is too large".into(),
                    ));
                }
                data.extend_from_slice(&chunk);
            }
            let rendered: SsrRendered = serde_json::from_slice(&data)?;

            Ok(rendered)
        }

        #[cfg(not(feature = "ssr"))]
        {
            // Graceful fallback: return a minimal SSR-shaped response so the
            // caller can still embed it in an HTML template.
            let _ = page;
            Err(InertiaError::Render(
                "SSR support is not enabled. Add the `ssr` feature to rf-inertia.".to_string(),
            ))
        }
    }

    /// Render and embed the SSR output into a full HTML document.
    ///
    /// This is the most convenient method: it calls [`render`](Self::render)
    /// and wraps the result in the standard Inertia HTML shell.
    pub async fn render_to_html(
        &self,
        page: &InertiaResponse,
        root_element_id: &str,
    ) -> crate::error::Result<String> {
        let page_json = serde_json::to_string(page)?;

        // Escape for safe embedding in HTML attribute
        let escaped_json = page_json
            .replace('&', "&amp;")
            .replace('\'', "&#x27;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let root_element_id = root_element_id
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");

        #[cfg(feature = "ssr")]
        {
            let rendered = self.render(page).await?;
            let head_html = rendered.head.join("\n    ");

            Ok(format!(
                r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    {head_html}
</head>
<body>
    <div id="{root_element_id}" data-page='{escaped_json}'>{body}</div>
</body>
</html>"#,
                head_html = head_html,
                root_element_id = root_element_id,
                escaped_json = escaped_json,
                body = rendered.body,
            ))
        }

        #[cfg(not(feature = "ssr"))]
        {
            // Client-side only fallback (no SSR server call).
            Ok(format!(
                r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
</head>
<body>
    <div id="{root_element_id}" data-page='{escaped_json}'></div>
</body>
</html>"#,
                root_element_id = root_element_id,
                escaped_json = escaped_json,
            ))
        }
    }
}

#[cfg(feature = "ssr")]
fn ssr_transport(config: &SsrConfig) -> Result<(reqwest::Url, reqwest::Client), String> {
    let url = reqwest::Url::parse(&config.url).map_err(|_| "Invalid SSR endpoint".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("SSR endpoint must not contain credentials or a fragment".into());
    }
    let client = rf_tls::http_client_builder_for(&url)
        .map_err(|error| format!("SSR transport configuration: {error}"))?
        .no_proxy()
        .resolve_to_addrs(
            "localhost",
            &[
                std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
                std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
            ],
        )
        .timeout(std::time::Duration::from_secs(config.timeout_secs))
        .build()
        .map_err(|_| "Could not configure SSR transport".to_owned())?;
    Ok((url, client))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{props::Props, response::InertiaResponse};

    #[test]
    fn test_ssr_config_default() {
        let cfg = SsrConfig::default();
        assert_eq!(cfg.url, "http://127.0.0.1:13714/render");
        assert_eq!(cfg.timeout_secs, 5);
    }

    #[cfg(feature = "ssr")]
    #[test]
    fn rejects_unsafe_ssr_destinations_before_rendering() {
        for url in [
            "http://renderer.example.test/render",
            "http://0.0.0.0:13714/render",
            "file:///private/render",
            "https://account:secret@renderer.example.test/render",
            "https://renderer.example.test/render#fragment",
        ] {
            assert!(ssr_transport(&SsrConfig::new(url)).is_err());
        }
        for url in [
            "https://renderer.example.test/render",
            "http://localhost:13714/render",
            "http://127.0.0.1:13714/render",
            "http://[::1]:13714/render",
        ] {
            assert!(ssr_transport(&SsrConfig::new(url)).is_ok());
        }
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn refuses_renderer_redirect_without_posting_page_props_to_destination() {
        use axum::{http::StatusCode, response::Redirect, routing::post, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let requests = Arc::new(AtomicUsize::new(0));
        let destination = requests.clone();
        let app = Router::new()
            .route("/render", post(|| async { Redirect::temporary("/other") }))
            .route(
                "/other",
                post(move || async move {
                    destination.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }),
            );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}/render", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let page = InertiaResponse::new("Home/Index", Props::new(), "/", "1.0");
        let error = SsrClient::new(SsrConfig::new(endpoint))
            .render(&page)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("307"));
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[test]
    fn test_ssr_config_from_env_defaults() {
        unsafe { std::env::remove_var("INERTIA_SSR_URL") };
        let cfg = SsrConfig::from_env();
        assert_eq!(cfg.url, "http://127.0.0.1:13714/render");
    }

    #[cfg(not(feature = "ssr"))]
    #[tokio::test]
    async fn test_render_to_html_fallback() {
        let client = SsrClient::new(SsrConfig::default());
        let page = InertiaResponse::new("Home/Index", Props::new(), "/", "1.0");
        let html = client
            .render_to_html(&page, "app\" data-x=\"")
            .await
            .unwrap();
        assert!(html.contains(r#"id="app&quot; data-x=&quot;" data-page="#));
    }

    #[cfg(feature = "ssr")]
    #[tokio::test]
    async fn local_renderer_returns_html_and_escapes_root_id() {
        use axum::{routing::post, Json, Router};

        let app = Router::new().route(
            "/render",
            post(|| async { Json(serde_json::json!({"head": [], "body": "<p>SSR fixture</p>"})) }),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = format!(
            "http://localhost:{}/render",
            listener.local_addr().unwrap().port()
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let page = InertiaResponse::new("Home/Index", Props::new(), "/", "1.0");
        let client = SsrClient::new(SsrConfig::new(endpoint));
        let html = client
            .render_to_html(&page, "app\" data-x=\"")
            .await
            .unwrap();
        assert!(html.contains(r#"id="app&quot; data-x=&quot;" data-page="#));
        assert!(html.contains("<p>SSR fixture</p>"));
        server.abort();
    }
}
