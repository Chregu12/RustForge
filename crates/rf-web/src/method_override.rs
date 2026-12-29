//! Opt-in HTML form method overriding before Axum matches a route.

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use tower::Layer;

const MAX_FIELDS: usize = 256;

/// The transport method presented by the client before an override.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OriginalMethod(pub Method);

/// Enable the hidden `_method` field for POSTed HTML forms.
/// Mount session, CSRF and authorization on the inner application router.
#[derive(Clone, Copy, Debug)]
pub struct MethodOverride {
    max_body_bytes: usize,
}

impl Default for MethodOverride {
    fn default() -> Self {
        Self::new(2 * 1024 * 1024)
    }
}

impl MethodOverride {
    pub const fn new(max_body_bytes: usize) -> Self {
        Self { max_body_bytes }
    }

    /// Wrap the fully configured router immediately before serving it.
    /// The outer router dispatches every request through the form layer
    /// so the inner router matches the effective HTTP method.
    pub fn wrap(self, router: Router) -> Router {
        Router::new()
            .fallback_service(middleware::from_fn_with_state(self, override_method).layer(router))
    }
}

/// Generate a hidden HTML field for an overridable method.
pub fn method_field(method: &Method) -> Option<&'static str> {
    match *method {
        Method::PUT => Some(r#"<input type="hidden" name="_method" value="PUT">"#),
        Method::PATCH => Some(r#"<input type="hidden" name="_method" value="PATCH">"#),
        Method::DELETE => Some(r#"<input type="hidden" name="_method" value="DELETE">"#),
        _ => None,
    }
}

async fn override_method(
    State(configuration): State<MethodOverride>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method() != Method::POST {
        return next.run(request).await;
    }
    let mut types = request.headers().get_all(header::CONTENT_TYPE).iter();
    let Some(kind) = types
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
    else {
        return next.run(request).await;
    };
    let multipart = kind.eq_ignore_ascii_case("multipart/form-data");
    if !multipart && !kind.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return next.run(request).await;
    }
    if types.next().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if request
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| value != "identity")
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let body = std::mem::take(request.body_mut());
    let Ok(bytes) = to_bytes(body, configuration.max_body_bytes).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let method = if multipart {
        multipart_method(request.headers().clone(), bytes.clone()).await
    } else {
        urlencoded_method(&bytes)
    };
    match method {
        Ok(Some(method)) => {
            *request.method_mut() = method;
            request
                .extensions_mut()
                .insert(OriginalMethod(Method::POST));
        }
        Ok(None) => {}
        Err(status) => return status.into_response(),
    }
    *request.body_mut() = Body::from(bytes);
    next.run(request).await
}

fn parse_method(field: &str, method: &mut Option<Method>) -> Result<(), StatusCode> {
    if method.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    *method = Some(match field.to_ascii_uppercase().as_str() {
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => return Err(StatusCode::BAD_REQUEST),
    });
    Ok(())
}

fn urlencoded_method(bytes: &[u8]) -> Result<Option<Method>, StatusCode> {
    let mut method = None;
    for (index, (name, value)) in url::form_urlencoded::parse(bytes).enumerate() {
        if index >= MAX_FIELDS {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        if name == "_method" {
            parse_method(&value, &mut method)?;
        } else if name.starts_with("_method[") {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(method)
}

async fn multipart_method(
    headers: axum::http::HeaderMap,
    bytes: Bytes,
) -> Result<Option<Method>, StatusCode> {
    let mut copy = Request::new(Body::from(bytes));
    *copy.headers_mut() = headers;
    DefaultBodyLimit::disable().apply(&mut copy);
    let mut multipart = Multipart::from_request(copy, &())
        .await
        .map_err(|error| error.status())?;
    let mut method = None;
    let mut fields = 0;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| error.status())?
    {
        fields += 1;
        if fields > MAX_FIELDS {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        match field.name() {
            Some("_method") if field.file_name().is_none() => {
                let value = field.bytes().await.map_err(|error| error.status())?;
                let value = std::str::from_utf8(&value).map_err(|_| StatusCode::BAD_REQUEST)?;
                parse_method(value, &mut method)?;
            }
            Some(name) if name == "_method" || name.starts_with("_method[") => {
                return Err(StatusCode::BAD_REQUEST);
            }
            _ => {}
        }
    }
    Ok(method)
}
