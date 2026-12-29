use crate::view::View;
use axum::response::{Html, IntoResponse, Response};
use http::StatusCode;

/// An HTTP response containing a rendered view
///
/// This integrates views with Axum's response system.
///
/// # Example
///
/// ```rust,no_run
/// use rf_view::View;
/// use serde_json::json;
/// use axum::response::IntoResponse;
///
/// async fn index() -> impl IntoResponse {
///     View::make("home", json!({
///         "title": "Home",
///         "user": "John Doe"
///     }))
/// }
/// ```
pub struct ViewResponse {
    pub(crate) view: View,
}

impl IntoResponse for ViewResponse {
    fn into_response(self) -> Response {
        match self.view.render_now() {
            Ok(html) => Html(html).into_response(),
            Err(error) => {
                tracing::error!(%error, "View rendering failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html("<h1>500 Internal Server Error</h1>"),
                )
                    .into_response()
            }
        }
    }
}

impl IntoResponse for View {
    fn into_response(self) -> Response {
        ViewResponse { view: self }.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responds_outside_of_a_tokio_runtime() {
        crate::engine::init_test_views();
        let data = serde_json::json!({"title": "test"});
        let response = IntoResponse::into_response(View::make("pages.greeting", data));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[http::header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_view_returns_a_generic_html_error() {
        crate::engine::init_test_views();
        let response = IntoResponse::into_response(View::make("private.missing", ()));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"<h1>500 Internal Server Error</h1>");
    }
}
