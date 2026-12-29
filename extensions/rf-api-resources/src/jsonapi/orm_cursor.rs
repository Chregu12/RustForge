use super::{pagination::origin_path, JsonApiDocument, JsonApiError, JsonApiRequest};
use axum::http::{StatusCode, Uri};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rf_orm::query_builder::KeysetCursor;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Map, Value};

pub(super) struct RequestPage<K> {
    pub size: u32,
    pub cursor: Option<KeysetCursor<K>>,
    uri: Uri,
}

impl<K: DeserializeOwned + Serialize> RequestPage<K> {
    pub fn parse(
        request: &JsonApiRequest,
        default_size: u32,
        max_size: u32,
    ) -> Result<Self, JsonApiError> {
        if !(1..=max_size).contains(&default_size) {
            return Err(JsonApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid pagination configuration",
            ));
        }
        let uri = request.uri.clone().ok_or_else(|| {
            JsonApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Cursor pagination needs a GET request URI",
            )
        })?;
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(uri.query().unwrap_or_default())
                .map_err(|_| invalid("page", "Invalid page parameters"))?;
        let mut cursor = None;
        let mut size = None;
        for (name, value) in pairs {
            match name.as_str() {
                "page[cursor]" if cursor.is_some() => {
                    return Err(invalid(&name, "Duplicate cursor"))
                }
                "page[cursor]" => {
                    if value.len() > 2048 {
                        return Err(invalid(&name, "Invalid cursor"));
                    }
                    let decoded = URL_SAFE_NO_PAD
                        .decode(value)
                        .map_err(|_| invalid(&name, "Invalid cursor"))?;
                    cursor = Some(
                        serde_json::from_slice(&decoded)
                            .map_err(|_| invalid(&name, "Invalid cursor"))?,
                    );
                }
                "page[size]" if size.is_some() => {
                    return Err(invalid(&name, "Duplicate page size"))
                }
                "page[size]" => {
                    size = Some(
                        value
                            .parse::<u32>()
                            .ok()
                            .filter(|size| (1..=max_size).contains(size))
                            .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                            .ok_or_else(|| {
                                invalid(&name, "Page size is outside its allowed range")
                            })?,
                    );
                }
                name if name == "page" || name.starts_with("page[") => {
                    return Err(invalid(name, "Unsupported cursor pagination parameter"));
                }
                _ => {}
            }
        }
        Ok(Self {
            uri,
            cursor,
            size: size.unwrap_or(default_size),
        })
    }

    pub fn with_links(
        &self,
        mut document: JsonApiDocument,
        previous: Option<&KeysetCursor<K>>,
        next: Option<&KeysetCursor<K>>,
    ) -> Result<JsonApiDocument, JsonApiError> {
        let mut pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(self.uri.query().unwrap_or_default())
                .map_err(|_| invalid("page", "Invalid page parameters"))?;
        pairs.retain(|(name, _)| !matches!(name.as_str(), "page[cursor]" | "page[size]"));
        pairs.push(("page[size]".into(), self.size.to_string()));
        for (name, cursor) in [("prev", previous), ("next", next)] {
            if let Some(cursor) = cursor {
                let bytes = serde_json::to_vec(cursor).map_err(|_| cursor_serialization())?;
                let token = URL_SAFE_NO_PAD.encode(bytes);
                if token.len() > 2048 {
                    return Err(cursor_serialization());
                }
                pairs.push(("page[cursor]".into(), token));
                let query =
                    serde_urlencoded::to_string(&pairs).map_err(|_| cursor_serialization())?;
                pairs.pop();
                document = document.with_link(name, format!("{}?{query}", origin_path(&self.uri)));
            }
        }
        if let Value::Object(meta) = document
            .meta
            .get_or_insert_with(|| Value::Object(Map::new()))
        {
            meta.insert("page".into(), json!({"size": self.size}));
        }
        Ok(document)
    }
}

fn invalid(name: &str, title: &str) -> JsonApiError {
    JsonApiError::new(StatusCode::BAD_REQUEST, title).at_parameter(name)
}

fn cursor_serialization() -> JsonApiError {
    JsonApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Unable to serialize the pagination cursor",
    )
}
