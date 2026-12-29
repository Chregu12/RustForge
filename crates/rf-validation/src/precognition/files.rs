use super::{
    invalid_request, invalid_selection, matches_nested_rule, preview, select_fields,
    validation_response,
};
use crate::{
    rules::{Upload, UploadRule},
    validator::FieldMode,
    FieldError, ValidationErrors, ValidationRules, Validator,
};
use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request},
    http::{header, StatusCode},
    middleware::Next,
    response::Response,
    RequestExt,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_PARTS: usize = 64;

/// Reserved name for the application/json part in a mixed Precognition request.
pub const MULTIPART_JSON_FIELD: &str = "_precognition_json";

/// A read-only check of the selected upload's bytes, or `None` when absent.
/// Return a client-safe message on validation failure. The same function can
/// check the upload on submission. The filename and the part's declared
/// Content-Type are client-supplied and are not inputs to the rule.
pub type FilePreviewRule = fn(Option<&[u8]>) -> Result<(), String>;

/// Checks keyed by literal multipart field names, such as `avatar` or
/// `attachments.0`. One check can perform multiple tests on each upload.
pub type FilePreviewRules = HashMap<&'static str, FilePreviewRule>;

/// Typed file checks keyed by exact multipart selectors.
pub type UploadPreviewRules = HashMap<&'static str, Vec<UploadRule>>;

enum FileChecks {
    Bytes(FilePreviewRules),
    Uploads(UploadPreviewRules),
}

impl FileChecks {
    fn contains_key(&self, name: &str) -> bool {
        match self {
            Self::Bytes(rules) => rules.contains_key(name),
            Self::Uploads(rules) => rules.contains_key(name),
        }
    }

    fn names(&self) -> Vec<&'static str> {
        match self {
            Self::Bytes(rules) => rules.keys().copied().collect(),
            Self::Uploads(rules) => rules.keys().copied().collect(),
        }
    }

    fn validate(&self, field: &str, upload: Option<Upload<'_>>, errors: &mut ValidationErrors) {
        match self {
            Self::Bytes(rules) => {
                if let Err(message) = rules[field](upload.map(|file| file.bytes)) {
                    errors.add(field, FieldError::new("file", message));
                }
            }
            Self::Uploads(rules) => {
                for rule in &rules[field] {
                    if let Err(message) = rule.check(upload) {
                        errors.add(field, FieldError::new(rule.name(), message));
                        if rule.name() == "required" {
                            break;
                        }
                    }
                }
            }
        }
    }
}

struct SelectedUpload {
    filename: String,
    bytes: Bytes,
}

/// Run typed upload rules and nested text rules against browser FormData
/// before the write handler. Ordinary requests pass through unchanged.
pub async fn precognitive_uploads(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> (ValidationRules, UploadPreviewRules) + Send,
) -> Response {
    preview(request, next, |request| async {
        let (json_rules, file_rules) = rules();
        validate_multipart(
            request,
            FileChecks::Uploads(file_rules),
            Some(json_rules),
            true,
        )
        .await
    })
    .await
}

/// Enable validation-only multipart requests on a write route.
///
/// Clients must send `Precognition: true` and explicitly name one or more
/// configured file fields in `Precognition-Validate-Only`. Files at other
/// fields do not run checks. The request, including unselected parts and the
/// epilogue, is bounded by the route's Axum limit and a hard 2 MiB ceiling.
/// At most 64 parts are accepted. Duplicate selections, repeated selected
/// parts and text submitted at a selected file field are invalid requests.
/// The preview never runs the write handler or stores files. Ordinary
/// requests pass through intact and must still validate before storing.
///
/// Apply authentication, authorization, CSRF and rate limiting as applicable
/// outside this middleware. See [`super::precognitive_json`] for layer order.
pub async fn precognitive_files(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> FilePreviewRules + Send,
) -> Response {
    preview(request, next, |request| validate_files(request, rules())).await
}

/// Validate nested JSON fields and exact file fields in a single, bounded
/// multipart preview. Use one application/json part named
/// [`MULTIPART_JSON_FIELD`] and one file part per selected upload. Explicit
/// selection is required. JSON selectors may use array wildcards. File
/// selectors are literal names. JSON rules have access to the entire object,
/// including unselected values used by cross-field rules.
///
/// Plain application/json previews are also accepted on this route and run only
/// the JSON rules. Ordinary requests pass through with their original body.
/// Keep auth, authorization, CSRF and rate limiting outside this layer.
/// Uploads are checked in memory and never stored by the preview.
pub async fn precognitive_multipart(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> (ValidationRules, FilePreviewRules) + Send,
) -> Response {
    preview(request, next, |request| async {
        let (json_rules, file_rules) = rules();
        if request
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| {
                value.to_str().ok().is_some_and(|value| {
                    value
                        .split(';')
                        .next()
                        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("multipart/form-data"))
                })
            })
        {
            validate_multipart(
                request,
                FileChecks::Bytes(file_rules),
                Some(json_rules),
                false,
            )
            .await
        } else {
            super::validate_request(request, json_rules, FieldMode::Nested).await
        }
    })
    .await
}

/// Preview browser FormData directly. Text fields are strings and support
/// bracket paths such as `items[0][email]`. Named file selectors use dotted
/// paths such as `files.0`. Without a selection header, validate all rules.
pub async fn precognitive_form_data(
    request: Request,
    next: Next,
    rules: impl FnOnce() -> (ValidationRules, FilePreviewRules) + Send,
) -> Response {
    preview(request, next, |request| async {
        let (json_rules, file_rules) = rules();
        validate_multipart(
            request,
            FileChecks::Bytes(file_rules),
            Some(json_rules),
            true,
        )
        .await
    })
    .await
}

async fn validate_files(request: Request, rules: FilePreviewRules) -> Response {
    validate_multipart(request, FileChecks::Bytes(rules), None, false).await
}

async fn validate_multipart(
    request: Request,
    file_rules: FileChecks,
    json_rules: Option<ValidationRules>,
    direct: bool,
) -> Response {
    let Some(fields) = select_fields(request.headers(), |field| {
        (json_rules.is_none() || field != MULTIPART_JSON_FIELD)
            && (file_rules.contains_key(field)
                || json_rules
                    .as_ref()
                    .is_some_and(|rules| matches_nested_rule(field, rules)))
    }) else {
        return invalid_selection();
    };
    if (fields.is_empty() && !direct) || fields.iter().collect::<HashSet<_>>().len() != fields.len()
    {
        return invalid_selection();
    }

    let all = direct && fields.is_empty();
    let mut selected: HashMap<_, Option<SelectedUpload>> = file_rules
        .names()
        .into_iter()
        .filter(|name| all || fields.iter().any(|field| field == name))
        .map(|name| (name, None))
        .collect();
    let mut form = Value::Object(Default::default());
    let mut json_data = None;
    if request
        .headers()
        .get_all(header::CONTENT_TYPE)
        .iter()
        .count()
        != 1
    {
        return invalid_multipart(StatusCode::BAD_REQUEST);
    }
    #[cfg(feature = "localization")]
    let (request, locale) = crate::validator::request_translator(request).await;
    // Capture the existing route limit before layering the preview ceiling.
    // Consume to EOF before parsing: the parser can stop at the final boundary.
    let mut request = request.with_limited_body();
    DefaultBodyLimit::max(MAX_BODY_BYTES).apply(&mut request);
    let (parts, body) = request.into_parts();
    let bytes = match Bytes::from_request(Request::from_parts(parts.clone(), body), &()).await {
        Ok(bytes) => bytes,
        Err(error) => return invalid_multipart(error.status()),
    };
    let mut multipart =
        match Multipart::from_request(Request::from_parts(parts, Body::from(bytes)), &()).await {
            Ok(multipart) => multipart,
            Err(error) => return invalid_multipart(error.status()),
        };

    let mut count = 0;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return invalid_multipart(error.status()),
        };
        count += 1;
        if count > MAX_PARTS {
            return invalid_request(StatusCode::PAYLOAD_TOO_LARGE, "Too many multipart parts");
        }

        if !direct && json_rules.is_some() && field.name() == Some(MULTIPART_JSON_FIELD) {
            if json_data.is_some() || field.content_type() != Some("application/json") {
                return invalid_multipart(StatusCode::BAD_REQUEST);
            }
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => return invalid_multipart(error.status()),
            };
            json_data = match serde_json::from_slice::<HashMap<String, Value>>(&bytes) {
                Ok(data) => Some(data),
                Err(_) => {
                    return invalid_request(
                        StatusCode::BAD_REQUEST,
                        "Expected a JSON object in the multipart preview",
                    )
                }
            };
            continue;
        }

        let Some(raw_name) = field.name() else {
            continue;
        };
        let normalized;
        let name = if direct {
            let Some(path) = super::form_data::path(raw_name) else {
                return invalid_multipart(StatusCode::BAD_REQUEST);
            };
            if field.file_name().is_none()
                && !path.contains(&"")
                && file_rules.contains_key(path.join(".").as_str())
            {
                return invalid_multipart(StatusCode::BAD_REQUEST);
            }
            if field.file_name().is_none() {
                let path = path.into_iter().map(str::to_owned).collect::<Vec<_>>();
                let parts = path.iter().map(String::as_str).collect::<Vec<_>>();
                let Ok(bytes) = field.bytes().await else {
                    return invalid_multipart(StatusCode::BAD_REQUEST);
                };
                let Ok(value) = String::from_utf8(bytes.to_vec()) else {
                    return invalid_multipart(StatusCode::BAD_REQUEST);
                };
                if super::form_data::insert(&mut form, &parts, value).is_none() {
                    return invalid_multipart(StatusCode::BAD_REQUEST);
                }
                continue;
            }
            normalized = path.join(".");
            normalized.as_str()
        } else {
            raw_name
        };
        let Some(file) = selected.get_mut(name) else {
            continue;
        };
        if direct && field.file_name() == Some("") {
            continue;
        }
        if file.is_some() || field.file_name().is_none_or(str::is_empty) {
            return invalid_multipart(StatusCode::BAD_REQUEST);
        }
        let filename = field.file_name().unwrap_or_default().to_owned();
        *file = match field.bytes().await {
            Ok(bytes) => Some(SelectedUpload { filename, bytes }),
            Err(error) => return invalid_multipart(error.status()),
        };
    }

    let mut errors = ValidationErrors::new();
    if let Some(rules) = json_rules {
        let data = if direct {
            let Value::Object(form) = form else {
                return invalid_multipart(StatusCode::BAD_REQUEST);
            };
            form.into_iter().collect()
        } else if let Some(data) = json_data {
            data
        } else {
            return invalid_multipart(StatusCode::BAD_REQUEST);
        };
        // A literal configured file field owns its selector. Wildcard selectors
        // always select JSON rules and never implicitly include upload bytes.
        let json_fields: Vec<_> = fields
            .iter()
            .filter(|field| !file_rules.contains_key(field.as_str()))
            .cloned()
            .collect();
        if all || !json_fields.is_empty() {
            let mut validator = Validator::new(data);
            validator.rules(rules);
            #[cfg(feature = "localization")]
            if let Some(locale) = locale {
                validator.localize(locale);
            }
            match validator.preview(FieldMode::Nested, &json_fields).await {
                None => return invalid_selection(),
                Some(Err(json_errors)) => errors = json_errors,
                Some(Ok(())) => {}
            }
        }
    }
    for (name, selected) in selected {
        let upload = selected.as_ref().map(|file| Upload {
            filename: &file.filename,
            bytes: &file.bytes,
        });
        file_rules.validate(name, upload, &mut errors);
    }
    validation_response(if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    })
}

fn invalid_multipart(status: StatusCode) -> Response {
    invalid_request(status, "Invalid multipart preview body")
}
