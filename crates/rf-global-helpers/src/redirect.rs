//! Redirect helpers for HTTP responses.
//!
//! This module provides Laravel-style redirect functions with support for
//! flash messages, input flashing, and error messages.
//!
//! Install `rf_web::session_scope` on both endpoints for one-request flash
//! data. Without it, an Axum middleware can read `FlashData` from the response
//! extensions. A redirect by itself does not create a session or set cookies.

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use rf_web::{in_session_scope, SessionFacade};
use std::collections::HashMap;

const FLASH_KEY: &str = "_rf.redirect.flash";

/// Flash data stored in the active application session
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FlashData {
    pub messages: HashMap<String, String>,
    pub old_input: HashMap<String, String>,
    pub errors: HashMap<String, Vec<String>>,
}

/// A redirect response with fluent API for adding flash data.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_global_helpers::redirect;
///
/// // Simple redirect
/// let response = redirect("/dashboard");
///
/// // Redirect with success message
/// let response = redirect("/posts")
///     .with("success", "Post created successfully!");
///
/// // Redirect with errors
/// let response = redirect("/form")
///     .with_errors(vec![
///         ("email", vec!["Invalid email format"]),
///         ("password", vec!["Password too short"]),
///     ]);
/// ```
pub struct RedirectResponse {
    to: String,
    status: StatusCode,
    flash_data: FlashData,
}

impl RedirectResponse {
    /// Create a new redirect response to the given path.
    pub fn to(path: impl Into<String>) -> Self {
        Self {
            to: path.into(),
            status: StatusCode::SEE_OTHER,
            flash_data: FlashData::default(),
        }
    }

    /// Create a redirect response to the previous page.
    pub fn back() -> Self {
        Self::to(crate::navigation::previous("/"))
    }

    /// Create a redirect to a named route.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_global_helpers::RedirectResponse;
    ///
    /// let response = RedirectResponse::route("users.show", vec![("id", "123")]);
    /// ```
    pub fn route(name: impl Into<String>, params: Vec<(&str, &str)>) -> Self {
        let values = params
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        match crate::navigation::route(&name.into(), &values) {
            Some(path) => Self::to(path),
            None => Self::to("").status(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    /// Set the HTTP status code for the redirect.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_global_helpers::redirect;
    /// use axum::http::StatusCode;
    ///
    /// let response = redirect("/new-location")
    ///     .status(StatusCode::MOVED_PERMANENTLY);
    /// ```
    pub fn status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    /// Add a flash message to the redirect.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_global_helpers::redirect;
    ///
    /// let response = redirect("/posts")
    ///     .with("success", "Post created!")
    ///     .with("info", "Email sent to author");
    /// ```
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.flash_data.messages.insert(key.into(), value.into());
        self
    }

    /// Flash the current input for the next request.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_global_helpers::redirect;
    ///
    /// let mut input = std::collections::HashMap::new();
    /// input.insert("email".to_string(), "user@example.com".to_string());
    ///
    /// let response = redirect("/form")
    ///     .with_input(input);
    /// ```
    pub fn with_input(mut self, input: HashMap<String, String>) -> Self {
        self.flash_data.old_input = input
            .into_iter()
            .filter(|(key, _)| {
                let key = key.to_ascii_lowercase();
                ![
                    "password",
                    "passwd",
                    "passphrase",
                    "secret",
                    "token",
                    "authorization",
                    "cookie",
                    "api_key",
                    "apikey",
                    "card_number",
                    "cvv",
                    "otp",
                ]
                .iter()
                .any(|word| key.contains(word))
            })
            .collect();
        self
    }

    /// Flash validation errors for the next request.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_global_helpers::redirect;
    ///
    /// let response = redirect("/form")
    ///     .with_errors(vec![
    ///         ("email", vec!["Invalid email format"]),
    ///         ("password", vec!["Password too short"]),
    ///     ]);
    /// ```
    pub fn with_errors<K, V>(mut self, errors: Vec<(K, Vec<V>)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        for (key, messages) in errors {
            let key = key.into();
            let messages: Vec<String> = messages.into_iter().map(|m| m.into()).collect();
            self.flash_data.errors.insert(key, messages);
        }
        self
    }

    /// Add validation errors from a HashMap.
    pub fn with_errors_map(mut self, errors: HashMap<String, Vec<String>>) -> Self {
        self.flash_data.errors = errors;
        self
    }

    /// Flash a success message.
    pub fn with_success(self, message: impl Into<String>) -> Self {
        self.with("success", message)
    }

    /// Flash an error message.
    pub fn with_error(self, message: impl Into<String>) -> Self {
        self.with("error", message)
    }

    /// Flash a warning message.
    pub fn with_warning(self, message: impl Into<String>) -> Self {
        self.with("warning", message)
    }

    /// Flash an info message.
    pub fn with_info(self, message: impl Into<String>) -> Self {
        self.with("info", message)
    }
}

impl IntoResponse for RedirectResponse {
    fn into_response(self) -> Response {
        if !matches!(
            self.status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        if !crate::navigation::local(&self.to) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let Ok(location) = axum::http::HeaderValue::from_str(&self.to) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut response = self.status.into_response();
        response.headers_mut().insert(header::LOCATION, location);
        if !self.flash_data.messages.is_empty()
            || !self.flash_data.old_input.is_empty()
            || !self.flash_data.errors.is_empty()
        {
            if in_session_scope() {
                let flash = self.flash_data;
                let mut fields: HashMap<_, _> = flash
                    .messages
                    .into_iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "errors" | "_old_input" | FLASH_KEY))
                    .map(|(key, value)| (key, serde_json::Value::String(value)))
                    .collect();
                if !flash.old_input.is_empty() {
                    fields.insert("_old_input".into(), serde_json::json!(flash.old_input));
                }
                if !flash.errors.is_empty() {
                    fields.insert("errors".into(), serde_json::json!(flash.errors));
                }
                SessionFacade::flash_many(fields);
            } else {
                // A custom session middleware may consume the typed extension.
                response.extensions_mut().insert(self.flash_data);
            }
        }
        response
    }
}

/// Create a redirect response to the given path.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_global_helpers::redirect;
///
/// let response = redirect("/dashboard");
/// ```
pub fn redirect(to: impl Into<String>) -> RedirectResponse {
    RedirectResponse::to(to)
}

/// Create a redirect response to the previous page.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_global_helpers::back;
///
/// let response = back();
/// ```
pub fn back() -> RedirectResponse {
    RedirectResponse::back()
}

/// Inspect flash data for the active session only.
pub fn get_flash_data(session_id: &str) -> Option<FlashData> {
    if SessionFacade::id().as_deref() != Some(session_id) {
        return None;
    }
    flash()
}

/// Read the most recent redirect's flash on the active request.
pub fn flash() -> Option<FlashData> {
    if !in_session_scope() {
        return None;
    }
    let mut fields = SessionFacade::flashed();
    // Accept redirect records issued before the per-field flash migration.
    if let Some(value) = fields.remove(FLASH_KEY) {
        return serde_json::from_value(value).ok();
    }
    let old_input = fields
        .remove("_old_input")
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let errors = fields
        .remove("errors")
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let messages = fields
        .into_iter()
        .filter_map(|(key, value)| value.as_str().map(|value| (key, value.to_owned())))
        .collect();
    let data = FlashData {
        old_input,
        errors,
        messages,
    };
    if data.messages.is_empty() && data.old_input.is_empty() && data.errors.is_empty() {
        None
    } else {
        Some(data)
    }
}

/// Read an input value from the previous redirect.
pub fn old(key: &str) -> Option<String> {
    flash()?.old_input.remove(key)
}

/// Never allow a caller-supplied ID to select a different account's data.
pub fn clear_flash_data(session_id: &str) {
    if SessionFacade::id().as_deref() == Some(session_id) {
        if let Some(data) = flash() {
            let fields = SessionFacade::flashed();
            for name in
                data.messages
                    .keys()
                    .map(String::as_str)
                    .chain(["_old_input", "errors", FLASH_KEY])
            {
                if fields.contains_key(name) {
                    SessionFacade::forget(name);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unscoped_redirects_only_carry_data_on_the_response() {
        let response = redirect("/form").with_success("saved").into_response();
        assert!(response.headers().get("set-cookie").is_none());
        assert_eq!(
            response.extensions().get::<FlashData>().unwrap().messages["success"],
            "saved"
        );
        assert!(get_flash_data("unrelated").is_none());
        let plain = redirect("/form").into_response();
        assert!(plain.extensions().get::<FlashData>().is_none());
        assert!(plain.headers().get("set-cookie").is_none());
    }

    #[test]
    fn test_redirect_to() {
        let response = RedirectResponse::to("/dashboard");
        assert_eq!(response.to, "/dashboard");
        assert_eq!(response.status, StatusCode::SEE_OTHER);
    }

    #[test]
    fn test_redirect_back() {
        let response = RedirectResponse::back();
        assert_eq!(response.to, "/");
    }

    #[test]
    fn test_redirect_with_message() {
        let response = RedirectResponse::to("/posts").with("success", "Post created!");

        assert_eq!(
            response.flash_data.messages.get("success"),
            Some(&"Post created!".to_string())
        );
    }

    #[test]
    fn test_redirect_with_errors() {
        let response = RedirectResponse::to("/form").with_errors(vec![
            ("email", vec!["Invalid email"]),
            ("password", vec!["Too short"]),
        ]);

        assert_eq!(response.flash_data.errors.len(), 2);
        assert!(response.flash_data.errors.contains_key("email"));
        assert!(response.flash_data.errors.contains_key("password"));
    }

    #[test]
    fn test_redirect_with_input() {
        let mut input = HashMap::new();
        input.insert("email".to_string(), "user@example.com".to_string());

        let response = RedirectResponse::to("/form").with_input(input);

        assert_eq!(
            response.flash_data.old_input.get("email"),
            Some(&"user@example.com".to_string())
        );
    }

    #[test]
    fn test_redirect_status() {
        let response = RedirectResponse::to("/new-location").status(StatusCode::MOVED_PERMANENTLY);

        assert_eq!(response.status, StatusCode::MOVED_PERMANENTLY);
    }

    #[test]
    fn test_redirect_with_success() {
        let response = RedirectResponse::to("/posts").with_success("Created successfully!");

        assert_eq!(
            response.flash_data.messages.get("success"),
            Some(&"Created successfully!".to_string())
        );
    }

    #[test]
    fn test_redirect_helper() {
        let response = redirect("/test");
        assert_eq!(response.to, "/test");
    }

    #[test]
    fn test_back_helper() {
        let response = back();
        assert_eq!(response.to, "/");
    }

    #[test]
    fn test_redirect_chaining() {
        let response = RedirectResponse::to("/form")
            .with_success("Form submitted!")
            .with_warning("Some fields were corrected")
            .with_error("Please review the errors");

        assert_eq!(response.flash_data.messages.len(), 3);
    }
}
