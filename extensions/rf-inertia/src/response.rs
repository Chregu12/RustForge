//! Inertia response types

use crate::{error::Result, props::Props};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};

/// Inertia response structure (Inertia 2 compatible)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InertiaResponse {
    /// Component name (e.g., "Dashboard/Index")
    pub component: String,

    /// Props data
    pub props: Props,

    /// URL of the current page
    pub url: String,

    /// Asset version
    pub version: String,

    /// Keys of deferred props (loaded after initial render)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_props: Vec<String>,

    /// Whether to clear the navigation history (Inertia 2)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_history: bool,

    /// Whether to encrypt history state (Inertia 2)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub encrypt_history: bool,
}

impl InertiaResponse {
    /// Create a new Inertia response
    pub fn new(
        component: impl Into<String>,
        props: Props,
        url: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            component: component.into(),
            props,
            url: url.into(),
            version: version.into(),
            deferred_props: Vec::new(),
            clear_history: false,
            encrypt_history: false,
        }
    }

    /// Mark specific props as deferred (Inertia 2)
    pub fn with_deferred_props(mut self, keys: Vec<String>) -> Self {
        self.deferred_props = keys;
        self
    }

    /// Clear navigation history on this response (Inertia 2)
    pub fn clear_history(mut self) -> Self {
        self.clear_history = true;
        self
    }

    /// Encrypt history state for this response (Inertia 2)
    pub fn encrypt_history(mut self) -> Self {
        self.encrypt_history = true;
        self
    }

    /// Convert to JSON response
    pub fn into_json_response(self) -> Response {
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            Json(self),
        )
            .into_response()
    }

    /// Convert to HTML response with embedded JSON
    pub fn into_html_response(self, root_view: &str) -> Result<Response> {
        self.into_html_with_head(root_view, "")
    }

    /// Render with trusted application-owned HTML tags in the document head.
    /// Use this for validated Vite tags. Keep request data in props.
    pub fn into_html_with_head(self, root_view: &str, head_html: &str) -> Result<Response> {
        self.into_html_document(root_view, head_html, false)
    }

    /// Bootstrap Inertia 3 with a JSON script element and trusted head HTML.
    pub fn into_html_with_json_bootstrap(
        self,
        root_view: &str,
        head_html: &str,
    ) -> Result<Response> {
        self.into_html_document(root_view, head_html, true)
    }

    fn into_html_document(
        self,
        root_view: &str,
        head_html: &str,
        json_script: bool,
    ) -> Result<Response> {
        let json = serde_json::to_string(&self)?;
        let root = root_view
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;");

        let app = if json_script {
            // The HTML parser does not decode entities within script elements.
            // JSON escaping prevents a data value from terminating the script.
            let json = json.replace('<', r"\u003c");
            format!(
                r#"<script type="application/json" data-page="{root}">{json}</script><div id="{root}"></div>"#
            )
        } else {
            let json = json
                .replace('&', "&amp;")
                .replace('\'', "&#x27;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!(r#"<div id="{root}" data-page='{json}'></div>"#)
        };
        Ok(html_document(&root, head_html, &app))
    }

    pub(crate) fn into_server_html(
        self,
        title: &str,
        tags: &str,
        rendered: crate::ssr::SsrRendered,
    ) -> Response {
        let title = title
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let head = format!("{tags}{}", rendered.head.join("\n"));
        html_document(&title, &head, &rendered.body)
    }

    /// Check if this is an Inertia request
    pub fn is_inertia_request(headers: &HeaderMap) -> bool {
        headers
            .get("X-Inertia")
            .and_then(|v| v.to_str().ok())
            .map(|v| v == "true")
            .unwrap_or(false)
    }

    /// Check if this is a partial reload request
    pub fn is_partial_request(headers: &HeaderMap) -> bool {
        headers.contains_key("X-Inertia-Partial-Component")
    }

    /// Get the requested partial props
    pub fn get_partial_props(headers: &HeaderMap) -> Option<Vec<String>> {
        headers
            .get("X-Inertia-Partial-Data")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
    }

    /// Check whether a partial reload names this exact page component.
    pub(crate) fn matches_partial_component(headers: &HeaderMap, component: &str) -> bool {
        Self::is_inertia_request(headers)
            && headers
                .get("X-Inertia-Partial-Component")
                .is_some_and(|name| name == component)
    }

    /// Apply the property selection headers. When processing an HTTP request,
    /// only call this for an Inertia partial reload of the current component.
    pub fn filter_partial_props(mut self, headers: &HeaderMap) -> Self {
        if let Some(included) = Self::get_partial_props(headers) {
            let mut filtered = std::collections::HashMap::new();
            for key in included {
                if let Some(value) = self.props.get(&key) {
                    filtered.insert(key, value.clone());
                }
            }
            self.props = Props::from(filtered);
        }
        if let Some(excluded) = headers
            .get("X-Inertia-Partial-Except")
            .and_then(|header| header.to_str().ok())
        {
            for key in excluded.split(',').map(str::trim) {
                self.props.remove(key);
            }
        }
        self
    }
}

fn html_document(title: &str, head: &str, body: &str) -> Response {
    Html(format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>{title}</title>
{head}
</head>
<body>{body}</body>
</html>"#
    ))
    .into_response()
}

impl InertiaResponse {
    /// Render this page via the SSR server and return a full HTML string.
    ///
    /// Requires the `ssr` Cargo feature.  Falls back to a client-side-only HTML
    /// shell when the feature is absent.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_inertia::{response::InertiaResponse, ssr::SsrConfig, props::Props};
    ///
    /// # async fn example() -> rf_inertia::error::Result<String> {
    /// let page = InertiaResponse::new("Home/Index", Props::new(), "/", "1.0");
    /// let html = page.into_ssr_response("app", SsrConfig::default()).await?;
    /// # Ok(html)
    /// # }
    /// ```
    pub async fn into_ssr_response(
        self,
        root_element_id: &str,
        ssr_config: crate::ssr::SsrConfig,
    ) -> crate::error::Result<String> {
        let client = crate::ssr::SsrClient::new(ssr_config);
        client.render_to_html(&self, root_element_id).await
    }
}

impl IntoResponse for InertiaResponse {
    fn into_response(self) -> Response {
        self.into_json_response()
    }
}

/// Marker placed in a response's extensions by [`crate::render::Inertia::into_response`].
///
/// The Inertia middleware detects this marker and finalizes the response:
/// * Full HTML page for browser requests (no `X-Inertia` request header).
/// * JSON payload for Inertia XHR requests (`X-Inertia: true` request header).
///
/// Without the middleware the fallback JSON body is returned as-is.
#[derive(Clone)]
pub(crate) struct PendingInertia {
    /// Page data with lazy props already evaluated.
    pub(crate) inertia_response: InertiaResponse,
    /// URL explicitly set by the handler via `.url(...)`.
    /// `None` means the middleware should use the request URI.
    pub(crate) explicit_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn json_bootstrap_round_trips_script_end_tags() {
        let text = "</ScRiPt>&";
        let page = InertiaResponse::new("Home", Props::new().with("text", text), "/", "1");
        let response = page.into_html_with_json_bootstrap("app", "").unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .unwrap();
        let html = std::str::from_utf8(&bytes).unwrap();
        assert!(!html.contains("</ScRiPt>"));
        let json = html
            .split_once(r#"<script type="application/json" data-page="app">"#)
            .unwrap()
            .1
            .split_once("</script>")
            .unwrap()
            .0;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(json).unwrap()["props"]["text"],
            text
        );
    }

    #[test]
    fn test_inertia_response_creation() {
        let props = Props::new().with("user", "John");
        let response = InertiaResponse::new("Dashboard/Index", props, "/dashboard", "v1");

        assert_eq!(response.component, "Dashboard/Index");
        assert_eq!(response.url, "/dashboard");
        assert_eq!(response.version, "v1");
    }

    #[test]
    fn test_is_inertia_request() {
        let mut headers = HeaderMap::new();
        assert!(!InertiaResponse::is_inertia_request(&headers));

        headers.insert("X-Inertia", "true".parse().unwrap());
        assert!(InertiaResponse::is_inertia_request(&headers));
    }

    #[test]
    fn test_partial_props() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Inertia-Partial-Data", "name,email".parse().unwrap());

        let partial_props = InertiaResponse::get_partial_props(&headers);
        assert_eq!(
            partial_props,
            Some(vec!["name".to_string(), "email".to_string()])
        );
    }

    #[test]
    fn test_filter_partial_props() {
        let props = Props::new()
            .with("name", "John")
            .with("email", "john@example.com")
            .with("password", "secret");

        let response = InertiaResponse::new("Users/Show", props, "/users/1", "v1");

        let mut headers = HeaderMap::new();
        headers.insert("X-Inertia-Partial-Data", "name,email".parse().unwrap());

        let filtered = response.filter_partial_props(&headers);

        assert!(filtered.props.has("name"));
        assert!(filtered.props.has("email"));
        assert!(!filtered.props.has("password"));
    }
}
