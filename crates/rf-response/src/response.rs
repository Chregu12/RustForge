//! Response builder implementation

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response as AxumResponse},
};
use bytes::Bytes;
use futures::Stream;
use serde::Serialize;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Response builder
pub struct Response;

#[derive(Clone)]
struct FlashMessages(Vec<(String, String)>);

/// Consume pending session messages at the middleware boundary. These values
/// are server-side response extensions and are never HTTP headers.
pub fn take_flash(response: &mut AxumResponse) -> Vec<(String, String)> {
    response
        .extensions_mut()
        .remove::<FlashMessages>()
        .map(|messages| messages.0)
        .unwrap_or_default()
}

impl Response {
    /// Start a response with a numeric HTTP status. Invalid codes fail closed
    /// without sending a potentially sensitive response body.
    pub fn status(code: u16) -> ResponseBuilder {
        let mut response = ResponseBuilder::new();
        match StatusCode::from_u16(code) {
            Ok(status) => response.status(status),
            Err(_) => {
                response.invalid = true;
                response
            }
        }
    }

    /// Stream a regular file already authorized by the application. The
    /// caller may provide a trusted content type using the response builder.
    pub fn file(path: impl AsRef<std::path::Path>) -> ResponseBuilder {
        ResponseBuilder::new()
            .file_body(crate::download::open_sync(path.as_ref()))
            .header("content-type", "application/octet-stream")
            .header("x-content-type-options", "nosniff")
            .header("content-disposition", "inline")
    }

    /// Create a JSON response
    pub fn json<T: Serialize>(data: &T) -> ResponseBuilder {
        ResponseBuilder::new().json(data).status(StatusCode::OK)
    }

    /// Create a redirect response
    pub fn redirect(url: impl Into<String>) -> ResponseBuilder {
        ResponseBuilder::new().redirect(url)
    }

    /// Redirect "back" to the previous page.
    ///
    /// Without access to the incoming request's `Referer` header this falls back
    /// to the site root (`/`). Use [`Response::back_or`] to choose a different
    /// fallback destination.
    pub fn back() -> ResponseBuilder {
        ResponseBuilder::new().redirect("/")
    }

    /// Redirect "back", using `fallback` as the destination when no previous
    /// page is known.
    pub fn back_or(fallback: impl Into<String>) -> ResponseBuilder {
        ResponseBuilder::new().redirect(fallback)
    }

    /// Open an authorized local file synchronously and stream its contents on Tokio.
    /// In async handlers prefer [`Response::download_async`].
    pub fn download(path: impl Into<String>, filename: impl Into<String>) -> ResponseBuilder {
        ResponseBuilder::new().download(path, filename)
    }

    /// Asynchronously open an authorized regular file and stream it in 64 KiB
    /// chunks. Resolve user-visible identifiers to trusted paths before calling.
    pub async fn download_async(
        path: impl AsRef<std::path::Path>,
        filename: impl AsRef<str>,
    ) -> ResponseBuilder {
        ResponseBuilder::new().download_async(path, filename).await
    }

    /// Send a generated attachment without buffering the complete stream.
    pub fn stream_download<S>(stream: S, filename: impl AsRef<str>) -> ResponseBuilder
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        ResponseBuilder::new().stream_download(stream, filename)
    }

    /// Create a streaming response
    pub fn stream<S>(stream: S) -> ResponseBuilder
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        ResponseBuilder::new().stream(stream)
    }

    /// Create a no-content response
    pub fn no_content() -> ResponseBuilder {
        ResponseBuilder::new().status(StatusCode::NO_CONTENT)
    }

    /// Create a plain text response
    pub fn text(text: impl Into<String>) -> ResponseBuilder {
        ResponseBuilder::new().text(text).status(StatusCode::OK)
    }

    /// Render an HTML view template and return it as a `text/html` response.
    ///
    /// Loads `resources/views/<name>.blade.html` (dots in `name` become path
    /// separators, e.g. `"users.index"`), interpolates `{{ var }}` placeholders
    /// from `data`, and returns the rendered HTML. See [the view module](mod@crate::view) for the
    /// free-function form and rendering details.
    ///
    /// ```no_run
    /// use rf_response::Response;
    /// let resp = Response::view("home", serde_json::json!({ "title": "Welcome" }));
    /// ```
    pub fn view<T: Serialize>(name: impl Into<String>, data: T) -> crate::view::ViewResponse {
        crate::view::ViewResponse::new(name, data)
    }
}

/// Response builder for constructing responses
pub struct ResponseBuilder {
    status: StatusCode,
    headers: HeaderMap,
    body: Option<Body>,
    flash_data: Vec<(String, String)>,
    invalid: bool,
}

impl ResponseBuilder {
    pub fn new() -> Self {
        Self {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: None,
            flash_data: Vec::new(),
            invalid: false,
        }
    }

    /// Set the status code
    pub fn status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    /// Add a header
    pub fn header(mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        if let (Ok(name), Ok(val)) = (
            key.as_ref().parse::<header::HeaderName>(),
            HeaderValue::from_str(value.as_ref()),
        ) {
            self.headers.insert(name, val);
        } else {
            self.invalid = true;
        }
        self
    }

    /// Set JSON body
    pub fn json<T: Serialize>(mut self, data: &T) -> Self {
        if let Ok(json) = serde_json::to_vec(data) {
            self.headers.remove(header::CONTENT_LENGTH);
            self.body = Some(Body::from(json));
            self = self.header("content-type", "application/json");
        } else {
            self.invalid = true;
        }
        self
    }

    /// Set plain text body
    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.headers.remove(header::CONTENT_LENGTH);
        self.body = Some(Body::from(text.into()));
        self = self.header("content-type", "text/plain");
        self
    }

    /// Set redirect
    pub fn redirect(mut self, url: impl Into<String>) -> Self {
        self.status = StatusCode::FOUND;
        self = self.header("location", url.into());
        self
    }

    fn attachment(mut self, filename: &str) -> Self {
        self.headers.remove(header::CONTENT_LENGTH);
        let Some(value) = crate::download::disposition(filename) else {
            self.invalid = true;
            return self;
        };
        self.header("content-disposition", value)
            .header("content-type", "application/octet-stream")
    }

    /// Open a regular file on the calling thread and stream it on Tokio.
    pub fn download(self, path: impl Into<String>, filename: impl Into<String>) -> Self {
        let response = self.attachment(&filename.into());
        if response.invalid {
            return response;
        }
        response.file_body(crate::download::open_sync(std::path::Path::new(
            &path.into(),
        )))
    }

    /// Open and stream a regular file asynchronously. The filename is the
    /// display name. The path must already be authorized by the application.
    pub async fn download_async(
        self,
        path: impl AsRef<std::path::Path>,
        filename: impl AsRef<str>,
    ) -> Self {
        let response = self.attachment(filename.as_ref());
        if response.invalid {
            return response;
        }
        response.file_body(crate::download::open(path.as_ref()).await)
    }

    fn file_body(mut self, file: Option<(tokio::fs::File, u64)>) -> Self {
        if let Some((file, len)) = file {
            self.stream(crate::download::chunks(file, len))
                .header("content-length", len.to_string())
        } else {
            self.body = Some(Body::empty());
            self.status(StatusCode::NOT_FOUND)
        }
    }

    /// Stream generated bytes with a safe attachment filename.
    pub fn stream_download<S>(self, stream: S, filename: impl AsRef<str>) -> Self
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        self.attachment(filename.as_ref()).stream(stream)
    }

    /// Set streaming body
    pub fn stream<S>(mut self, stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
    {
        self.headers.remove(header::CONTENT_LENGTH);
        self.body = Some(Body::from_stream(stream));
        self
    }

    /// Store a string for the next request using the RustForge session middleware.
    /// Without a session layer the pending value stays local to this response.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.flash_data.push((key.into(), value.into()));
        self
    }

    /// Build the response
    pub fn build(self) -> AxumResponse {
        if self.invalid {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        let mut response = AxumResponse::new(self.body.unwrap_or_else(Body::empty));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;

        if !self.flash_data.is_empty() {
            response
                .extensions_mut()
                .insert(FlashMessages(self.flash_data));
        }

        response
    }
}

impl Default for ResponseBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoResponse for ResponseBuilder {
    fn into_response(self) -> AxumResponse {
        self.build()
    }
}

// ============================================================================
// Global helper functions (Laravel-style free functions)
//
// These mirror the `Response` constructors as bare functions so handlers can
// write `json(data)` / `download(path)` directly. Each returns a
// [`ResponseBuilder`], which implements [`IntoResponse`].
// ============================================================================

/// Build a JSON response from any [`Serialize`] value.
///
/// ```
/// use rf_response::json;
/// let resp = json(serde_json::json!({"ok": true}));
/// ```
pub fn json<T: Serialize>(data: T) -> ResponseBuilder {
    Response::json(&data)
}

/// Redirect to `url` (302 Found).
///
/// ```
/// use rf_response::redirect;
/// let resp = redirect("/dashboard");
/// ```
pub fn redirect(url: impl Into<String>) -> ResponseBuilder {
    Response::redirect(url)
}

/// Redirect "back" to the previous page, falling back to the site root (`/`).
///
/// ```
/// use rf_response::back;
/// let resp = back();
/// ```
pub fn back() -> ResponseBuilder {
    Response::back()
}

/// Serve a file download. The `Content-Disposition` filename is derived from the
/// path's final component (falling back to `"download"`).
///
/// ```no_run
/// use rf_response::download;
/// let resp = download("/var/www/report.pdf");
/// ```
pub fn download(path: impl Into<String>) -> ResponseBuilder {
    let path = path.into();
    let filename = std::path::Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    Response::download(path, filename)
}

/// Serve an authorized regular file using its final path component as the display name.
pub async fn download_async(path: impl AsRef<std::path::Path>) -> ResponseBuilder {
    let path = path.as_ref();
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    Response::download_async(path, filename).await
}

/// Stream body wrapper
pub struct StreamBody<S> {
    stream: S,
}

impl<S> StreamBody<S> {
    pub fn new(stream: S) -> Self {
        Self { stream }
    }
}

impl<S> Stream for StreamBody<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.stream).poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_response() {
        let response = Response::json(&serde_json::json!({"status": "ok"})).build();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("content-type").is_some());
    }

    #[test]
    fn test_redirect_response() {
        let response = Response::redirect("/dashboard").build();

        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers().get("location").unwrap(), "/dashboard");
    }

    #[test]
    fn test_download_response() {
        let response = Response::download("/path/to/file.pdf", "invoice.pdf").build();

        let content_disposition = response
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap();

        assert!(content_disposition.contains("invoice.pdf"));
        assert!(content_disposition.contains("attachment"));
    }

    #[test]
    fn test_no_content_response() {
        let response = Response::no_content().build();

        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[test]
    fn test_flash_data() {
        let mut response = Response::redirect("/dashboard")
            .with("success", "Profile updated!")
            .build();

        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(!response
            .headers()
            .keys()
            .any(|key| key.as_str().starts_with("x-flash")));
        assert_eq!(
            take_flash(&mut response),
            [("success".into(), "Profile updated!".into())]
        );
        assert!(take_flash(&mut response).is_empty());
    }

    #[tokio::test]
    async fn malformed_responses_do_not_send_a_stale_body_or_a_success_status() {
        let data = std::collections::HashMap::from([((1, 2), "secret")]);
        let response = Response::text("previous secret")
            .json(&data)
            .status(StatusCode::CREATED)
            .with("notice", "secret")
            .build();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.extensions().get::<FlashMessages>().is_none());
        assert!(axum::body::to_bytes(response.into_body(), 64)
            .await
            .unwrap()
            .is_empty());
        let invalid = Response::redirect("/ok\r\nInjected: secret").build();
        assert_eq!(invalid.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!invalid.headers().contains_key(header::LOCATION));
    }
}
