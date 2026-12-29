//! Native browser form failures with a 303 redirect and session flash data.

use crate::{
    form_request::{finish_submission, prepare_request},
    FormRequest, FormRequestError, ValidationErrors, Validator,
};
use axum::{
    extract::{FromRequest, Request},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use rf_web::SessionFacade;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_FLASH_FIELDS: usize = 16;
const MAX_FLASH_VALUE_BYTES: usize = 1024;
const MAX_FEEDBACK_BYTES: usize = 32 * 1024;

/// Configuration of a browser form validation failure.
#[derive(Clone, Debug)]
pub struct BrowserFormConfig {
    redirect: HeaderValue,
    bag: String,
    input: Vec<String>,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Invalid browser form configuration")]
pub struct BrowserFormConfigError;

impl BrowserFormConfig {
    /// Set a local path or local path and query for the failure redirect.
    pub fn new(location: &str) -> Result<Self, BrowserFormConfigError> {
        let uri = location
            .parse::<Uri>()
            .map_err(|_| BrowserFormConfigError)?;
        if !location.starts_with('/')
            || location.starts_with("//")
            || location.contains(['\\', '#'])
            || uri.scheme().is_some()
            || uri.authority().is_some()
        {
            return Err(BrowserFormConfigError);
        }
        Ok(Self {
            redirect: HeaderValue::from_str(location).map_err(|_| BrowserFormConfigError)?,
            bag: "default".into(),
            input: Vec::new(),
        })
    }

    pub fn bag(mut self, name: &str) -> Result<Self, BrowserFormConfigError> {
        if !valid_segment(name) {
            return Err(BrowserFormConfigError);
        }
        self.bag = name.to_owned();
        Ok(self)
    }

    /// Select scalar fields safe to repopulate. Paths use dotted segments.
    /// Credential and CSRF fields are rejected even when listed.
    pub fn flash_fields(mut self, paths: &[&str]) -> Result<Self, BrowserFormConfigError> {
        if paths.len() > MAX_FLASH_FIELDS || paths.iter().any(|path| !valid_flash_path(path)) {
            return Err(BrowserFormConfigError);
        }
        self.input = paths.iter().map(ToString::to_string).collect();
        Ok(self)
    }
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_flash_path(path: &str) -> bool {
    path.len() <= 256
        && path.split('.').all(|part| {
            valid_segment(part)
                && !matches!(
                    part.to_ascii_lowercase().replace('-', "_").as_str(),
                    "_token"
                        | "token"
                        | "csrf"
                        | "csrf_token"
                        | "password"
                        | "current_password"
                        | "password_confirmation"
                        | "new_password"
                        | "secret"
                        | "api_key"
                )
        })
}

/// Browser form extraction is opt-in on each request type.
pub trait BrowserFormRequest: FormRequest {
    fn browser_form() -> Result<BrowserFormConfig, BrowserFormConfigError>;
}

/// Validated form input with a browser redirect on validation errors.
/// Form requests that prefer JSON keep the structured API rejection.
pub struct BrowserValidated<T: BrowserFormRequest>(pub T::Validated);

/// A form's feedback in its own session and named error bag.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserFormFeedback {
    pub errors: ValidationErrors,
    pub old_input: BTreeMap<String, Value>,
}

impl BrowserFormFeedback {
    /// Read the current request's feedback. The session expires it after that request.
    pub fn current(bag: &str) -> Option<Self> {
        SessionFacade::id()?;
        if !valid_segment(bag) {
            return None;
        }
        serde_json::from_value(SessionFacade::get(&feedback_key(bag))?).ok()
    }
}

impl<T, S> FromRequest<S> for BrowserValidated<T>
where
    T: BrowserFormRequest + 'static,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let config = if is_browser_form(request.headers()) {
            Some(T::browser_form().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?)
        } else {
            None
        };
        let (form, validator, _) = prepare_request::<T, S>(request, state, false)
            .await
            .map_err(IntoResponse::into_response)?;
        match (finish_submission(form, &validator).await, config) {
            (Ok(form), _) => Ok(Self(form)),
            (Err(FormRequestError::ValidationFailed(errors)), Some(config)) => {
                Err(redirect_feedback(config, &validator, errors))
            }
            (Err(error), _) => Err(error.into_response()),
        }
    }
}

fn is_browser_form(headers: &HeaderMap) -> bool {
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.split(';').next())
        .is_some_and(|kind| {
            kind.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    let wants_preview =
        headers.contains_key("precognition") || headers.contains_key("precognition-validate-only");
    is_form && !wants_preview && !prefers_json(headers)
}

fn prefers_json(headers: &HeaderMap) -> bool {
    let mut json_quality = 0.0_f32;
    let mut html_quality = 0.0_f32;
    for value in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
    {
        for entry in value.split(',') {
            let mut parts = entry.split(';').map(str::trim);
            let Some(media) = parts.next().and_then(|value| value.split_once('/')) else {
                continue;
            };
            let quality = parts
                .find_map(|part| part.strip_prefix("q="))
                .map_or(1.0, |value| {
                    value
                        .parse()
                        .ok()
                        .filter(|q| (0.0..=1.0).contains(q))
                        .unwrap_or_default()
                });
            let (major, minor) = media;
            if major.eq_ignore_ascii_case("application")
                && (minor.eq_ignore_ascii_case("json")
                    || minor.to_ascii_lowercase().ends_with("+json"))
            {
                json_quality = json_quality.max(quality);
            } else if major.eq_ignore_ascii_case("text") && minor.eq_ignore_ascii_case("html") {
                html_quality = html_quality.max(quality);
            }
        }
    }
    json_quality > 0.0 && json_quality >= html_quality
}

fn feedback_key(bag: &str) -> String {
    format!("rf.validation.browser_feedback.{bag}")
}

fn redirect_feedback(
    config: BrowserFormConfig,
    validator: &Validator,
    errors: ValidationErrors,
) -> Response {
    if SessionFacade::id().is_none() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let old_input = config
        .input
        .into_iter()
        .filter_map(|path| {
            let value = validator.source_value(&path)?;
            match value {
                Value::String(text) if text.len() <= MAX_FLASH_VALUE_BYTES => {
                    Some((path, value.clone()))
                }
                Value::Number(_) | Value::Bool(_) => Some((path, value.clone())),
                _ => None,
            }
        })
        .collect();
    let Ok(mut feedback) = serde_json::to_value(BrowserFormFeedback { errors, old_input }) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if feedback.to_string().len() > MAX_FEEDBACK_BYTES {
        feedback = serde_json::json!({
            "errors": {"errors": {"form": [{"code": "validation", "message": "Check the submitted form"}]}},
            "old_input": {},
        });
    }
    SessionFacade::flash(feedback_key(&config.bag), feedback);
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, config.redirect),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
        .into_response()
}
