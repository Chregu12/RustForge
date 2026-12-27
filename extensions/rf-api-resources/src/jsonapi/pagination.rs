use super::{JsonApiDocument, JsonApiError, JsonApiRequest};
use crate::PaginationMeta;
use axum::http::{StatusCode, Uri};
use serde_json::{json, Map, Value};
use std::borrow::Cow;

/// The validated page arguments for a numbered JSON:API collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonApiPage {
    number: u32,
    size: u32,
}

impl JsonApiPage {
    /// Number of records to skip in the authorized and filtered query.
    pub fn offset(self) -> u64 {
        u64::from(self.number - 1) * u64::from(self.size)
    }

    /// Maximum number of records to return on the page.
    pub fn size(self) -> u32 {
        self.size
    }

    /// Build response metadata from the total of the authorized, filtered query.
    pub fn metadata(self, total: u64) -> PaginationMeta {
        PaginationMeta::new(self.number, self.size, total)
    }
}

impl JsonApiRequest {
    /// Parse `page[number]` and `page[size]` before loading a GET collection.
    ///
    /// The first page is 1. The endpoint supplies the default and maximum page
    /// sizes. Duplicate, empty and unsupported page parameters are rejected.
    pub fn numbered_page(
        &self,
        default_size: u32,
        max_size: u32,
    ) -> Result<JsonApiPage, JsonApiError> {
        if !(1..=max_size).contains(&default_size) {
            return Err(JsonApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid pagination configuration",
            ));
        }
        let query = self.uri.as_ref().and_then(Uri::query).unwrap_or_default();
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query)
            .map_err(|_| page_error("page", "Invalid page parameters"))?;
        let mut number = None;
        let mut size = None;
        for (name, value) in pairs {
            let (slot, maximum) = match name.as_str() {
                "page[number]" => (&mut number, u32::MAX),
                "page[size]" => (&mut size, max_size),
                name if name == "page" || name.starts_with("page[") => {
                    return Err(page_error(name, "Unsupported page parameter"));
                }
                _ => continue,
            };
            if slot.is_some() {
                return Err(page_error(&name, "Duplicate page parameter"));
            }
            *slot = Some(
                value
                    .parse::<u32>()
                    .ok()
                    .filter(|value| (1..=maximum).contains(value))
                    .filter(|_| value.bytes().all(|byte| byte.is_ascii_digit()))
                    .ok_or_else(|| {
                        page_error(&name, "Page parameter is outside its allowed range")
                    })?,
            );
        }
        Ok(JsonApiPage {
            number: number.unwrap_or(1),
            size: size.unwrap_or(default_size),
        })
    }
}

fn page_error(parameter: &str, title: &str) -> JsonApiError {
    JsonApiError::new(StatusCode::BAD_REQUEST, title).at_parameter(parameter)
}

pub(super) fn origin_path(uri: &Uri) -> Cow<'_, str> {
    let path = uri.path();
    // Keep even a target beginning with two slashes on this origin.
    if path.starts_with("//") || path.starts_with("/\\") {
        Cow::Owned(format!("/.{path}"))
    } else {
        Cow::Borrowed(path)
    }
}

pub(super) fn self_link(uri: &Uri) -> String {
    let path = origin_path(uri);
    match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.into_owned(),
    }
}

impl JsonApiDocument {
    /// Attach numbered pagination links to a collection document.
    ///
    /// Pass the current request URI and database page metadata. Links preserve
    /// other query parameters, including fieldsets, filters, and includes. The
    /// page metadata is placed in `meta.page`, preserving other meta entries.
    pub fn with_numbered_pagination(mut self, uri: &Uri, page: &PaginationMeta) -> Self {
        let mut page = page.clone();
        page.last_page = page.last_page.max(1);
        let links = self.links.get_or_insert_with(Map::new);
        let path = origin_path(uri);
        let original_query = uri.query();
        links
            .entry("self")
            .or_insert_with(|| Value::String(self_link(uri)));

        let mut query: Vec<(String, String)> =
            serde_urlencoded::from_str(original_query.unwrap_or_default()).unwrap_or_default();
        query.retain(|(name, _)| name != "page[number]");

        let encoded = serde_urlencoded::to_string(query).expect("string pairs are URL-encodable");
        let first_parameter = if encoded.is_empty() {
            format!("{path}?page%5Bnumber%5D=")
        } else {
            format!("{path}?{encoded}&page%5Bnumber%5D=")
        };

        let last = page.last_page;
        let previous = (page.current_page > 1).then(|| (page.current_page - 1).min(last));
        let next = (page.current_page < last).then(|| page.current_page + 1);
        for (name, number) in [
            ("first", Some(1)),
            ("last", Some(last)),
            ("prev", previous),
            ("next", next),
        ] {
            if let Some(number) = number {
                links.insert(
                    name.to_owned(),
                    Value::String(format!("{first_parameter}{number}")),
                );
            } else {
                links.remove(name);
            }
        }
        let meta = match self.meta.get_or_insert_with(|| Value::Object(Map::new())) {
            Value::Object(meta) => meta,
            invalid => {
                *invalid = Value::Object(Map::new());
                invalid.as_object_mut().expect("initialized as an object")
            }
        };
        meta.insert("page".into(), json!(page));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_of_an_empty_collection_links_to_its_first_page() {
        let uri: Uri = "https://example.test//articles?page%5Bnumber%5D=1"
            .parse()
            .unwrap();
        let document = JsonApiDocument::collection(Vec::new())
            .with_numbered_pagination(&uri, &PaginationMeta::new(1, 10, 0));
        let links = document.links.unwrap();
        assert_eq!(links["self"], "/.//articles?page%5Bnumber%5D=1");
        assert_eq!(links["first"], links["last"]);
        assert!(links.get("prev").is_none());
        assert!(links.get("next").is_none());
        assert_eq!(document.meta.unwrap()["page"]["last_page"], 1);
    }
}
