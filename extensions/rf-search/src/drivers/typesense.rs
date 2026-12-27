//! Typesense collections and documents over its HTTP API.

use std::{collections::HashMap, time::Duration};

use reqwest::{Method, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    Result, SearchDriver, SearchError, SearchHit, SearchOptions, SearchResult, Searchable,
};

pub struct TypesenseDriver {
    base: Url,
    key: reqwest::header::HeaderValue,
    client: reqwest::Client,
}

impl TypesenseDriver {
    pub fn new(base: &str, api_key: &str) -> Result<Self> {
        let url = Url::parse(base)
            .map_err(|_| SearchError::ConfigError("invalid Typesense URL".into()))?;
        if !rf_tls::allows_http_endpoint(&url)
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || api_key.is_empty()
        {
            return Err(SearchError::ConfigError(
                "invalid Typesense endpoint or key".into(),
            ));
        }
        let mut key = reqwest::header::HeaderValue::from_str(api_key)
            .map_err(|_| SearchError::ConfigError("invalid Typesense API key".into()))?;
        key.set_sensitive(true);
        let client = rf_tls::http_client_builder_for(&url)
            .map_err(|_| {
                SearchError::ConnectionError("could not initialize Typesense TLS policy".into())
            })?
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(transport)?;
        Ok(Self {
            base: url,
            key,
            client,
        })
    }

    fn request(&self, method: Method, segments: &[&str]) -> Result<RequestBuilder> {
        if segments
            .iter()
            .any(|segment| segment.is_empty() || matches!(*segment, "." | ".."))
        {
            return Err(SearchError::InvalidQuery(
                "invalid Typesense path segment".into(),
            ));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| SearchError::ConfigError("invalid Typesense URL path".into()))?
            .pop_if_empty()
            .extend(segments);
        Ok(self
            .client
            .request(method, url)
            .header("X-TYPESENSE-API-KEY", self.key.clone()))
    }

    /// Create a collection using a Typesense field schema supplied by the application.
    /// Use Typesense's schema migration endpoint for changes to an existing collection.
    pub async fn create_collection<T: Searchable>(&self, fields: Vec<Value>) -> Result<()> {
        checked(
            self.request(Method::POST, &["collections"])?
                .json(&json!({"name":T::index_name(),"fields":fields})),
        )
        .await?;
        Ok(())
    }
}

#[derive(Deserialize)]
struct ImportResult {
    success: bool,
}

#[derive(Deserialize)]
struct Hits<T> {
    found: usize,
    search_time_ms: u64,
    hits: Vec<Hit<T>>,
}

#[derive(Deserialize)]
struct Hit<T> {
    document: T,
    #[serde(default)]
    text_match: u64,
    #[serde(default)]
    highlights: Vec<Highlight>,
}

#[derive(Deserialize)]
struct Highlight {
    field: String,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    snippets: Vec<String>,
}

fn filter_value(value: &str) -> Result<String> {
    if value.is_empty() || value.contains('`') || value.chars().any(char::is_control) {
        return Err(SearchError::InvalidQuery(
            "unsupported Typesense filter value".into(),
        ));
    }
    Ok(format!("`{value}`"))
}

#[async_trait::async_trait]
impl SearchDriver for TypesenseDriver {
    async fn index<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index_many(vec![document]).await
    }

    async fn index_many<T: Searchable>(&self, documents: Vec<&T>) -> Result<()> {
        for batch in documents.chunks(250) {
            let mut body = String::new();
            for document in batch {
                let mut value = serde_json::to_value(document.to_searchable()).map_err(|_| {
                    SearchError::SerializationError("invalid searchable document".into())
                })?;
                let fields = value.as_object_mut().ok_or_else(|| {
                    SearchError::SerializationError("Typesense documents must be objects".into())
                })?;
                let id = document.search_id();
                if id.is_empty() || matches!(id.as_str(), "." | "..") {
                    return Err(SearchError::IndexError(
                        "invalid Typesense document ID".into(),
                    ));
                }
                fields.insert("id".into(), json!(id));
                body.push_str(&value.to_string());
                body.push('\n');
            }
            let response = checked(
                self.request(
                    Method::POST,
                    &["collections", T::index_name(), "documents", "import"],
                )?
                .query(&[("action", "upsert")])
                .header("Content-Type", "text/plain")
                .body(body),
            )
            .await?;
            let output = response.text().await.map_err(transport)?;
            let mut accepted = 0;
            for line in output.lines() {
                let result: ImportResult = serde_json::from_str(line).map_err(|_| {
                    SearchError::IndexError("invalid Typesense import result".into())
                })?;
                if !result.success {
                    return Err(SearchError::IndexError(
                        "Typesense rejected a document in the batch".into(),
                    ));
                }
                accepted += 1;
            }
            if accepted != batch.len() {
                return Err(SearchError::IndexError(
                    "incomplete Typesense import acknowledgement".into(),
                ));
            }
        }
        Ok(())
    }

    async fn search<T: Searchable>(
        &self,
        query: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let options = options.unwrap_or_default();
        options.validate_fields::<T>()?;
        let fields = T::searchable_fields();
        if fields.is_empty()
            || !(1..=250).contains(&options.limit)
            || options
                .highlight_fields
                .iter()
                .any(|field| !fields.contains(&field.as_str()))
        {
            return Err(SearchError::InvalidQuery(
                "invalid Typesense fields or page size".into(),
            ));
        }
        if options.matches_no_documents() {
            return Ok(SearchResult::new(query.into()));
        }
        let mut filters = Vec::new();
        for (field, value) in &options.filters {
            filters.push(format!("{field}:={}", filter_value(value)?));
        }
        for filter in &options.membership_filters {
            if filter.values.is_empty() {
                continue;
            }
            let values = filter
                .values
                .iter()
                .map(|value| filter_value(value))
                .collect::<Result<Vec<_>>>()?
                .join(",");
            let operator = if filter.negated { "!=" } else { "=" };
            filters.push(format!("{}:{operator}[{values}]", filter.field));
        }
        filters.sort_unstable();
        let search = if query.trim().is_empty() { "*" } else { query };
        let highlight_fields = if options.highlight_fields.is_empty() {
            "none".to_owned()
        } else {
            options.highlight_fields.join(",")
        };
        let mut request = self
            .request(
                Method::GET,
                &["collections", T::index_name(), "documents", "search"],
            )?
            .query(&[
                ("q", search),
                ("query_by", &fields.join(",")),
                ("highlight_fields", &highlight_fields),
            ])
            .query(&[("limit", options.limit), ("offset", options.offset)]);
        if !filters.is_empty() {
            request = request.query(&[("filter_by", filters.join(" && "))]);
        }
        if let Some((field, ascending)) = &options.sort {
            request = request.query(&[(
                "sort_by",
                format!("{field}:{}", if *ascending { "asc" } else { "desc" }),
            )]);
        }
        let found: Hits<T::Model> = checked(request).await?.json().await.map_err(transport)?;
        let hits = found
            .hits
            .into_iter()
            .map(|hit| {
                let mut highlights = HashMap::new();
                for field in hit.highlights {
                    let mut snippets = field.snippets;
                    snippets.extend(field.snippet);
                    highlights.insert(field.field, snippets);
                }
                let result = SearchHit::new(hit.document, hit.text_match as f64);
                if highlights.is_empty() {
                    result
                } else {
                    result.with_highlights(highlights)
                }
            })
            .collect();
        Ok(SearchResult {
            hits,
            total: found.found,
            query: query.into(),
            processing_time_ms: found.search_time_ms,
            page: (options.offset.is_multiple_of(options.limit))
                .then_some(options.offset / options.limit + 1),
            per_page: Some(options.limit),
        })
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        checked(
            self.request(
                Method::DELETE,
                &["collections", T::index_name(), "documents", id],
            )?
            .query(&[("ignore_not_found", true)]),
        )
        .await?;
        Ok(())
    }

    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index(document).await
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        checked(
            self.request(
                Method::DELETE,
                &["collections", T::index_name(), "documents"],
            )?
            .query(&[("truncate", true)]),
        )
        .await?;
        Ok(())
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        #[derive(Deserialize)]
        struct Collection {
            num_documents: usize,
        }
        let collection: Collection =
            checked(self.request(Method::GET, &["collections", T::index_name()])?)
                .await?
                .json()
                .await
                .map_err(transport)?;
        Ok(collection.num_documents)
    }

    async fn health_check(&self) -> Result<()> {
        let response = checked(self.request(Method::GET, &["health"])?).await?;
        let data: Value = response.json().await.map_err(transport)?;
        if data["ok"] != true {
            return Err(SearchError::ConnectionError(
                "Typesense is not healthy".into(),
            ));
        }
        Ok(())
    }
}

async fn checked(request: RequestBuilder) -> Result<Response> {
    let response = request.send().await.map_err(transport)?;
    match response.status() {
        status if status.is_success() => Ok(response),
        StatusCode::SERVICE_UNAVAILABLE => Err(SearchError::ConnectionError(
            "Typesense is unavailable".into(),
        )),
        status => Err(SearchError::QueryError(format!(
            "Typesense returned status {}",
            status.as_u16()
        ))),
    }
}

fn transport(_: reqwest::Error) -> SearchError {
    SearchError::ConnectionError("Typesense HTTP request or response failed".into())
}
