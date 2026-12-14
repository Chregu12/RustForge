//! Axum extractors for automatic validation
//!
//! Extract a typed JSON body or the fields checked by a validation middleware.

use crate::{error::ValidationErrors, ValidatedData};
use axum::{
    extract::{FromRequest, FromRequestParts, Request},
    http::{request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use validator::Validate;

/// Read only the values checked by a middleware such as `Precognition::json`.
/// Missing middleware is a server configuration error. Never fall back to raw input.
impl<S: Send + Sync> FromRequestParts<S> for ValidatedData {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

/// JSON extractor with automatic validation
///
/// # Example
///
/// ```ignore
/// use rf_validation::{ValidatedJson, Validate};
/// use serde::Deserialize;
///
/// #[derive(Debug, Deserialize, Validate)]
/// struct CreateUser {
///     #[validate(email)]
///     email: String,
///
///     #[validate(length(min = 8))]
///     password: String,
/// }
///
/// async fn create_user(
///     ValidatedJson(user): ValidatedJson<CreateUser>,
/// ) -> String {
///     format!("Created user: {}", user.email)
/// }
/// ```
pub struct ValidatedJson<T>(pub T);

impl<T, S> FromRequest<S> for ValidatedJson<T>
where
    T: DeserializeOwned + Validate + Send,
    S: Send + Sync,
{
    type Rejection = ValidationRejection;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // Extract JSON body
        let Json(value) =
            Json::<T>::from_request(req, state)
                .await
                .map_err(|err| match err.status() {
                    StatusCode::PAYLOAD_TOO_LARGE => ValidationRejection::PayloadTooLarge,
                    StatusCode::UNSUPPORTED_MEDIA_TYPE => ValidationRejection::UnsupportedMediaType,
                    _ => ValidationRejection::JsonError(
                        "The JSON body does not match the expected input.".into(),
                    ),
                })?;

        // Validate
        value
            .validate()
            .map_err(|e| ValidationRejection::ValidationError(e.into()))?;

        Ok(ValidatedJson(value))
    }
}

/// Validation rejection type
#[derive(Debug)]
pub enum ValidationRejection {
    /// Body exceeded the configured Axum limit.
    PayloadTooLarge,
    /// Missing or incompatible JSON content type.
    UnsupportedMediaType,
    /// JSON deserialization error
    JsonError(String),
    /// Validation error
    ValidationError(ValidationErrors),
}

impl IntoResponse for ValidationRejection {
    fn into_response(self) -> Response {
        match self {
            Self::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(serde_json::json!({"error": "Request body too large"})),
            )
                .into_response(),
            Self::UnsupportedMediaType => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                Json(serde_json::json!({"error": "Expected a JSON content type"})),
            )
                .into_response(),
            ValidationRejection::JsonError(msg) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "Invalid JSON",
                    "message": msg,
                })),
            )
                .into_response(),

            ValidationRejection::ValidationError(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "type": "validation-failed",
                    "title": "Validation Failed",
                    "status": 422,
                    "detail": "One or more fields failed validation",
                    "errors": errors.field_errors(),
                })),
            )
                .into_response(),
        }
    }
}

// Integration tests moved to examples/validation-demo for easier testing
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validation_rejection_debug() {
        let rejection = ValidationRejection::JsonError("test error".to_string());
        assert!(format!("{:?}", rejection).contains("JsonError"));
    }
}
