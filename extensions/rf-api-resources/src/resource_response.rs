//! Axum responses for standard JSON resources.

use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::{Map, Value};

/// A JSON HTTP response containing a single resource, collection, or custom
/// document. The default wrapper is `data`.
pub struct ResourceResponse<T> {
    data: T,
    wrapper: String,
    meta: Map<String, Value>,
    links: Map<String, Value>,
    status: StatusCode,
    headers: HeaderMap,
}

impl<T> ResourceResponse<T> {
    pub fn new(data: T) -> Self {
        Self {
            data,
            wrapper: "data".into(),
            meta: Map::new(),
            links: Map::new(),
            status: StatusCode::OK,
            headers: HeaderMap::new(),
        }
    }

    /// Choose a wrapper key. Reserved keys keep the default wrapper so
    /// metadata and links remain unambiguous.
    pub fn wrap(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        if !key.is_empty() && !matches!(key.as_str(), "meta" | "links") {
            self.wrapper = key;
        }
        self
    }

    pub fn with_meta(mut self, meta: Map<String, Value>) -> Self {
        self.meta.extend(meta);
        self
    }

    pub fn with_link(mut self, name: impl Into<String>, href: impl Into<String>) -> Self {
        self.links.insert(name.into(), Value::String(href.into()));
        self
    }

    pub fn status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }
}

impl<T: Serialize> Serialize for ResourceResponse<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(
            1 + usize::from(!self.meta.is_empty()) + usize::from(!self.links.is_empty()),
        ))?;
        map.serialize_entry(&self.wrapper, &self.data)?;
        if !self.meta.is_empty() {
            map.serialize_entry("meta", &self.meta)?;
        }
        if !self.links.is_empty() {
            map.serialize_entry("links", &self.links)?;
        }
        map.end()
    }
}

impl<T: Serialize> IntoResponse for ResourceResponse<T> {
    fn into_response(mut self) -> Response {
        // Serialize before applying the endpoint status, so failed serialization
        // remains a 500 rather than being mistaken for a successful write.
        match serde_json::to_vec(&self) {
            Ok(body) => {
                self.headers.insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                );
                (self.status, self.headers, body).into_response()
            }
            Err(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "message": "Unable to serialize resource" })),
            )
                .into_response(),
        }
    }
}
