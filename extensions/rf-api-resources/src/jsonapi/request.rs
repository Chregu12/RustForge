use super::{
    pagination::self_link, JsonApiDocument, JsonApiError, JsonApiSelection, PrimaryData,
    RelationshipData, ResourceObject,
};
use axum::{
    extract::{FromRequest, FromRequestParts, OriginalUri, Request},
    http::{header, request::Parts, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use mime::Mime;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
};

/// The media type for JSON:API documents.
pub const JSON_API_MEDIA_TYPE: &str = "application/vnd.api+json";

const MAX_QUERY_LENGTH: usize = 8192;
const MAX_INCLUDE_PATHS: usize = 32;
const MAX_INCLUDE_DEPTH: usize = 8;

/// Selects JSON:API fieldsets and compound documents in an Axum request.
///
/// Put already authorized related resources in [`JsonApiDocument::included`].
/// An explicit `include` selects candidates reachable through the document's
/// relationship linkage and approved by the endpoint's allowlist. Handlers
/// control fetching and access checks for both primary and related resources.
///
/// ```
/// use rf_api_resources::{JsonApiDocument, JsonApiRequest, JsonApiRequestError};
/// use axum::{response::Response, routing::get, Router};
///
/// async fn list(request: JsonApiRequest) -> Result<Response, JsonApiRequestError> {
///     request.respond(JsonApiDocument::collection(Vec::new()), &["author"])
/// }
///
/// let app: Router = Router::new().route("/articles", get(list));
/// ```
#[derive(Debug, Default)]
pub struct JsonApiRequest {
    fieldsets: BTreeMap<String, BTreeSet<String>>,
    includes: Option<Vec<String>>,
    pub(super) uri: Option<Uri>,
}

impl JsonApiRequest {
    /// Requested relationship paths. An empty slice represents an explicit
    /// request for no included resources.
    pub fn requested_includes(&self) -> Option<&[String]> {
        self.includes.as_deref()
    }

    /// Validate the requested paths before loading related resources.
    pub fn validate_includes(&self, allowed_includes: &[&str]) -> Result<(), JsonApiRequestError> {
        if let Some(paths) = &self.includes {
            if allowed_includes.is_empty()
                || paths
                    .iter()
                    .any(|path| !allowed_includes.contains(&path.as_str()))
            {
                return Err(JsonApiRequestError::UnsupportedInclude);
            }
        }
        Ok(())
    }

    /// Validate all include paths before any application work and enable lazy
    /// projection for the request.
    pub fn select(
        self,
        allowed_includes: &[&str],
    ) -> Result<JsonApiSelection, JsonApiRequestError> {
        self.validate_includes(allowed_includes)?;
        Ok(JsonApiSelection { request: self })
    }

    /// Return the document as JSON:API after applying the request's options.
    ///
    /// Only requested candidates are included. Selection follows the resource
    /// linkage before applying fieldsets.
    pub fn respond(
        self,
        document: JsonApiDocument,
        allowed_includes: &[&str],
    ) -> Result<Response, JsonApiRequestError> {
        Ok(self.select(allowed_includes)?.respond(document))
    }

    pub(super) fn field_is_requested(&self, resource_type: &str, name: &str) -> bool {
        self.fieldsets
            .get(resource_type)
            .is_none_or(|fields| fields.contains(name))
    }

    pub(super) fn respond_with_status(
        self,
        status: StatusCode,
        mut document: JsonApiDocument,
    ) -> Response {
        if let Some(paths) = self.includes.as_deref() {
            document.included = select_included(&mut document, paths);
        } else {
            document.included.clear();
        }

        let primary = match &mut document.data {
            PrimaryData::Single(resource) => std::slice::from_mut(resource.as_mut()),
            PrimaryData::Many(resources) => resources.as_mut_slice(),
        };
        for resource in primary.iter_mut().chain(&mut document.included) {
            if let Some(fields) = self.fieldsets.get(&resource.resource_type) {
                resource.attributes.retain(|name, _| fields.contains(name));
                if let Some(relationships) = &mut resource.relationships {
                    relationships.retain(|name, _| fields.contains(name));
                    if relationships.is_empty() {
                        resource.relationships = None;
                    }
                }
            }
        }

        if let Some(uri) = &self.uri {
            document
                .links
                .get_or_insert_with(Map::new)
                .entry("self")
                .or_insert_with(|| Value::String(self_link(uri)));
        }

        let payload = ResponseDocument {
            data: document.data,
            included: self.includes.is_some().then_some(document.included),
            meta: document.meta,
            links: document.links,
        };
        json_api_response(status, payload)
    }

    fn parse(query: &str) -> Result<Self, JsonApiRequestError> {
        if query.len() > MAX_QUERY_LENGTH {
            return Err(JsonApiRequestError::QueryTooLong);
        }
        let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(query)
            .map_err(|_| JsonApiRequestError::MalformedQuery)?;
        let mut options = Self::default();

        for (name, value) in pairs {
            if name == "include" {
                if options.includes.is_some() {
                    return Err(JsonApiRequestError::MalformedQuery);
                }
                let mut paths = Vec::new();
                if !value.is_empty() {
                    for path in value.split(',') {
                        let depth = path.split('.').count();
                        if paths.len() == MAX_INCLUDE_PATHS
                            || depth > MAX_INCLUDE_DEPTH
                            || !path.split('.').all(is_member_name)
                        {
                            return Err(JsonApiRequestError::MalformedQuery);
                        }
                        paths.push(path.to_owned());
                    }
                }
                options.includes = Some(paths);
            } else if let Some(resource_type) = name.strip_prefix("fields[") {
                let resource_type = resource_type
                    .strip_suffix(']')
                    .filter(|resource_type| is_member_name(resource_type))
                    .ok_or(JsonApiRequestError::MalformedQuery)?;
                let mut fields = BTreeSet::new();
                if !value.is_empty() {
                    for field in value.split(',') {
                        if !is_member_name(field) {
                            return Err(JsonApiRequestError::MalformedQuery);
                        }
                        fields.insert(field.to_owned());
                    }
                }
                if options
                    .fieldsets
                    .insert(resource_type.to_owned(), fields)
                    .is_some()
                {
                    return Err(JsonApiRequestError::MalformedQuery);
                }
            } else if name == "fields" || name.starts_with("include[") {
                return Err(JsonApiRequestError::MalformedQuery);
            }
        }

        Ok(options)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for JsonApiRequest {
    type Rejection = JsonApiRequestError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        validate_headers(&parts.headers)?;
        let uri = parts
            .extensions
            .get::<OriginalUri>()
            .map_or(&parts.uri, |original| &original.0);
        let mut options = Self::parse(uri.query().unwrap_or_default())?;
        if matches!(parts.method, Method::GET | Method::HEAD) {
            options.uri = Some(uri.clone());
        }
        Ok(options)
    }
}

/// Rejection returned by a JSON:API request or response helper.
#[derive(Debug, thiserror::Error)]
pub enum JsonApiRequestError {
    /// Invalid fieldset or include syntax.
    #[error("Invalid JSON:API query parameters")]
    MalformedQuery,
    /// The request's query string exceeds the configured parsing limit.
    #[error("JSON:API query string is too long")]
    QueryTooLong,
    /// A relationship path is outside the endpoint's allowlist.
    #[error("Requested include is not supported")]
    UnsupportedInclude,
    /// The endpoint cannot produce a representation accepted by the client.
    #[error("Client must accept the base JSON:API media type")]
    NotAcceptable,
    /// The request uses a media type outside this endpoint's supported profile.
    #[error("Unsupported JSON:API request media type")]
    UnsupportedMediaType,
}

impl From<JsonApiRequestError> for JsonApiError {
    fn from(rejection: JsonApiRequestError) -> Self {
        use JsonApiRequestError::*;
        let status = match rejection {
            MalformedQuery | UnsupportedInclude => StatusCode::BAD_REQUEST,
            QueryTooLong => StatusCode::URI_TOO_LONG,
            NotAcceptable => StatusCode::NOT_ACCEPTABLE,
            UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        };
        let error = JsonApiError::new(status, rejection.to_string());
        match rejection {
            UnsupportedInclude => error.at_parameter("include"),
            UnsupportedMediaType => error.at_header("Content-Type"),
            NotAcceptable => error.at_header("Accept"),
            _ => error,
        }
    }
}

impl IntoResponse for JsonApiRequestError {
    fn into_response(self) -> Response {
        JsonApiError::from(self).into_response()
    }
}

/// Deserialize a JSON:API request body after validating its media type.
pub struct JsonApiBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonApiBody<T> {
    type Rejection = JsonApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        if !request.headers().contains_key(header::CONTENT_TYPE) {
            return Err(JsonApiRequestError::UnsupportedMediaType.into());
        }
        validate_headers(request.headers())?;
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|rejection| {
                let status = rejection.status();
                let title = match status {
                    StatusCode::BAD_REQUEST => "Malformed JSON:API request body",
                    StatusCode::UNPROCESSABLE_ENTITY => "Invalid JSON:API request data",
                    StatusCode::PAYLOAD_TOO_LARGE => "JSON:API request body is too large",
                    _ => "Unable to read JSON:API request body",
                };
                JsonApiError::new(status, title)
            })
    }
}

#[derive(Serialize)]
struct ResponseDocument {
    data: PrimaryData,
    #[serde(skip_serializing_if = "Option::is_none")]
    included: Option<Vec<ResourceObject>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    meta: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    links: Option<Map<String, Value>>,
}

pub(super) fn json_api_response(status: StatusCode, payload: impl Serialize) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, JSON_API_MEDIA_TYPE),
            (header::VARY, "Accept"),
        ],
        Json(payload),
    )
        .into_response()
}

pub(super) fn is_member_name(name: &str) -> bool {
    // JSON:API names can include non-ASCII Unicode. Spaces, underscores and
    // dashes are allowed between the first and last characters.
    fn glob(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || (!ch.is_ascii() && !ch.is_control())
    }

    name.chars().next().is_some_and(glob)
        && name.chars().next_back().is_some_and(glob)
        && name
            .chars()
            .all(|ch| glob(ch) || matches!(ch, ' ' | '_' | '-'))
}

fn select_included(document: &mut JsonApiDocument, paths: &[String]) -> Vec<ResourceObject> {
    fn identity(resource: &ResourceObject) -> (&str, &str) {
        (&resource.resource_type, &resource.id)
    }

    if paths.is_empty() {
        return Vec::new();
    }

    let primary = match &mut document.data {
        PrimaryData::Single(resource) => std::slice::from_mut(resource.as_mut()),
        PrimaryData::Many(resources) => resources.as_mut_slice(),
    };
    let mut candidates = HashMap::<_, Cow<'_, ResourceObject>>::new();
    for resource in primary.iter().chain(&document.included) {
        use std::collections::hash_map::Entry;
        match candidates.entry(identity(resource)) {
            Entry::Vacant(entry) => {
                entry.insert(Cow::Borrowed(resource));
            }
            Entry::Occupied(mut entry) => {
                if let Some(relationships) = &resource.relationships {
                    let canonical = entry
                        .get_mut()
                        .to_mut()
                        .relationships
                        .get_or_insert_with(Default::default);
                    for (name, relationship) in relationships {
                        canonical
                            .entry(name.clone())
                            .or_insert_with(|| relationship.clone());
                    }
                }
            }
        }
    }

    let mut emitted: HashSet<_> = primary.iter().map(identity).collect();
    let mut selected = Vec::new();
    for path in paths {
        let mut parents: Vec<_> = primary
            .iter()
            .map(|item| &candidates[&identity(item)])
            .collect();
        for segment in path.split('.') {
            let mut seen = HashSet::new();
            parents = parents
                .into_iter()
                .filter_map(|resource| resource.relationships.as_ref()?.get(segment)?.data.as_ref())
                .flat_map(|linkage| match linkage {
                    RelationshipData::One(identifier) => identifier.as_slice(),
                    RelationshipData::Many(identifiers) => identifiers.as_slice(),
                })
                .filter_map(|id| candidates.get(&(id.resource_type.as_str(), id.id.as_str())))
                .filter(|resource| seen.insert(identity(resource)))
                .collect();

            for resource in &parents {
                if emitted.insert(identity(resource)) {
                    selected.push(resource.as_ref().clone());
                }
            }
        }
    }

    let primary_changes: Vec<_> = primary
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match &candidates[&identity(item)] {
            Cow::Owned(canonical) => Some((index, canonical.relationships.clone())),
            Cow::Borrowed(_) => None,
        })
        .collect();
    for (index, relationships) in primary_changes {
        primary[index].relationships = relationships;
    }

    selected
}

fn validate_headers(headers: &HeaderMap) -> Result<(), JsonApiRequestError> {
    validate_content_type(headers)?;
    if !accepts_json_api(headers) {
        return Err(JsonApiRequestError::NotAcceptable);
    }
    Ok(())
}

fn validate_content_type(headers: &HeaderMap) -> Result<(), JsonApiRequestError> {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let Some(value) = values.next() else {
        return Ok(());
    };
    let media_type = value
        .to_str()
        .ok()
        .and_then(|value| value.parse::<Mime>().ok());
    let acceptable = media_type.is_some_and(|media_type| {
        media_type.essence_str() == JSON_API_MEDIA_TYPE
            && media_type.params().count() <= 1
            && media_type
                .params()
                .all(|(name, _)| name.as_str() == "profile")
    });
    if !acceptable || values.next().is_some() {
        return Err(JsonApiRequestError::UnsupportedMediaType);
    }
    Ok(())
}

fn accepts_json_api(headers: &HeaderMap) -> bool {
    if !headers.contains_key(header::ACCEPT) {
        return true;
    }

    let mut exact = false;
    let mut application = None;
    let mut wildcard = None;
    for value in headers.get_all(header::ACCEPT) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for range in split_media_ranges(value) {
            let Ok(media_type) = range.trim().parse::<Mime>() else {
                continue;
            };
            let essence = media_type.essence_str();
            if essence == JSON_API_MEDIA_TYPE {
                exact = true;
                if media_type
                    .params()
                    .all(|(name, _)| matches!(name.as_str(), "q" | "profile"))
                    && positive_quality(&media_type) == Some(true)
                {
                    return true;
                }
            } else if media_type.params().all(|(name, _)| name.as_str() == "q") {
                let preference = match essence {
                    "application/*" => &mut application,
                    "*/*" => &mut wildcard,
                    _ => continue,
                };
                if let Some(positive) = positive_quality(&media_type) {
                    *preference = Some(preference.unwrap_or(false) || positive);
                }
            }
        }
    }

    !exact && application.or(wildcard).unwrap_or(false)
}

fn positive_quality(media_type: &Mime) -> Option<bool> {
    let mut qualities = media_type.params().filter(|(name, _)| name.as_str() == "q");
    let Some((_, quality)) = qualities.next() else {
        return Some(true);
    };
    let quality = quality.as_str();
    let (whole, fraction) = quality.split_once('.').unwrap_or((quality, ""));
    if qualities.next().is_some()
        || fraction.len() > 3
        || !fraction.bytes().all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    let nonzero_fraction = fraction.bytes().any(|digit| digit != b'0');
    match whole {
        "0" => Some(nonzero_fraction),
        "1" if !nonzero_fraction => Some(true),
        _ => None,
    }
}

fn split_media_ranges(header_value: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut escaped = false;
    header_value.split(move |ch| {
        if escaped {
            escaped = false;
            return false;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return true,
            _ => {}
        }
        false
    })
}
