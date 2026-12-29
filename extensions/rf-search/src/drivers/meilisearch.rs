//! Meilisearch Driver
//!
//! High-performance search engine driver using Meilisearch.

use crate::driver::{Result, SearchError};

#[cfg(feature = "meilisearch")]
use crate::driver::{ConfigurableDriver, SearchDriver};
#[cfg(feature = "meilisearch")]
use crate::searchable::{SearchHit, SearchOptions, SearchResult, Searchable};
#[cfg(feature = "meilisearch")]
use async_trait::async_trait;
#[cfg(feature = "meilisearch")]
use meilisearch_sdk::client::Client;
#[cfg(feature = "meilisearch")]
use meilisearch_sdk::indexes::Index;
#[cfg(feature = "meilisearch")]
use meilisearch_sdk::{
    errors::Error as MeiliError,
    request::{parse_response, HttpClient, Method},
    reqwest::{qualified_version, ReaderStream},
    search::Selectors,
    task_info::TaskInfo,
    tasks::Task,
};
#[cfg(feature = "meilisearch")]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(feature = "meilisearch")]
use serde_json::Value;
#[cfg(feature = "meilisearch")]
use std::time::Instant;

#[cfg(feature = "meilisearch")]
#[derive(Clone)]
struct MeiliHttp(reqwest::Client);

#[cfg(feature = "meilisearch")]
#[async_trait]
impl HttpClient for MeiliHttp {
    async fn stream_request<
        Query: Serialize + Send + Sync,
        Body: futures::io::AsyncRead + Send + Sync + 'static,
        Output: DeserializeOwned + 'static,
    >(
        &self,
        url: &str,
        method: Method<Query, Body>,
        content_type: &str,
        expected_status_code: u16,
    ) -> std::result::Result<Output, MeiliError> {
        let query = yaup::to_string(method.query())?;
        let url = if query.is_empty() {
            url.to_owned()
        } else {
            format!("{url}?{query}")
        };
        let verb = match &method {
            Method::Get { .. } => reqwest::Method::GET,
            Method::Delete { .. } => reqwest::Method::DELETE,
            Method::Post { .. } => reqwest::Method::POST,
            Method::Put { .. } => reqwest::Method::PUT,
            Method::Patch { .. } => reqwest::Method::PATCH,
        };
        let mut request = self.0.request(verb, &url);
        if let Some(body) = method.into_body() {
            request = request
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(reqwest::Body::wrap_stream(ReaderStream::new(body)));
        }
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(reqwest::Error::without_url)?;
        let body = if body.is_empty() { "null" } else { &body };
        parse_response(
            status,
            expected_status_code,
            body,
            url.split('?').next().unwrap_or_default().to_owned(),
        )
    }
}

/// Meilisearch driver for full-text search
#[cfg(feature = "meilisearch")]
pub struct MeilisearchDriver {
    client: Client<MeiliHttp>,
    write_timeout: Option<std::time::Duration>,
}

#[cfg(feature = "meilisearch")]
impl MeilisearchDriver {
    /// Create a new Meilisearch driver
    ///
    /// # Arguments
    ///
    /// * `url` - Meilisearch server URL (e.g., "http://localhost:7700")
    /// * `api_key` - Optional API key for authentication
    ///
    /// # Example
    ///
    /// ```rust
    /// use rf_search::drivers::MeilisearchDriver;
    /// let driver = MeilisearchDriver::new("http://localhost:7700", Some("masterKey")).unwrap();
    /// ```
    pub fn new(url: &str, api_key: Option<&str>) -> Result<Self> {
        let endpoint = reqwest::Url::parse(url)
            .map_err(|_| SearchError::ConfigError("invalid Meilisearch endpoint".into()))?;
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(SearchError::ConfigError(
                "invalid Meilisearch endpoint".into(),
            ));
        }
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::USER_AGENT,
            reqwest::header::HeaderValue::from_str(&qualified_version()).map_err(|_| {
                SearchError::ConfigError("invalid Meilisearch client version".into())
            })?,
        );
        if let Some(key) = api_key {
            let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| SearchError::ConfigError("invalid Meilisearch API key".into()))?;
            header.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, header);
        }
        let http = rf_tls::http_client_builder_for(&endpoint)
            .map_err(|_| {
                SearchError::ConnectionError("could not initialize Meilisearch TLS policy".into())
            })?
            .default_headers(headers)
            .build()
            .map_err(|_| {
                SearchError::ConnectionError("could not initialize Meilisearch HTTP client".into())
            })?;
        let client = Client::new_with_client(url, api_key, MeiliHttp(http));
        Ok(Self {
            client,
            write_timeout: None,
        })
    }

    /// Wait for provider tasks to succeed before returning from write operations.
    /// Enable this for import workers that need search-visible results.
    pub fn with_confirmed_writes(mut self, timeout: std::time::Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    async fn confirm(&self, task: TaskInfo, timeout: Option<std::time::Duration>) -> Result<()> {
        let Some(timeout) = timeout else {
            return Ok(());
        };
        tokio::time::timeout(timeout, async {
            loop {
                match self.client.get_task(&task).await {
                    Ok(Task::Succeeded { .. }) => return Ok(()),
                    Ok(Task::Failed { content }) => {
                        return Err(SearchError::IndexError(content.error.to_string()));
                    }
                    Ok(Task::Enqueued { .. } | Task::Processing { .. }) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(error) => return Err(SearchError::IndexError(error.to_string())),
                }
            }
        })
        .await
        .map_err(|_| {
            SearchError::IndexError(format!(
                "Meilisearch task {} did not complete before its deadline",
                task.task_uid
            ))
        })?
    }

    fn get_index(&self, index_name: &str) -> Result<Index<MeiliHttp>> {
        validate_index_name(index_name)?;
        Ok(self.client.index(index_name))
    }

    async fn write_documents<T: Searchable>(&self, documents: &[Value]) -> Result<()> {
        let task = self
            .get_index(T::index_name())?
            .add_documents(documents, Some("id"))
            .await
            .map_err(|err| SearchError::IndexError(err.to_string()))?;
        self.confirm(task, self.write_timeout).await
    }

    /// Create index with default settings
    pub async fn create_index<T: Searchable>(&self) -> Result<()> {
        let index_name = T::index_name();

        validate_index_name(index_name)?;

        // Create task to create the index
        let task = self
            .client
            .create_index(index_name, Some("id"))
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;

        self.confirm(
            task,
            Some(
                self.write_timeout
                    .unwrap_or_else(|| std::time::Duration::from_secs(5)),
            ),
        )
        .await
    }

    /// Delete an index
    pub async fn delete_index<T: Searchable>(&self) -> Result<()> {
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;

        let task = index
            .delete()
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;

        self.confirm(task, self.write_timeout).await
    }

    /// Get index statistics
    pub async fn stats<T: Searchable>(&self) -> Result<usize> {
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;

        let stats = index
            .get_stats()
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        Ok(stats.number_of_documents)
    }
}

#[cfg(feature = "meilisearch")]
fn validate_index_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SearchError::InvalidQuery(
            "invalid Meilisearch index name".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "meilisearch")]
fn quote_filter_value(value: &str) -> String {
    let value = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{value}\"")
}

#[cfg(feature = "meilisearch")]
fn validate_query_field(field: &str) -> Result<()> {
    if field.is_empty()
        || !field
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.".contains(&byte))
    {
        return Err(SearchError::InvalidQuery(
            "invalid Meilisearch query field".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "meilisearch")]
fn document_data<T: Searchable>(item: &T) -> Result<Value> {
    match serde_json::to_value(item.to_searchable()) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(SearchError::IndexError("expected a JSON object".into())),
        Err(err) => Err(SearchError::IndexError(err.to_string())),
    }
}

#[cfg(feature = "meilisearch")]
#[async_trait]
impl SearchDriver for MeilisearchDriver {
    async fn index<T: Searchable>(&self, document: &T) -> Result<()> {
        self.write_documents::<T>(&[document_data(document)?]).await
    }

    async fn index_many<T: Searchable>(&self, documents: Vec<&T>) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }

        let documents = documents
            .into_iter()
            .map(document_data)
            .collect::<Result<Vec<_>>>()?;
        self.write_documents::<T>(&documents).await
    }

    async fn search<T: Searchable>(
        &self,
        query_text: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let start = Instant::now();
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;
        let opts = options.unwrap_or_default();

        opts.validate_fields::<T>()?;
        let searchable = T::searchable_fields();
        for field in &opts.highlight_fields {
            if !searchable.contains(&field.as_str()) {
                return Err(SearchError::InvalidQuery(format!(
                    "field {field} cannot be highlighted"
                )));
            }
        }

        if opts.matches_no_documents() {
            return Ok(SearchResult::new(query_text.into()));
        }
        let mut filters = opts.filters.iter().collect::<Vec<_>>();
        filters.sort_unstable_by_key(|(field, _)| *field);
        let mut expressions = Vec::new();
        for (field, value) in filters {
            validate_query_field(field)?;
            expressions.push(format!("{field} = {}", quote_filter_value(value)));
        }
        for filter in &opts.membership_filters {
            if filter.values.is_empty() {
                continue;
            }
            validate_query_field(&filter.field)?;
            let operator = if filter.negated { "NOT IN" } else { "IN" };
            let values = filter
                .values
                .iter()
                .map(|value| quote_filter_value(value))
                .collect::<Vec<_>>()
                .join(", ");
            expressions.push(format!("{} {operator} [{values}]", filter.field));
        }
        let filter = expressions.join(" AND ");
        let sort = opts
            .sort
            .as_ref()
            .map(|(field, ascending)| {
                validate_query_field(field)?;
                let direction = if *ascending { "asc" } else { "desc" };
                Ok::<String, SearchError>(format!("{field}:{direction}"))
            })
            .transpose()?;
        let sort = sort.as_deref().map(|item| [item]);
        let highlights = opts
            .highlight_fields
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let mut request = index.search();
        request
            .with_query(query_text)
            .with_limit(opts.limit)
            .with_offset(opts.offset)
            .with_show_ranking_score(true);
        if !filter.is_empty() {
            request.with_filter(&filter);
        }
        if let Some(sort) = &sort {
            request.with_sort(sort);
        }
        if !highlights.is_empty() {
            request.with_attributes_to_highlight(Selectors::Some(&highlights));
        }
        let results = request
            .execute::<T::Model>()
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        let hits: Vec<SearchHit<T::Model>> = results
            .hits
            .into_iter()
            .map(|hit| {
                let mut formatted = hit.formatted_result.unwrap_or_default();
                let snippets = opts
                    .highlight_fields
                    .iter()
                    .filter_map(|field| match formatted.remove(field) {
                        Some(Value::String(text)) => Some((field.clone(), vec![text])),
                        _ => None,
                    })
                    .collect();
                SearchHit::new(hit.result, hit.ranking_score.unwrap_or(1.0))
                    .with_highlights(snippets)
            })
            .collect();

        let processing_time = start.elapsed().as_millis() as u64;

        Ok(SearchResult {
            hits,
            total: results.estimated_total_hits.unwrap_or(0),
            query: query_text.to_string(),
            processing_time_ms: processing_time,
            page: opts.offset.checked_div(opts.limit),
            per_page: Some(opts.limit),
        })
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;

        // The SDK interpolates single-document IDs into the URL. With the
        // batch endpoint the ID is sent as a JSON value.
        let task = index
            .delete_documents(&[id])
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        self.confirm(task, self.write_timeout).await
    }

    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        // Meilisearch handles updates automatically when you add a document with the same ID
        self.index(document).await
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;

        let task = index
            .delete_all_documents()
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;

        self.confirm(task, self.write_timeout).await
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        let index_name = T::index_name();
        let index = self.get_index(index_name)?;

        let stats = index
            .get_stats()
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        Ok(stats.number_of_documents)
    }

    async fn health_check(&self) -> Result<()> {
        let _health = self
            .client
            .health()
            .await
            .map_err(|e| SearchError::ConnectionError(e.to_string()))?;

        Ok(())
    }
}

#[cfg(feature = "meilisearch")]
#[async_trait]
impl ConfigurableDriver for MeilisearchDriver {
    async fn configure_index<T: Searchable>(&self) -> Result<()> {
        let searchable = T::searchable_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let filterable = T::filterable_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let sortable = T::sortable_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.set_searchable_fields::<T>(searchable).await?;
        self.set_filterable_fields::<T>(filterable).await?;
        self.set_sortable_fields::<T>(sortable).await
    }

    async fn set_searchable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        let task = self
            .get_index(T::index_name())?
            .set_searchable_attributes(&fields)
            .await
            .map_err(|error| SearchError::ConfigError(error.to_string()))?;
        self.confirm(task, self.write_timeout).await
    }

    async fn set_filterable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        let task = self
            .get_index(T::index_name())?
            .set_filterable_attributes(&fields)
            .await
            .map_err(|error| SearchError::ConfigError(error.to_string()))?;
        self.confirm(task, self.write_timeout).await
    }

    async fn set_sortable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        let task = self
            .get_index(T::index_name())?
            .set_sortable_attributes(&fields)
            .await
            .map_err(|error| SearchError::ConfigError(error.to_string()))?;
        self.confirm(task, self.write_timeout).await
    }
}

// Stub implementation when feature is not enabled
#[cfg(not(feature = "meilisearch"))]
pub struct MeilisearchDriver;

#[cfg(not(feature = "meilisearch"))]
impl MeilisearchDriver {
    /// Stub implementation when meilisearch feature is not enabled
    /// Returns an error instead of panicking
    pub fn new(_url: &str, _api_key: Option<&str>) -> Result<Self> {
        Err(SearchError::FeatureNotEnabled("meilisearch".to_string()))
    }
}

#[cfg(test)]
#[cfg(feature = "meilisearch")]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_meilisearch_driver_creation() {
        let result = MeilisearchDriver::new("http://localhost:7700", Some("masterKey"));
        // Just test that it constructs without panic
        assert!(result.is_ok(), "Driver creation should succeed");
    }
}
