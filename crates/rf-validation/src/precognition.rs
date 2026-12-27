//! Validation-only JSON and multipart requests for Axum write routes.

mod files;
pub(crate) mod form_data;

pub use files::{
    precognitive_files, precognitive_form_data, precognitive_multipart, precognitive_uploads,
    FilePreviewRule, FilePreviewRules, UploadPreviewRules, MULTIPART_JSON_FIELD,
};

/// Browser ES module for same-origin JSON and multipart previews.
///
/// Serve as `text/javascript` or import it into your application's asset build.
/// See the crate README for the client API and mounting instructions.
pub const PRECOGNITION_CLIENT_JS: &str = include_str!("precognition/client.mjs");

use crate::{
    field_path::patterns_intersect, form_request::prepare_request, validator::FieldMode,
    FormRequest, ValidationErrors, ValidationRules, Validator,
};
use axum::{
    extract::{FromRequest, Request},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::{collections::HashMap, future::Future};

const PRECOGNITION: &str = "precognition";
const VALIDATE_ONLY: &str = "precognition-validate-only";
const SUCCESS: &str = "precognition-success";
const MAX_SELECTION_LENGTH: usize = 4096;
const MAX_SELECTED_FIELDS: usize = 64;

/// Run JSON validation without invoking the route handler.
///
/// Apply with `axum::middleware::from_fn` and a rule factory.
/// A request marked `Precognition: true` receives 204 or field errors.
/// `Precognition-Validate-Only` accepts comma-separated exact rule names.
/// The validator keeps the full payload available to cross-field rules.
/// This mode accepts JSON objects. Normal requests continue through the route
/// with their original body and should use the same rule factory for validation.
///
/// Apply authorization, throttling and CSRF middleware outside this layer so
/// they also run on validation requests. Use rules safe to run without a write.
///
/// ```
/// use axum::{http::StatusCode, middleware, routing::post, Json, Router};
/// use rf_validation::{precognitive_json, rules::RequiredRule, Rule,
///     ValidationRejection, ValidationRules, Validator};
/// use serde_json::Value;
/// use std::collections::HashMap;
///
/// fn user_rules() -> ValidationRules {
///     HashMap::from([("email", vec![Box::new(RequiredRule) as Box<dyn Rule>])])
/// }
///
/// async fn store_user(Json(user): Json<HashMap<String, Value>>)
///     -> Result<StatusCode, ValidationRejection>
/// {
///     let _user = Validator::quick_validate(user, user_rules())
///         .await
///         .map_err(ValidationRejection::ValidationError)?;
///     Ok(StatusCode::CREATED)
/// }
///
/// let app: Router = Router::new()
///     .route("/users", post(store_user))
///     .route_layer(middleware::from_fn(|request, next| {
///         precognitive_json(request, next, user_rules)
///     }));
/// ```
pub async fn precognitive_json(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> ValidationRules + Send,
) -> Response {
    preview_json(request, next, rules, FieldMode::Flat).await
}

/// Run JSON Precognition for dotted rule paths and array wildcards.
///
/// Select exact paths such as `items.1.email` or wildcard paths such as
/// `items.*.email`. Every selector must resolve to at least one configured
/// field. Use [`Validator::quick_validate_nested`] for the complete write.
/// Like [`precognitive_json`], this layer requires application authorization
/// outside it and never passes a preview to the write handler.
pub async fn precognitive_json_nested(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> ValidationRules + Send,
) -> Response {
    preview_json(request, next, rules, FieldMode::Nested).await
}

/// Preview a typed `FormRequest` on the same endpoint as the write extractor.
/// Uses the same input, authorization and preparation hooks. The submission
/// result and its hooks are reserved for the normal request.
pub async fn precognitive_form_request<T: FormRequest>(request: Request, next: Next) -> Response {
    preview(request, next, |request| async {
        let headers = request.headers().clone();
        let (_, validator, rules) = match prepare_request::<T, _>(request, &(), true).await {
            Ok(prepared) => prepared,
            Err(error) => return error.into_response(),
        };
        let Some(fields) = select_fields(&headers, |field| {
            valid_nested_selector(field) && rules.iter().any(|rule| patterns_intersect(field, rule))
        }) else {
            return invalid_selection();
        };
        match validator.preview(FieldMode::Nested, &fields).await {
            None => invalid_selection(),
            Some(result) => validation_response(result),
        }
    })
    .await
}

async fn preview_json(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> ValidationRules + Send,
    mode: FieldMode,
) -> Response {
    preview(request, next, |request| {
        validate_request(request, rules(), mode)
    })
    .await
}

async fn preview<F>(request: Request, next: Next, validate: impl FnOnce(Request) -> F) -> Response
where
    F: Future<Output = Response>,
{
    let mut requests = request.headers().get_all(PRECOGNITION).iter();
    let first = requests.next();
    if first.is_none() && !request.headers().contains_key(VALIDATE_ONLY) {
        let mut response = next.run(request).await;
        add_vary_header(response.headers_mut());
        return response;
    }

    let response = if first.is_some_and(|value| value == "true") && requests.next().is_none() {
        validate(request).await
    } else {
        invalid_request(StatusCode::BAD_REQUEST, "Expected Precognition: true")
    };
    validation_headers(response)
}

async fn validate_request(request: Request, rules: ValidationRules, mode: FieldMode) -> Response {
    let Some(fields) = select_fields(request.headers(), |field| match mode {
        FieldMode::Flat => rules.contains_key(field),
        FieldMode::Nested => matches_nested_rule(field, &rules),
    }) else {
        return invalid_selection();
    };

    #[cfg(feature = "localization")]
    let (request, locale) = crate::validator::request_translator(request).await;
    let data = match Json::<HashMap<String, Value>>::from_request(request, &()).await {
        Ok(Json(data)) => data,
        Err(error) => return invalid_request(error.status(), "Expected a JSON object"),
    };

    let mut validator = Validator::new(data);
    #[cfg(feature = "localization")]
    if let Some(locale) = locale {
        validator.localize(locale);
    }
    validator.rules(rules);
    match validator.preview(mode, &fields).await {
        None => invalid_selection(),
        Some(result) => validation_response(result),
    }
}

fn valid_nested_selector(field: &str) -> bool {
    field
        .split('.')
        .all(|part| !part.is_empty() && (!part.contains('*') || part == "*"))
}

fn matches_nested_rule(field: &str, rules: &ValidationRules) -> bool {
    valid_nested_selector(field) && rules.keys().any(|rule| patterns_intersect(field, rule))
}

fn validation_response(result: Result<(), ValidationErrors>) -> Response {
    match result {
        Ok(()) => (StatusCode::NO_CONTENT, [(SUCCESS, "true")]).into_response(),
        Err(errors) => {
            let messages: HashMap<_, Vec<_>> = errors
                .errors
                .into_iter()
                .map(|(field, errors)| {
                    (
                        field,
                        errors.into_iter().map(|error| error.message).collect(),
                    )
                })
                .collect();
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "message": "Validation failed", "errors": messages })),
            )
                .into_response()
        }
    }
}

fn select_fields(headers: &HeaderMap, is_known: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let mut values = headers.get_all(VALIDATE_ONLY).iter();
    let Some(value) = values.next() else {
        return Some(Vec::new());
    };
    let value = value.to_str().ok()?;
    if values.next().is_some() || value.len() > MAX_SELECTION_LENGTH {
        return None;
    }
    let mut fields = Vec::new();
    for field in value.split(',').map(str::trim) {
        if fields.len() >= MAX_SELECTED_FIELDS || field.is_empty() || !is_known(field) {
            return None;
        }
        fields.push(field.to_owned());
    }
    Some(fields)
}

fn invalid_selection() -> Response {
    invalid_request(
        StatusCode::BAD_REQUEST,
        "Invalid validation field selection",
    )
}

fn invalid_request(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({ "message": message }))).into_response()
}

fn validation_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    add_vary_header(headers);
    headers.insert(PRECOGNITION, HeaderValue::from_static("true"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn add_vary_header(headers: &mut HeaderMap) {
    headers.append(
        header::VARY,
        HeaderValue::from_static("Precognition, Precognition-Validate-Only"),
    );
}
