//! Form Request Validation
//!
//! Provides Laravel-like form requests with automatic validation and authorization.

use crate::error::ValidationErrors;
use crate::validator::{Rule, Validator};
use async_trait::async_trait;
#[doc(hidden)]
pub use async_trait::async_trait as __form_request_async_trait;
use axum::{
    body::Bytes,
    extract::{Form, FromRequest, Request},
    http::{header::CONTENT_TYPE, request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;

/// Result type for form request validation
pub type FormRequestResult<T> = Result<T, FormRequestError>;

/// Errors that can occur during form request validation
#[derive(Debug)]
pub enum FormRequestError {
    /// Validation failed
    ValidationFailed(ValidationErrors),
    /// Authorization failed
    Unauthorized,
    /// Request body exceeded the Axum body limit
    PayloadTooLarge,
    /// Failed to parse request body
    InvalidBody(String),
    /// Missing required data
    MissingData(String),
}

impl IntoResponse for FormRequestError {
    fn into_response(self) -> Response {
        match self {
            FormRequestError::ValidationFailed(errors) => {
                (StatusCode::UNPROCESSABLE_ENTITY, Json(errors)).into_response()
            }
            FormRequestError::Unauthorized => {
                (StatusCode::FORBIDDEN, "Unauthorized").into_response()
            }
            FormRequestError::PayloadTooLarge => {
                (StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large").into_response()
            }
            FormRequestError::InvalidBody(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
            FormRequestError::MissingData(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
        }
    }
}

/// Validation rules for form requests
pub type ValidationRules = HashMap<&'static str, Vec<Box<dyn Rule>>>;

/// Custom validation messages
pub type ValidationMessages = HashMap<&'static str, &'static str>;

/// Trait for form requests with validation and authorization
#[async_trait]
pub trait FormRequest: DeserializeOwned + Send + Sized {
    /// The validated data type (usually Self)
    type Validated: Send;

    /// Apply the declared rules in [`Validated`]. Set this to `false` only
    /// when your `validate` implementation already applies those rules.
    const VALIDATE_DECLARED_RULES: bool = true;

    /// Define rules for JSON object fields. Dotted paths and array wildcards
    /// follow [`Validator::validate_nested`].
    fn rules(&self) -> ValidationRules;

    /// Select preview rules. By default these are identical to submission rules.
    fn preview_rules(&self) -> ValidationRules {
        self.rules()
    }

    /// Authorize against request context before reading the body. Applications
    /// can examine route extensions left by authentication middleware.
    fn authorize_request(_parts: &Parts) -> bool {
        true
    }

    /// Normalize the raw object before deserialization. This is useful for
    /// coercing URL-encoded strings into the typed request's field types.
    fn prepare_input(_data: &mut HashMap<String, Value>) {}

    /// Custom validation messages (optional)
    fn messages(&self) -> ValidationMessages {
        HashMap::new()
    }

    /// Authorize the request (optional)
    fn authorize(&self) -> bool {
        true
    }

    /// Perform additional validation and produce the handler input.
    async fn validate(self) -> FormRequestResult<Self::Validated>;

    /// Prepare for validation (hook for modifications)
    fn prepare_for_validation(&mut self) {}

    /// Reflect typed preparation in the input to the declared rules.
    ///
    /// The map starts with the original JSON object. Override this when
    /// [`Self::prepare_for_validation`] changes values used by declared rules.
    fn prepare_validation_data(&self, _data: &mut HashMap<String, Value>) {}

    /// Runs on submissions after declared rules succeed and before producing
    /// the typed result in `validate`. This hook is never run by Precognition.
    fn pass_validation(&mut self) {}

    /// Customize the response to a failure in the declared rules.
    fn fail_validation(&self, errors: ValidationErrors) -> FormRequestError {
        FormRequestError::ValidationFailed(errors)
    }
}

/// Validated form request extractor
///
/// Reads JSON and URL-encoded HTML forms using the Axum route body limit.
/// Runs request-context authorization before reading the body, followed by
/// typed authorization, preparation, declared rules and custom validation.
///
/// # Example
///
/// ```ignore
/// use rf_validation::{FormRequest, Validated};
/// use serde::Deserialize;
///
/// #[derive(Debug, Deserialize)]
/// struct CreateUserRequest {
///     email: String,
///     password: String,
///     name: String,
/// }
///
/// impl FormRequest for CreateUserRequest {
///     type Validated = Self;
///
///     fn rules(&self) -> ValidationRules {
///         // Define validation rules
///         HashMap::new()
///     }
///
///     async fn validate(self) -> FormRequestResult<Self::Validated> {
///         Ok(self)
///     }
/// }
///
/// async fn create_user(
///     Validated(request): Validated<CreateUserRequest>,
/// ) -> String {
///     format!("Created user: {}", request.email)
/// }
/// ```
pub struct Validated<T: FormRequest>(pub T::Validated);

impl<T, S> FromRequest<S> for Validated<T>
where
    T: FormRequest + 'static,
    S: Send + Sync,
{
    type Rejection = FormRequestError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (form_request, validator, _) = prepare_request::<T, S>(req, state, false).await?;
        finish_submission(form_request, &validator).await.map(Self)
    }
}

pub(crate) async fn finish_submission<T: FormRequest>(
    mut form: T,
    validator: &Validator,
) -> FormRequestResult<T::Validated> {
    if T::VALIDATE_DECLARED_RULES {
        if let Err(errors) = validator.validate_nested().await {
            return Err(form.fail_validation(errors));
        }
    }
    form.pass_validation();
    form.validate().await
}

/// Prepare the same request and validation data for full and preview requests.
pub(crate) async fn prepare_request<T: FormRequest, S: Send + Sync>(
    request: Request,
    state: &S,
    preview: bool,
) -> FormRequestResult<(T, Validator, Vec<&'static str>)> {
    #[cfg(feature = "localization")]
    let (request, locale) = crate::validator::request_translator(request).await;
    let (parts, body) = request.into_parts();
    if !T::authorize_request(&parts) {
        return Err(FormRequestError::Unauthorized);
    }
    let mut data = read_form(Request::from_parts(parts, body), state).await?;
    T::prepare_input(&mut data);
    let mut form: T = serde_json::from_value(Value::Object(data.clone().into_iter().collect()))
        .map_err(|_| FormRequestError::InvalidBody("Invalid typed form request".to_owned()))?;
    if !form.authorize() {
        return Err(FormRequestError::Unauthorized);
    }
    form.prepare_for_validation();

    let rules = if preview {
        form.preview_rules()
    } else if T::VALIDATE_DECLARED_RULES {
        form.rules()
    } else {
        HashMap::new()
    };
    if !rules.is_empty() {
        form.prepare_validation_data(&mut data);
    }
    let names = rules.keys().copied().collect();
    let mut validator = Validator::new(data);
    #[cfg(feature = "localization")]
    if let Some(locale) = locale {
        validator.localize(locale);
    }
    validator.rules(rules).messages(form.messages());
    Ok((form, validator, names))
}

async fn read_form<S: Send + Sync>(
    request: Request,
    state: &S,
) -> FormRequestResult<HashMap<String, Value>> {
    let is_urlencoded = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        });
    if is_urlencoded {
        let Form(pairs) = Form::<Vec<(String, String)>>::from_request(request, state)
            .await
            .map_err(|error| request_error(error.status(), "Invalid URL-encoded form"))?;
        let mut object = Value::Object(serde_json::Map::new());
        for (name, value) in pairs {
            use crate::precognition::form_data::{insert, path};
            if path(&name)
                .and_then(|segments| insert(&mut object, &segments, value))
                .is_none()
            {
                return Err(FormRequestError::InvalidBody(
                    "Invalid or duplicate form field".to_owned(),
                ));
            }
        }
        return serde_json::from_value(object)
            .map_err(|_| FormRequestError::InvalidBody("Expected an object".to_owned()));
    }

    let bytes = Bytes::from_request(request, state)
        .await
        .map_err(|error| request_error(error.status(), "Invalid form body"))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| FormRequestError::InvalidBody("Expected a JSON object".to_owned()))
}

fn request_error(status: StatusCode, message: &str) -> FormRequestError {
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        FormRequestError::PayloadTooLarge
    } else {
        FormRequestError::InvalidBody(message.to_owned())
    }
}

/// Helper to build validation rules fluently
pub struct RulesBuilder {
    rules: ValidationRules,
}

impl RulesBuilder {
    pub fn new() -> Self {
        Self {
            rules: HashMap::new(),
        }
    }

    pub fn add(mut self, field: &'static str, rules: Vec<Box<dyn Rule>>) -> Self {
        self.rules.insert(field, rules);
        self
    }

    pub fn build(self) -> ValidationRules {
        self.rules
    }
}

impl Default for RulesBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Helper to build custom messages fluently
pub struct MessagesBuilder {
    messages: ValidationMessages,
}

impl MessagesBuilder {
    pub fn new() -> Self {
        Self {
            messages: HashMap::new(),
        }
    }

    pub fn add(mut self, key: &'static str, message: &'static str) -> Self {
        self.messages.insert(key, message);
        self
    }

    pub fn build(self) -> ValidationMessages {
        self.messages
    }
}

impl Default for MessagesBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::RequiredRule;

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)] // deserialize-only fixture; fields are populated, not read
    struct TestRequest {
        email: String,
        name: String,
    }

    #[async_trait]
    impl FormRequest for TestRequest {
        type Validated = Self;

        fn rules(&self) -> ValidationRules {
            let mut rules = HashMap::new();
            rules.insert("email", vec![Box::new(RequiredRule) as Box<dyn Rule>]);
            rules
        }

        async fn validate(self) -> FormRequestResult<Self::Validated> {
            // Simple pass-through for testing
            Ok(self)
        }
    }

    #[test]
    fn test_rules_builder() {
        let rules = RulesBuilder::new()
            .add("email", vec![Box::new(RequiredRule) as Box<dyn Rule>])
            .build();

        assert_eq!(rules.len(), 1);
        assert!(rules.contains_key("email"));
    }

    #[test]
    fn test_messages_builder() {
        let messages = MessagesBuilder::new()
            .add("email.required", "Email is required")
            .add("name.required", "Name is required")
            .build();

        assert_eq!(messages.len(), 2);
        assert_eq!(messages.get("email.required"), Some(&"Email is required"));
    }

    #[tokio::test]
    async fn test_form_request_validation() {
        let request = TestRequest {
            email: "test@example.com".to_string(),
            name: "Test User".to_string(),
        };

        let result = request.validate().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_form_request_authorization() {
        let request = TestRequest {
            email: "test@example.com".to_string(),
            name: "Test User".to_string(),
        };

        assert!(request.authorize());
    }
}
