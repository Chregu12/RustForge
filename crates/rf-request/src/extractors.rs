//! Axum extractor that parses the request body/query into a [`Request`].
//!
//! Populates `Request.fields` from the query string plus the body
//! (`application/json`, `application/x-www-form-urlencoded`, or
//! `multipart/form-data` text parts), and `Request` files from multipart file
//! parts — so handler-side `request.get(..)` / `request.file(..)` are real.

use crate::{error::RequestError, upload::UploadedFile, Request};
use axum::{
    body::Body,
    extract::{multipart::MultipartError, FromRequest, Multipart, Request as AxumRequest},
    http::{Request as HttpRequest, StatusCode},
    RequestExt,
};
use serde_json::Value;
use std::collections::HashMap;

/// Extractor marker for the [`Request`] type (the impl below is what does the work).
pub struct RequestExtractor;

// Independent hard ceiling across supported body types. Axum's route limit
// may be lower, including its default limit when no layer configures one.
const MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

fn map_body_error(err: axum::Error) -> RequestError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(error) = source {
        if error.is::<http_body_util::LengthLimitError>() {
            return RequestError::PayloadTooLarge("Request body is too large".into());
        }
        source = error.source();
    }
    RequestError::InvalidBody(err.to_string())
}

/// Map an axum [`MultipartError`] to a [`RequestError`], preserving the 413 that
/// axum assigns to a field/stream that exceeds the configured body limit (rather
/// than flattening every multipart failure to a generic 400).
fn map_multipart_error(err: MultipartError) -> RequestError {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        RequestError::PayloadTooLarge("Request body is too large".into())
    } else {
        RequestError::InvalidBody(err.to_string())
    }
}

/// Parse a urlencoded string (query or form body) into string fields.
fn merge_urlencoded(fields: &mut HashMap<String, Value>, input: &str) {
    if let Ok(pairs) = serde_urlencoded::from_str::<Vec<(String, String)>>(input) {
        for (k, v) in pairs {
            fields.insert(k, Value::String(v));
        }
    }
}

/// Parse an incoming request into `(fields, files, rebuilt_inner_request)`.
///
/// Shared by the [`Request`] extractor and the `capture_request` middleware, so
/// both populate identical fields/files from JSON, query, form and multipart.
///
/// The returned inner request is rebuilt with its original headers/method/uri/
/// extensions. For JSON and urlencoded bodies the buffered bytes are re-inserted
/// as the body, so a downstream body extractor still sees the real body; the
/// multipart path is drained and rebuilt with an empty body. Other media types
/// keep their original streaming body for endpoints such as file storage.
pub async fn parse_request<S>(
    req: AxumRequest,
    state: &S,
) -> Result<
    (
        HashMap<String, Value>,
        HashMap<String, UploadedFile>,
        HttpRequest<Body>,
    ),
    RequestError,
>
where
    S: Send + Sync,
{
    let (parts, body) = req.into_parts();
    if parts
        .headers
        .get_all("content-type")
        .iter()
        .nth(1)
        .is_some()
    {
        return Err(RequestError::InvalidBody(
            "Multiple Content-Type headers".into(),
        ));
    }
    let content_type = parts
        .headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    let mut fields = HashMap::new();
    if let Some(query) = parts.uri.query() {
        merge_urlencoded(&mut fields, query);
    }

    // Body values override query on key collision. Read the entire body
    // under both limits before parsing: Multipart can stop at the ending
    // boundary while bytes after that boundary still count toward the limit.
    let json = content_type == "application/json"
        || content_type
            .strip_prefix("application/")
            .and_then(|subtype| subtype.strip_suffix("+json"))
            .is_some_and(|subtype| !subtype.is_empty() && !subtype.contains('/'));
    let form = content_type == "application/x-www-form-urlencoded";
    let multipart = content_type == "multipart/form-data";
    let mut files = HashMap::new();
    if !(json || form || multipart) {
        return Ok((fields, files, HttpRequest::from_parts(parts, body)));
    }
    let (parts, body) = AxumRequest::from_parts(parts, body)
        .with_limited_body()
        .into_parts();
    let bytes = axum::body::to_bytes(body, MAX_BODY_SIZE)
        .await
        .map_err(map_body_error)?;
    let downstream_body = if json {
        if !bytes.is_empty() {
            let json: Value = serde_json::from_slice(&bytes)
                .map_err(|error| RequestError::InvalidBody(error.to_string()))?;
            match json {
                Value::Object(map) => fields.extend(map),
                _ => return Err(RequestError::InvalidBody("Expected JSON object".into())),
            }
        }
        Body::from(bytes)
    } else if form {
        merge_urlencoded(&mut fields, &String::from_utf8_lossy(&bytes));
        Body::from(bytes)
    } else {
        let request = AxumRequest::from_parts(parts.clone(), Body::from(bytes));
        let mut multipart = Multipart::from_request(request, state)
            .await
            .map_err(|error| RequestError::InvalidBody(error.to_string()))?;

        while let Some(field) = multipart.next_field().await.map_err(map_multipart_error)? {
            let Some(name) = field.name().map(str::to_string) else {
                continue;
            };
            if let Some(filename) = field.file_name().map(str::to_string) {
                let content_type = field.content_type().map(str::to_string);
                let data = field.bytes().await.map_err(map_multipart_error)?;
                files.insert(
                    name.clone(),
                    UploadedFile::new(name, Some(filename), content_type, data),
                );
            } else {
                let text = field.text().await.map_err(map_multipart_error)?;
                fields.insert(name, Value::String(text));
            }
        }
        Body::empty()
    };

    Ok((
        fields,
        files,
        HttpRequest::from_parts(parts, downstream_body),
    ))
}

impl<S> FromRequest<S> for Request
where
    S: Send + Sync,
{
    type Rejection = RequestError;

    async fn from_request(req: AxumRequest, state: &S) -> Result<Self, Self::Rejection> {
        let (fields, files, inner) = parse_request(req, state).await?;
        Ok(Request::new(inner).with_fields(fields).with_files(files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http::Request as HttpRequest;

    #[tokio::test]
    async fn test_extract_json_request() {
        let http_req = HttpRequest::builder()
            .method("POST")
            .uri("/test")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name": "John", "age": 30}"#))
            .unwrap();

        let request = Request::from_request(http_req, &()).await.unwrap();
        assert_eq!(request.get::<String>("name").unwrap(), "John");
        assert_eq!(request.get::<u32>("age").unwrap(), 30);
    }

    #[tokio::test]
    async fn opaque_requests_keep_the_stream_for_the_handler() {
        for mime in [
            None,
            Some("application/octet-stream"),
            Some("text/plain; note=application/json"),
            Some("application/json-seq"),
        ] {
            let mut request = HttpRequest::builder().uri("/upload?token=one");
            if let Some(mime) = mime {
                request = request.header("content-type", mime);
            }
            let request = request.body(Body::from(vec![0, 123, 255])).unwrap();
            let (fields, _, inner) = parse_request(request, &()).await.unwrap();
            assert_eq!(fields["token"], "one");
            assert_eq!(
                &axum::body::to_bytes(inner.into_body(), 3).await.unwrap()[..],
                &[0, 123, 255]
            );
        }
    }

    #[tokio::test]
    async fn structured_json_is_replayed_and_ambiguous_media_types_are_rejected() {
        let data = r#"{"name":"Zürich"}"#;
        let request = HttpRequest::builder()
            .header("content-type", "Application/Vnd.Api+Json; charset=utf-8")
            .body(Body::from(data))
            .unwrap();
        let (fields, _, inner) = parse_request(request, &()).await.unwrap();
        assert_eq!(fields["name"], "Zürich");
        assert_eq!(
            axum::body::to_bytes(inner.into_body(), 1024).await.unwrap(),
            data
        );
        let duplicate = HttpRequest::builder()
            .header("content-type", "text/plain")
            .header("content-type", "application/json")
            .body(Body::from(data))
            .unwrap();
        assert!(matches!(
            parse_request(duplicate, &()).await,
            Err(RequestError::InvalidBody(_))
        ));
    }

    #[tokio::test]
    async fn test_extract_query_params() {
        let http_req = HttpRequest::builder()
            .method("GET")
            .uri("/search?q=rust&page=2")
            .body(Body::empty())
            .unwrap();

        let request = Request::from_request(http_req, &()).await.unwrap();
        assert_eq!(request.get::<String>("q").unwrap(), "rust");
        assert_eq!(request.get::<String>("page").unwrap(), "2");
    }

    #[tokio::test]
    async fn test_extract_form_urlencoded() {
        let http_req = HttpRequest::builder()
            .method("POST")
            .uri("/submit")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("title=Hello&body=World"))
            .unwrap();

        let request = Request::from_request(http_req, &()).await.unwrap();
        assert_eq!(request.get::<String>("title").unwrap(), "Hello");
        assert_eq!(request.get::<String>("body").unwrap(), "World");
    }

    #[tokio::test]
    async fn test_extract_multipart_text_and_file() {
        let boundary = "X-BOUNDARY";
        let body = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nHi\r\n\
             --{b}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.txt\"\r\n\
             Content-Type: text/plain\r\n\r\nFILEDATA\r\n--{b}--\r\n",
            b = boundary
        );
        let http_req = HttpRequest::builder()
            .method("POST")
            .uri("/upload")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();

        let request = Request::from_request(http_req, &()).await.unwrap();
        // text field parsed into fields
        assert_eq!(request.get::<String>("title").unwrap(), "Hi");
        // file part parsed into files
        let file = request.file("image").expect("image file present");
        assert_eq!(file.filename(), Some("a.txt"));
        assert_eq!(file.bytes(), b"FILEDATA");
        assert_eq!(file.size(), 8);
    }
}
