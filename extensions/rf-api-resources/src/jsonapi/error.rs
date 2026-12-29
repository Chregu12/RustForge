use super::request::json_api_response;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// A JSON:API error response for application and request errors.
#[derive(Debug)]
pub struct JsonApiError {
    status: StatusCode,
    error: Box<ErrorObject>,
}

impl JsonApiError {
    /// Create an error with a stable, client-facing title.
    pub fn new(status: StatusCode, title: impl Into<String>) -> Self {
        Self {
            status,
            error: Box::new(ErrorObject {
                status: status.as_str().to_owned(),
                title: title.into(),
                code: None,
                detail: None,
                source: None,
            }),
        }
    }

    /// Add an application-specific error code.
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.error.code = Some(code.into());
        self
    }

    /// Add safe information specific to this occurrence.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.error.detail = Some(detail.into());
        self
    }

    /// Identify a problematic query parameter.
    pub fn at_parameter(mut self, parameter: impl Into<String>) -> Self {
        self.error.source = Some(ErrorSource::Parameter(parameter.into()));
        self
    }

    /// Identify a value in the request body with a JSON Pointer.
    pub fn at_pointer(mut self, pointer: impl Into<String>) -> Self {
        self.error.source = Some(ErrorSource::Pointer(pointer.into()));
        self
    }

    /// Build a JSON Pointer from decoded object keys and array indexes.
    ///
    /// The path should identify a value that exists in the request document.
    pub fn at_body_path(self, segments: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let mut pointer = String::new();
        for segment in segments {
            pointer.push('/');
            pointer.push_str(&segment.as_ref().replace('~', "~0").replace('/', "~1"));
        }
        self.at_pointer(pointer)
    }

    /// Identify a problematic request header.
    pub fn at_header(mut self, header: impl Into<String>) -> Self {
        self.error.source = Some(ErrorSource::Header(header.into()));
        self
    }
}

impl IntoResponse for JsonApiError {
    fn into_response(self) -> Response {
        JsonApiErrors::new(self.status, self).into_response()
    }
}

/// A JSON:API error response with one or more errors, such as validation failures.
#[derive(Debug)]
pub struct JsonApiErrors {
    status: StatusCode,
    errors: Vec<ErrorObject>,
}

impl JsonApiErrors {
    /// Start an error document and choose the HTTP status for the whole request.
    pub fn new(status: StatusCode, first: JsonApiError) -> Self {
        Self {
            status,
            errors: vec![*first.error],
        }
    }

    /// Append another error, retaining its status, code and source.
    pub fn with_error(mut self, error: JsonApiError) -> Self {
        self.errors.push(*error.error);
        self
    }
}

impl IntoResponse for JsonApiErrors {
    fn into_response(self) -> Response {
        json_api_response(
            self.status,
            ErrorDocument {
                errors: self.errors,
            },
        )
    }
}

#[derive(Debug, Serialize)]
struct ErrorDocument {
    errors: Vec<ErrorObject>,
}

#[derive(Debug, Serialize)]
struct ErrorObject {
    status: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<ErrorSource>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum ErrorSource {
    Parameter(String),
    Pointer(String),
    Header(String),
}
