//! Error page views
//!
//! Provides customizable error pages for different HTTP status codes.

use crate::{error::RustForgeError, prod_mode::public_error_id};
use std::collections::HashMap;

/// Error pages handler
pub struct ErrorPages {
    custom_pages: HashMap<u16, String>,
}

impl ErrorPages {
    /// Create a new error pages handler
    pub fn new() -> Self {
        Self {
            custom_pages: HashMap::new(),
        }
    }

    /// Set custom error page template for a status code
    pub fn set_page(mut self, status_code: u16, template_path: impl Into<String>) -> Self {
        self.custom_pages.insert(status_code, template_path.into());
        self
    }

    /// Render error page for the given error
    pub fn render(&self, error: &RustForgeError) -> String {
        #[cfg(feature = "error-pages")]
        if self.custom_pages.contains_key(&error.status_code()) {
            // Run the async engine on a separate runtime when called from
            // synchronous middleware, including current-thread Tokio runtimes.
            if let Some(html) = std::thread::scope(|scope| {
                std::thread::Builder::new()
                    .name("rf-error-page".into())
                    .spawn_scoped(scope, || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .ok()?
                            .block_on(self.render_custom_template(error))
                    })
                    .ok()?
                    .join()
                    .ok()?
            }) {
                return html;
            }
        }
        self.render_prod_page(error)
    }

    /// Render with Blade without blocking an async server thread.
    pub async fn render_async(&self, error: &RustForgeError) -> String {
        #[cfg(feature = "error-pages")]
        if let Some(html) = self.render_custom_template(error).await {
            return html;
        }
        self.render_prod_page(error)
    }

    #[cfg(feature = "error-pages")]
    async fn render_custom_template(&self, error: &RustForgeError) -> Option<String> {
        use std::path::Path;

        // The path is host application configuration. Blade templates are trusted
        // code and receive only the values the built-in public page uses.
        let status = error.status_code();
        let path = Path::new(self.custom_pages.get(&status)?);
        let filename = path.file_name()?.to_str()?;
        let name = filename
            .strip_suffix(".blade.html")
            .or_else(|| filename.strip_suffix(".html"))?;
        if name.is_empty() || name.contains('.') || !tokio::fs::metadata(path).await.ok()?.is_file()
        {
            return None;
        }
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let blade = rf_blade::BladeEngine::new(directory).ok()?;
        blade
            .render(
                name,
                serde_json::json!({
                    "status": status,
                    "title": get_status_title(status),
                    "message": get_user_friendly_message(status),
                    "error_id": public_error_id(error),
                }),
            )
            .await
            .ok()
    }

    /// Render production error page
    fn render_prod_page(&self, error: &RustForgeError) -> String {
        let status_code = error.status_code();
        let title = get_status_title(status_code);
        let message = get_user_friendly_message(status_code);
        let error_id = public_error_id(error);

        format!(
            r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Error {status_code} - {title}</title>
    <style>
        {prod_styles}
    </style>
</head>
<body>
    <div class="error-container">
        <div class="error-code">{status_code}</div>
        <h1 class="error-title">{title}</h1>
        <p class="error-message">{message}</p>
        <p class="request-id">Request ID: {error_id}</p>
        <div class="actions">
            <a href="/" class="btn btn-primary">Go to Homepage</a>
        </div>
    </div>
</body>
</html>"#,
            status_code = status_code,
            title = title,
            message = message,
            error_id = error_id,
            prod_styles = include_str!("styles/prod.css"),
        )
    }
}

impl Default for ErrorPages {
    fn default() -> Self {
        Self::new()
    }
}

/// Get title for HTTP status code
fn get_status_title(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

/// Get user-friendly message for status code
fn get_user_friendly_message(status: u16) -> &'static str {
    match status {
        400 => "The request could not be understood by the server. Please check your input.",
        401 => "You need to be authenticated to access this resource.",
        403 => "You don't have permission to access this resource.",
        404 => "The page you're looking for doesn't exist. It may have been moved or deleted.",
        405 => "This method is not allowed for the requested resource.",
        408 => "The request took too long to process. Please try again.",
        422 => "The data you provided couldn't be processed. Please check your input.",
        429 => "You've made too many requests. Please slow down and try again later.",
        500 => "Something went wrong on our end. We're working to fix it.",
        502 => "We couldn't reach our servers. Please try again in a moment.",
        503 => "The service is temporarily unavailable. Please try again later.",
        504 => "The server took too long to respond. Please try again.",
        _ => "An error occurred while processing your request.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::*;

    #[test]
    fn test_error_pages_creation() {
        let pages = ErrorPages::new();
        assert!(pages.custom_pages.is_empty());
    }

    #[test]
    fn test_set_custom_page() {
        let pages = ErrorPages::new().set_page(404, "errors/404.blade.php");

        assert_eq!(
            pages.custom_pages.get(&404),
            Some(&"errors/404.blade.php".to_string())
        );
    }

    #[test]
    fn test_render_404() {
        let pages = ErrorPages::new();
        let err = HttpError::not_found("User");
        let rf_err = RustForgeError::Http(err);

        let html = pages.render(&rf_err);

        assert!(html.contains("404"));
        assert!(html.contains("<!DOCTYPE html>"));
    }

    #[test]
    fn test_render_500() {
        let pages = ErrorPages::new();
        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        let html = pages.render(&err);

        assert!(html.contains("500"));
        assert!(html.contains("<!DOCTYPE html>"));
    }

    #[test]
    fn test_status_titles() {
        assert_eq!(get_status_title(404), "Not Found");
        assert_eq!(get_status_title(500), "Internal Server Error");
        assert_eq!(get_status_title(403), "Forbidden");
    }

    #[cfg(feature = "error-pages")]
    #[tokio::test]
    async fn blade_and_fallback_only_receive_public_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database.blade.html");
        std::fs::write(&path, "<h1>Custom {{ status }}</h1><p>{{ error_id }}</p>").unwrap();
        let pages = ErrorPages::new().set_page(500, path.to_str().unwrap());
        let mut context = crate::ErrorContext::new();
        context.error_id = "<script>private</script>".into();
        let error = RustForgeError::Database(
            DatabaseError::connection("private-host", "private-db", "private-user")
                .with_context(context),
        );
        for html in [pages.render(&error), pages.render_async(&error).await] {
            assert!(html.contains("Custom 500"));
            assert!(!html.contains("private"));
            assert!(!html.contains("<script>"));
        }
        std::fs::remove_file(path).unwrap();
        let html = pages.render_async(&error).await;
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(!html.contains("private"));
    }

    #[test]
    fn public_pages_replace_untrusted_correlation_ids() {
        let mut context = crate::ErrorContext::new();
        context.error_id = "<script>secret-id</script>".into();
        let error = RustForgeError::Database(
            DatabaseError::connection("private-host", "private-db", "private-user")
                .with_context(context),
        );
        for html in [
            ErrorPages::new().render(&error),
            crate::ProdErrorDisplay::new(&error).to_html_response(),
        ] {
            for secret in [
                "<script>",
                "secret-id",
                "private-host",
                "private-db",
                "private-user",
            ] {
                assert!(!html.contains(secret));
            }
        }
    }
}
