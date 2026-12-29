//! Validation error types

use rf_core::error::AppError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Validation errors container
///
/// Contains validation errors grouped by field name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ValidationErrors {
    /// Field errors mapped by field name
    pub errors: HashMap<String, Vec<FieldError>>,
}

impl ValidationErrors {
    /// Create a new validation errors container
    pub fn new() -> Self {
        Self {
            errors: HashMap::new(),
        }
    }

    /// Add an error for a specific field
    pub fn add(&mut self, field: impl Into<String>, error: FieldError) {
        self.errors.entry(field.into()).or_default().push(error);
    }

    /// Check if there are any errors
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    /// Get errors for a specific field
    pub fn get(&self, field: &str) -> Option<&Vec<FieldError>> {
        self.errors.get(field)
    }

    /// Get all field errors
    pub fn field_errors(&self) -> &HashMap<String, Vec<FieldError>> {
        &self.errors
    }

    /// Create from internal validator errors
    pub fn from_validator_errors(errors: HashMap<String, Vec<String>>) -> Self {
        let mut validation_errors = Self::new();
        for (field, messages) in errors {
            for message in messages {
                validation_errors.add(field.clone(), FieldError::new("validation", message));
            }
        }
        validation_errors
    }
}

impl Default for ValidationErrors {
    fn default() -> Self {
        Self::new()
    }
}

/// Single field validation error
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FieldError {
    /// Error code (e.g., "email", "length", "required")
    pub code: String,

    /// Human-readable error message
    pub message: String,

    /// Optional parameters (e.g., min/max values)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<HashMap<String, serde_json::Value>>,
}

impl FieldError {
    /// Create a new field error
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            params: None,
        }
    }

    /// Add a parameter to the error
    pub fn with_param(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        if self.params.is_none() {
            self.params = Some(HashMap::new());
        }

        if let Ok(json_value) = serde_json::to_value(value) {
            self.params.as_mut().unwrap().insert(key.into(), json_value);
        }

        self
    }
}

/// Keep nested errors addressable by form clients, e.g. `contacts.1.email`.
impl From<validator::ValidationErrors> for ValidationErrors {
    fn from(errors: validator::ValidationErrors) -> Self {
        fn collect(
            target: &mut ValidationErrors,
            prefix: &str,
            source: validator::ValidationErrors,
        ) {
            use validator::ValidationErrorsKind;
            for (name, kind) in source.0 {
                let field = if prefix.is_empty() {
                    name.into_owned()
                } else {
                    format!("{prefix}.{name}")
                };
                match kind {
                    ValidationErrorsKind::Struct(child) => collect(target, &field, *child),
                    ValidationErrorsKind::List(children) => {
                        for (index, child) in children {
                            collect(target, &format!("{field}.{index}"), *child);
                        }
                    }
                    ValidationErrorsKind::Field(errors) => {
                        for error in errors {
                            let mut detail = FieldError::new(
                                error.code,
                                error.message.map(|m| m.into_owned()).unwrap_or_else(|| {
                                    format!("Validation failed for field '{field}'")
                                }),
                            );
                            // Framework validators include submitted values, including secrets.
                            let params: HashMap<_, _> = error
                                .params
                                .into_iter()
                                .filter(|(key, _)| key.as_ref() != "value")
                                .map(|(key, value)| (key.into_owned(), value))
                                .collect();
                            if !params.is_empty() {
                                detail.params = Some(params);
                            }
                            target.add(&field, detail);
                        }
                    }
                }
            }
        }
        let mut validation_errors = ValidationErrors::new();
        collect(&mut validation_errors, "", errors);
        validation_errors
    }
}

/// Convert ValidationErrors to AppError for HTTP responses.
///
/// Renders a real 422 (Unprocessable Entity) with a STRUCTURED per-field errors
/// map (`{ "field": [{ "code", "message" }, ..] }`) — the same body shape the
/// `ValidatedJson` extractor produces — rather than a 400 with the structure
/// flattened into a single stringly-typed message.
impl From<ValidationErrors> for AppError {
    fn from(errors: ValidationErrors) -> Self {
        let errors_json = serde_json::to_value(errors.field_errors())
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));

        AppError::ValidationFailed {
            errors: errors_json,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validation_errors_creation() {
        let mut errors = ValidationErrors::new();
        assert!(errors.is_empty());

        errors.add("email", FieldError::new("email", "Invalid email address"));
        assert!(!errors.is_empty());
        assert_eq!(errors.errors.len(), 1);
    }

    #[test]
    fn test_field_error_with_params() {
        let error = FieldError::new("length", "Field too short")
            .with_param("min", 8)
            .with_param("actual", 5);

        assert_eq!(error.code, "length");
        assert_eq!(error.message, "Field too short");
        assert!(error.params.is_some());

        let params = error.params.unwrap();
        assert_eq!(params.get("min").unwrap(), &serde_json::json!(8));
        assert_eq!(params.get("actual").unwrap(), &serde_json::json!(5));
    }

    #[test]
    fn validator_retains_multiple_errors_without_echoing_the_submitted_value() {
        let mut source = validator::ValidationErrors::new();
        for code in ["length", "format"] {
            let mut error = validator::ValidationError::new(code);
            error.add_param("value".into(), &"secret-password");
            error.add_param("min".into(), &12);
            source.add("password", error);
        }
        let converted = ValidationErrors::from(source);
        let errors = converted.get("password").unwrap();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].params.as_ref().unwrap()["min"], 12);
        let AppError::ValidationFailed { errors } = AppError::from(converted) else {
            panic!("expected structured validation errors");
        };
        assert!(!errors.to_string().contains("secret-password"));
    }

    #[test]
    fn test_serialization() {
        let mut errors = ValidationErrors::new();
        errors.add(
            "email",
            FieldError::new("email", "Invalid email").with_param("value", "not-an-email"),
        );

        let json = serde_json::to_string(&errors).unwrap();
        assert!(json.contains("email"));
        assert!(json.contains("Invalid email"));
    }
}
