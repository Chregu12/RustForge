//! Algolia search driver for rf-search
//!
//! Provides integration with Algolia's hosted search service.

use crate::driver::{ConfigurableDriver, Result, SearchDriver, SearchError};
use crate::searchable::{SearchHit, SearchOptions, SearchResult, Searchable};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

// Only compile when algolia feature is enabled
#[cfg(feature = "algolia")]
use reqwest::{Client, Url};

/// Algolia search driver configuration
#[derive(Clone)]
pub struct AlgoliaConfig {
    /// Algolia Application ID
    pub app_id: String,

    /// Algolia API Key
    pub api_key: String,

    /// Base API URL (defaults to `https://APP_ID.algolia.net`)
    pub api_url: Option<String>,

    /// Timeout for requests in seconds
    pub timeout_secs: u64,
}

impl AlgoliaConfig {
    /// Create a new Algolia configuration
    pub fn new(app_id: impl Into<String>, api_key: impl Into<String>) -> Self {
        let app_id = app_id.into();
        Self {
            api_url: Some(format!("https://{}.algolia.net", app_id)),
            app_id,
            api_key: api_key.into(),
            timeout_secs: 30,
        }
    }

    /// Set custom API URL
    pub fn api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = Some(url.into());
        self
    }

    /// Set request timeout
    pub fn timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
}

/// Algolia search driver
pub struct AlgoliaDriver {
    config: AlgoliaConfig,
    client: Client,
    write_timeout: Option<std::time::Duration>,
}

impl AlgoliaDriver {
    /// Create a new Algolia driver
    pub fn new(config: AlgoliaConfig) -> Self {
        Self::try_new(config).expect("failed to initialize Algolia HTTP client")
    }

    pub fn try_new(config: AlgoliaConfig) -> Result<Self> {
        let client = rf_tls::http_client_builder()
            .map_err(|_| {
                SearchError::ConnectionError("could not initialize Algolia TLS policy".into())
            })?
            .no_proxy()
            .timeout(std::time::Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|_| {
                SearchError::ConnectionError("could not initialize Algolia HTTP client".into())
            })?;

        Ok(Self {
            config,
            client,
            write_timeout: None,
        })
    }

    pub fn with_confirmed_writes(mut self, timeout: std::time::Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    async fn write(
        &self,
        index: &str,
        method: reqwest::Method,
        path: &[&str],
        payload: Option<Value>,
        timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let response: Value = self
            .request(method, self.request_url(path)?, payload)
            .await?;
        let Some(timeout) = timeout else {
            return Ok(());
        };
        let task = response["taskID"]
            .as_u64()
            .ok_or_else(|| SearchError::IndexError("Algolia response omitted taskID".into()))?
            .to_string();
        let url = self.request_url(&[index, "task", &task])?;
        tokio::time::timeout(timeout, async {
            loop {
                let status: Value = self
                    .request(reqwest::Method::GET, url.clone(), None)
                    .await?;
                match status["status"].as_str() {
                    Some("published") => return Ok(()),
                    Some("notPublished") => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await
                    }
                    _ => {
                        return Err(SearchError::IndexError(
                            "unknown Algolia task status".into(),
                        ));
                    }
                }
            }
        })
        .await
        .map_err(|_| {
            SearchError::IndexError(format!(
                "Algolia task {task} did not finish before its deadline"
            ))
        })?
    }

    /// Get base URL for API requests
    fn base_url(&self) -> String {
        self.config
            .api_url
            .clone()
            .unwrap_or_else(|| format!("https://{}.algolia.net", self.config.app_id))
    }

    fn request_url(&self, index_path: &[&str]) -> Result<Url> {
        if index_path
            .iter()
            .any(|part| matches!(*part, "" | "." | "..") || part.contains(['\t', '\r', '\n']))
        {
            return Err(SearchError::InvalidQuery(
                "invalid Algolia path segment".into(),
            ));
        }
        let mut url = Url::parse(&self.base_url())
            .map_err(|err| SearchError::ConnectionError(err.to_string()))?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if !(url.scheme() == "https" || url.scheme() == "http" && loopback)
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(SearchError::ConnectionError(
                "invalid Algolia API URL".into(),
            ));
        }
        url.path_segments_mut()
            .map_err(|_| SearchError::ConnectionError("invalid Algolia API URL".into()))?
            .pop_if_empty()
            .extend(["1", "indexes"])
            .extend(index_path);
        Ok(url)
    }

    /// Execute a request with Algolia headers
    async fn request<T: for<'de> Deserialize<'de>>(
        &self,
        method: reqwest::Method,
        url: Url,
        body: Option<Value>,
    ) -> Result<T> {
        let mut request = self
            .client
            .request(method, url)
            .header("X-Algolia-Application-Id", &self.config.app_id)
            .header("X-Algolia-API-Key", &self.config.api_key)
            .header("Content-Type", "application/json");

        if let Some(body_data) = body {
            request = request.json(&body_data);
        }

        let response = request
            .send()
            .await
            .map_err(|e| SearchError::ConnectionError(e.to_string()))?;

        if !response.status().is_success() {
            let status = response.status();
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(SearchError::QueryError(format!(
                "Algolia error {}: {}",
                status, error_text
            )));
        }

        response
            .json()
            .await
            .map_err(|e| SearchError::QueryError(e.to_string()))
    }
}

fn document_data<T: Searchable>(item: &T) -> Result<Map<String, Value>> {
    match serde_json::to_value(item.to_searchable()) {
        Ok(Value::Object(document)) => Ok(document),
        Ok(_) => Err(SearchError::IndexError("expected a JSON object".into())),
        Err(err) => Err(SearchError::IndexError(err.to_string())),
    }
}

fn batch_entry<T: Searchable>(item: &T) -> Result<Value> {
    let mut document = document_data(item)?;
    document.insert("objectID".into(), Value::String(item.search_id()));
    Ok(json!({ "action": "addObject", "body": document }))
}

#[async_trait]
impl SearchDriver for AlgoliaDriver {
    async fn index<T: Searchable>(&self, item: &T) -> Result<()> {
        let data = Value::Object(document_data(item)?);
        self.write(
            T::index_name(),
            reqwest::Method::PUT,
            &[T::index_name(), &item.search_id()],
            Some(data),
            self.write_timeout,
        )
        .await
    }

    async fn index_many<T: Searchable>(&self, items: Vec<&T>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let requests = items
            .into_iter()
            .map(batch_entry)
            .collect::<Result<Vec<_>>>()?;
        self.write(
            T::index_name(),
            reqwest::Method::POST,
            &[T::index_name(), "batch"],
            Some(json!({"requests":requests})),
            self.write_timeout,
        )
        .await
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        self.write(
            T::index_name(),
            reqwest::Method::DELETE,
            &[T::index_name(), id],
            None,
            self.write_timeout,
        )
        .await
    }

    async fn search<T: Searchable>(
        &self,
        query: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let opts = options.unwrap_or_default();
        opts.validate_fields::<T>()?;
        if opts.matches_no_documents() {
            return Ok(SearchResult::new(query.into()));
        }
        let index = opts
            .sort
            .as_ref()
            .map(|(field, ascending)| replica_name(T::index_name(), field, *ascending))
            .transpose()?;
        let url = self.request_url(&[index.as_deref().unwrap_or(T::index_name()), "query"])?;
        let mut search_params = json!({
            "query": query,
            "offset": opts.offset,
            "length": opts.limit,
        });

        let mut filters = opts.filters.iter().collect::<Vec<_>>();
        filters.sort_unstable_by_key(|(field, _)| *field);
        let mut expressions = filters
            .into_iter()
            .map(|(field, value)| {
                validate_attribute(field)?;
                algolia_facet(field, value)
            })
            .collect::<Result<Vec<_>>>()?;
        for filter in &opts.membership_filters {
            if filter.values.is_empty() {
                continue;
            }
            validate_attribute(&filter.field)?;
            let facets = filter
                .values
                .iter()
                .map(|value| algolia_facet(&filter.field, value))
                .collect::<Result<Vec<_>>>()?;
            if filter.negated {
                expressions.extend(facets.into_iter().map(|facet| format!("NOT {facet}")));
            } else {
                expressions.push(format!("({})", facets.join(" OR ")));
            }
        }
        if !expressions.is_empty() {
            search_params["filters"] = Value::String(expressions.join(" AND "));
        }

        if !opts.highlight_fields.is_empty() {
            search_params["attributesToHighlight"] = json!(opts.highlight_fields);
        }

        #[derive(Deserialize)]
        struct AlgoliaResponse<M> {
            hits: Vec<AlgoliaHit<M>>,
            #[serde(rename = "nbHits")]
            nb_hits: usize,
            #[serde(rename = "processingTimeMS", default)]
            processing_time_ms: u64,
        }

        #[derive(Deserialize)]
        struct AlgoliaHit<M> {
            #[serde(rename = "objectID")]
            #[allow(dead_code)]
            // deserialize-only: present in the Algolia response, not read
            object_id: String,
            #[serde(flatten)]
            document: M,
            #[serde(rename = "_highlightResult", default)]
            highlight_result: Option<HashMap<String, HighlightField>>,
        }

        #[derive(Deserialize)]
        struct HighlightField {
            value: String,
        }

        let response: AlgoliaResponse<T::Model> = self
            .request(reqwest::Method::POST, url, Some(search_params))
            .await?;

        let total = response.nb_hits;
        let hits: Vec<SearchHit<T::Model>> = response
            .hits
            .into_iter()
            .enumerate()
            .map(|(idx, hit)| {
                let score = if total > 0 {
                    ((total - idx) as f64) / (total as f64)
                } else {
                    0.0
                };
                let highlights: Option<HashMap<String, Vec<String>>> = hit
                    .highlight_result
                    .map(|hr| hr.into_iter().map(|(k, v)| (k, vec![v.value])).collect());
                SearchHit {
                    document: hit.document,
                    score,
                    highlights,
                    metadata: None,
                }
            })
            .collect();

        Ok(SearchResult {
            hits,
            total,
            query: query.to_string(),
            processing_time_ms: response.processing_time_ms,
            page: opts.offset.checked_div(opts.limit),
            per_page: Some(opts.limit),
        })
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        self.write(
            T::index_name(),
            reqwest::Method::POST,
            &[T::index_name(), "clear"],
            None,
            self.write_timeout,
        )
        .await
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        let url = self.request_url(&[T::index_name(), "query"])?;

        // Query with limit 0 just to get total count
        let params = json!({"query": "", "hitsPerPage": 0});

        #[derive(Deserialize)]
        struct CountResponse {
            #[serde(rename = "nbHits")]
            nb_hits: usize,
        }

        let response: CountResponse = self
            .request(reqwest::Method::POST, url, Some(params))
            .await?;

        Ok(response.nb_hits)
    }

    async fn health_check(&self) -> Result<()> {
        let url = self.request_url(&[])?;

        // Try to list indexes as a health check
        let _: Value = self.request(reqwest::Method::GET, url, None).await?;

        Ok(())
    }
}

#[async_trait]
impl ConfigurableDriver for AlgoliaDriver {
    async fn configure_index<T: Searchable>(&self) -> Result<()> {
        let searchable = T::searchable_fields();
        let filterable = T::filterable_fields();
        let sortable: Vec<_> = T::sortable_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        for attribute in searchable.iter().chain(filterable.iter()) {
            validate_attribute(attribute)?;
        }
        let settings =
            json!({"searchableAttributes":searchable,"attributesForFaceting":filterable});
        let timeout = if sortable.is_empty() {
            self.write_timeout
        } else {
            Some(
                self.write_timeout
                    .unwrap_or(std::time::Duration::from_secs(5)),
            )
        };
        self.write(
            T::index_name(),
            reqwest::Method::PUT,
            &[T::index_name(), "settings"],
            Some(settings),
            timeout,
        )
        .await?;
        self.set_sortable_fields::<T>(sortable).await
    }

    async fn set_searchable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        self.write(
            T::index_name(),
            reqwest::Method::PUT,
            &[T::index_name(), "settings"],
            Some(json!({"searchableAttributes":fields})),
            self.write_timeout,
        )
        .await
    }

    async fn set_filterable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        self.write(
            T::index_name(),
            reqwest::Method::PUT,
            &[T::index_name(), "settings"],
            Some(json!({"attributesForFaceting":fields})),
            self.write_timeout,
        )
        .await
    }

    async fn set_sortable_fields<T: Searchable>(&self, fields: Vec<String>) -> Result<()> {
        if fields.is_empty() {
            return Ok(());
        }
        let index = T::index_name();
        let mut ranking = Vec::new();
        for field in fields {
            for ascending in [true, false] {
                let replica = replica_name(index, &field, ascending)?;
                let order = if ascending { "asc" } else { "desc" };
                ranking.push((replica, format!("{order}({field})")));
            }
        }
        let existing: Value = self
            .request(
                reqwest::Method::GET,
                self.request_url(&[index, "settings"])?,
                None,
            )
            .await?;
        let mut names = existing["replicas"]
            .as_array()
            .map_or(Vec::new(), |values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        for (replica, _) in &ranking {
            if !names.contains(replica) {
                names.push(replica.clone());
            }
        }
        let timeout = Some(
            self.write_timeout
                .unwrap_or(std::time::Duration::from_secs(5)),
        );
        self.write(
            index,
            reqwest::Method::PUT,
            &[index, "settings"],
            Some(json!({"replicas":names})),
            timeout,
        )
        .await?;
        for (replica, order) in ranking {
            let settings = json!({"ranking":[order,"typo","geo","words","filters","proximity","attribute","exact","custom"],
                "searchableAttributes":T::searchable_fields(), "attributesForFaceting":T::filterable_fields()});
            self.write(
                &replica,
                reqwest::Method::PUT,
                &[&replica, "settings"],
                Some(settings),
                timeout,
            )
            .await?;
        }
        Ok(())
    }
}

fn algolia_facet(field: &str, value: &str) -> Result<String> {
    let value = serde_json::to_string(value)
        .map_err(|error| SearchError::SerializationError(error.to_string()))?;
    Ok(format!("{field}:{value}"))
}

fn validate_attribute(attribute: &str) -> Result<()> {
    if attribute.is_empty()
        || !attribute
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.".contains(&byte))
    {
        return Err(SearchError::InvalidQuery(
            "invalid Algolia attribute".into(),
        ));
    }
    Ok(())
}

fn replica_name(index: &str, attribute: &str, ascending: bool) -> Result<String> {
    validate_attribute(attribute)?;
    let direction = if ascending { "asc" } else { "desc" };
    Ok(format!("{index}_{attribute}_{direction}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Serialize, Deserialize)]
    struct TestDoc {
        id: String,
        title: String,
        content: String,
    }

    impl Searchable for TestDoc {
        type Model = Self;

        fn searchable_fields() -> Vec<&'static str> {
            vec!["title", "content"]
        }
        fn to_searchable(&self) -> Self::Model {
            self.clone()
        }
        fn search_id(&self) -> String {
            self.id.clone()
        }
        fn index_name() -> &'static str {
            "test_docs"
        }
    }

    #[test]
    fn batch_entries_use_the_document_identity() {
        let doc = TestDoc {
            id: "10".into(),
            title: "Post".into(),
            content: "Body".into(),
        };
        let entry = batch_entry(&doc).unwrap();
        assert_eq!(entry["action"], "addObject");
        assert_eq!(entry["body"]["objectID"], doc.search_id());
        assert_eq!(entry["body"]["content"], "Body");
    }

    #[test]
    fn test_algolia_config() {
        let config = AlgoliaConfig::new("TEST_APP_ID", "test_key").timeout(60);

        assert_eq!(config.app_id, "TEST_APP_ID");
        assert_eq!(config.timeout_secs, 60);
        assert!(config.api_url.unwrap().contains("TEST_APP_ID"));
    }

    #[test]
    fn test_algolia_driver_creation() {
        let config = AlgoliaConfig::new("TEST_APP_ID", "test_key");
        let driver = AlgoliaDriver::new(config);

        assert!(driver.base_url().contains("TEST_APP_ID"));
    }
}
