//! Opt-in JSON validation for Precognition requests.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use axum::{
    body::Body,
    extract::{FromRequest, Request},
    http::{
        header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING, VARY},
        HeaderMap, HeaderValue, StatusCode,
    },
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use rf_core::{AppError, ProblemDetails};
use rf_validation::{ValidationRules, Validator};
use serde_json::Value;

const PRECOGNITION: &str = "precognition";
const SUCCESS: &str = "precognition-success";
const VALIDATE_ONLY: &str = "precognition-validate-only";

type MiddlewareFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// Configures a JSON endpoint to validate both submissions and previews.
pub struct Precognition;

impl Precognition {
    /// Create a middleware function for `axum::middleware::from_fn`.
    ///
    /// The normal handler receives the checked fields through a
    /// `ValidatedData` extractor. This middleware consumes the
    /// JSON body. A request with `Precognition: true` only validates the input
    /// and never calls the inner service. Place authentication and authorization
    /// outside this middleware so both modes pass through them first.
    pub fn json<F>(rules: F) -> impl Fn(Request, Next) -> MiddlewareFuture + Clone + Send + Sync
    where
        F: Fn() -> ValidationRules + Send + Sync + 'static,
    {
        let rules = Arc::new(rules);
        move |request, next| {
            let rules = Arc::clone(&rules);
            Box::pin(async move { handle(request, next, &*rules).await })
        }
    }
}

async fn handle(request: Request, next: Next, rules: &impl Fn() -> ValidationRules) -> Response {
    let mode = match single_header(request.headers(), PRECOGNITION) {
        Ok(None | Some("false")) => Ok(false),
        Ok(Some("true")) => Ok(true),
        _ => Err(bad_request(
            "Precognition must be a single true or false value.",
        )),
    };

    let mut response = match mode {
        Ok(preview) => {
            let mut response = match validate(request, next, rules, preview).await {
                Ok(response) | Err(response) => response,
            };
            if preview {
                let headers = response.headers_mut();
                headers.insert(PRECOGNITION, HeaderValue::from_static("true"));
                headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            response
        }
        Err(error) => error.into_response(),
    };
    let headers = response.headers_mut();
    if !headers.get_all(VARY).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|name| {
                let name = name.trim();
                name == "*" || name.eq_ignore_ascii_case(PRECOGNITION)
            })
        })
    }) {
        headers.append(VARY, HeaderValue::from_static("Precognition"));
    }
    response
}

async fn validate(
    request: Request,
    next: Next,
    build_rules: &impl Fn() -> ValidationRules,
    preview: bool,
) -> Result<Response, Response> {
    let (mut parts, body) = request.into_parts();
    let only = if preview {
        single_header(&parts.headers, VALIDATE_ONLY).map_err(|()| {
            bad_request("Precognition-Validate-Only must be a single text value.").into_response()
        })?
    } else {
        None
    };

    let Json(value) = Json::<Value>::from_request(Request::from_parts(parts.clone(), body), &())
        .await
        .map_err(|error| match error.status() {
            StatusCode::PAYLOAD_TOO_LARGE => problem(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The request body exceeds the allowed size limit.",
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => problem(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "This endpoint requires a JSON request body.",
            ),
            _ => bad_request("The request body could not be parsed as JSON.").into_response(),
        })?;
    let Value::Object(fields) = value else {
        return Err(bad_request("The request body must be a JSON object.").into_response());
    };

    let mut rules = build_rules();
    if let Some(only) = only {
        let mut selected = HashMap::new();
        for field in only.split(',').map(str::trim) {
            if field.is_empty() {
                return Err(
                    bad_request("Precognition-Validate-Only must list known JSON fields.")
                        .into_response(),
                );
            }
            if selected.contains_key(field) {
                continue;
            }
            let Some((name, rules)) = rules.remove_entry(field) else {
                return Err(
                    bad_request("Precognition-Validate-Only must list known JSON fields.")
                        .into_response(),
                );
            };
            selected.insert(name, rules);
        }
        rules = selected;
    }

    let checked = Validator::quick_validate(fields.into_iter().collect(), rules)
        .await
        .map_err(|errors| AppError::from(errors).into_response())?;

    if preview {
        return Ok((StatusCode::NO_CONTENT, [(SUCCESS, "true")]).into_response());
    }

    parts.extensions.insert(checked);
    parts.headers.remove(CONTENT_LENGTH);
    parts.headers.remove(CONTENT_TYPE);
    parts.headers.remove(TRANSFER_ENCODING);
    Ok(next.run(Request::from_parts(parts, Body::empty())).await)
}

fn single_header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<Option<&'a str>, ()> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    value.to_str().map(Some).map_err(|_| ())
}

fn bad_request(message: &str) -> AppError {
    AppError::BadRequest {
        message: message.to_owned(),
    }
}

fn problem(status: StatusCode, detail: &str) -> Response {
    let title = status.canonical_reason().unwrap_or("Invalid request");
    (
        status,
        [(CONTENT_TYPE, "application/problem+json")],
        Json(ProblemDetails::new(status.as_u16(), title, detail)),
    )
        .into_response()
}
