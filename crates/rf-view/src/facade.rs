//! Laravel-style View facade for RustForge
//!
//! This provides compatibility with the facade pattern.
//! For full functionality, use the `View` struct directly from this crate.

use crate::{View, ViewEngine, ViewResult};
use axum::response::{IntoResponse, Response};
use once_cell::sync::Lazy;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::RwLock;

/// Global view engine instance
/// Uses std::sync::RwLock for synchronous access (no .await needed)
pub static GLOBAL_VIEW_ENGINE: Lazy<RwLock<Option<ViewEngine>>> = Lazy::new(|| RwLock::new(None));

/// A simple view facade response
pub struct ViewFacadeResponse {
    pub name: String,
    pub data: HashMap<String, Value>,
}

impl ViewFacadeResponse {
    /// Render a template and return its error when it cannot be rendered.
    pub fn try_render(&self) -> ViewResult<String> {
        View::make(&self.name, &self.data).render_now()
    }

    /// Convenience string rendering. Logs errors and returns an empty string.
    /// Use [`Self::try_render`] to handle failures or return this value from an
    /// Axum handler to send an HTTP 500 response on failure.
    pub fn render(&self) -> String {
        self.try_render().unwrap_or_else(|error| {
            tracing::error!(%error, "View rendering failed");
            String::new()
        })
    }

    /// Add data to the view response
    pub fn with_data(mut self, key: impl Into<String>, value: Value) -> Self {
        self.data.insert(key.into(), value);
        self
    }
}

impl IntoResponse for ViewFacadeResponse {
    fn into_response(self) -> Response {
        IntoResponse::into_response(View::make(self.name, self.data))
    }
}

/// Laravel-style facade backed by [`ViewEngine`].
///
/// # Note
///
/// For full view functionality with layouts and components,
/// use the `View` struct from this crate instead.
///
/// # Examples
///
/// ```rust
/// use rf_view::ViewFacade;
/// use std::collections::HashMap;
/// use serde_json::json;
///
/// let mut data = HashMap::new();
/// data.insert("title".to_string(), json!("Hello"));
/// let view = ViewFacade::make("welcome", data);
/// ```
pub struct ViewFacade;

impl ViewFacade {
    /// Initialize the shared engine from a directory of templates.
    pub fn init_from_dir(directory: &str) -> ViewResult<()> {
        ViewEngine::init_from_dir(directory)
    }

    /// Render a named template with an explicit failure result.
    pub fn try_render(name: impl Into<String>, data: HashMap<String, Value>) -> ViewResult<String> {
        Self::make(name, data).try_render()
    }

    /// Make a view with data
    pub fn make(name: impl Into<String>, data: HashMap<String, Value>) -> ViewFacadeResponse {
        ViewFacadeResponse {
            name: name.into(),
            data,
        }
    }

    /// Check if a view exists
    pub fn exists(name: impl Into<String>) -> bool {
        let name = name.into();
        !name.is_empty()
            && ViewEngine::has_template(&View::normalize_template_name(&name)).unwrap_or(false)
    }

    /// Render a view with data. See [`ViewFacadeResponse::render`] for error behavior.
    pub fn render(name: impl Into<String>, data: HashMap<String, Value>) -> String {
        let response = Self::make(name, data);
        response.render()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_view_make() {
        let mut data = HashMap::new();
        data.insert("title".to_string(), json!("Test"));
        let view = ViewFacade::make("test.view", data);
        assert_eq!(view.name, "test.view");
    }

    #[test]
    fn view_exists_checks_the_template_registry() {
        crate::engine::init_test_views();
        assert!(ViewFacade::exists("pages.greeting"));
        assert!(ViewFacade::exists("pages/greeting.tera"));
        assert!(ViewFacade::exists("plain.html"));
        assert!(!ViewFacade::exists("pages.missing"));
        assert!(!ViewFacade::exists(""));
    }

    #[test]
    fn named_views_render_data_and_report_errors() {
        crate::engine::init_test_views();
        let data = HashMap::from([("title".to_owned(), json!("One < Two"))]);
        assert_eq!(
            ViewFacade::render("pages.greeting", data),
            "<h1>One &lt; Two</h1>"
        );
        let response =
            ViewFacade::make("plain.html", HashMap::new()).with_data("message", json!("Hello"));
        assert_eq!(response.try_render().unwrap(), "<p>Hello</p>");
        assert!(ViewFacade::try_render("pages.missing", HashMap::new()).is_err());
        assert!(ViewFacade::try_render("pages.greeting", HashMap::new()).is_err());
    }

    #[test]
    fn test_view_response_with_data() {
        let view = ViewFacade::make("test", HashMap::new()).with_data("key", json!("value"));
        assert!(view.data.contains_key("key"));
    }
}
