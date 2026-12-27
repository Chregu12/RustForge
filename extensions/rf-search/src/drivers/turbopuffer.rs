//! Turbopuffer Scout lifecycle and consistent BM25 search.

use std::time::{Duration, Instant};

use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde_json::{json, Value};

use crate::{
    Result, SearchDriver, SearchError, SearchHit, SearchOptions, SearchResult, Searchable,
};

const SEARCH_FIELD: &str = "rf_search_text";
const HIGHLIGHT_SOURCE: &str = "rf_highlight_source_";
const HIGHLIGHT_RESULT: &str = "rf_highlight_result_";
const ORIGINAL_ID: &str = "rf_original_id_json";

pub struct TurbopufferDriver {
    client: reqwest::Client,
    base: Url,
    authorization: reqwest::header::HeaderValue,
    vector_dimensions: Option<usize>,
    native_embedding: Option<String>,
}

impl TurbopufferDriver {
    pub fn new(region: &str, key: &str) -> Result<Self> {
        if region.is_empty()
            || region.len() > 63
            || !region
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(SearchError::ConfigError(
                "invalid Turbopuffer region".into(),
            ));
        }
        Self::with_endpoint(&format!("https://{region}.turbopuffer.com"), key)
    }

    pub fn with_endpoint(base: &str, key: &str) -> Result<Self> {
        let base = Url::parse(base)
            .map_err(|_| SearchError::ConfigError("invalid Turbopuffer endpoint".into()))?;
        let local = base.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        if (base.scheme() != "https" && !(base.scheme() == "http" && local))
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || key.trim().is_empty()
        {
            return Err(SearchError::ConfigError(
                "Turbopuffer requires HTTPS or a loopback endpoint".into(),
            ));
        }
        let mut authorization = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| SearchError::ConfigError("invalid Turbopuffer key".into()))?;
        authorization.set_sensitive(true);
        let client = rf_tls::http_client_builder_for(&base)
            .map_err(|_| transport())?
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| transport())?;
        Ok(Self {
            client,
            base,
            authorization,
            vector_dimensions: None,
            native_embedding: None,
        })
    }

    /// Use a precomputed `vector` property in the searchable model.
    pub fn with_vector_dimensions(mut self, dimensions: usize) -> Result<Self> {
        if !(1..=4096).contains(&dimensions) {
            return Err(SearchError::ConfigError(
                "invalid Turbopuffer vector dimensions".into(),
            ));
        }
        self.vector_dimensions = Some(dimensions);
        Ok(self)
    }

    /// Opt into provider-billed ingestion and query embeddings for one model.
    pub fn with_native_embeddings(self, model: &str, dimensions: usize) -> Result<Self> {
        if model.is_empty()
            || model.len() > 128
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte))
        {
            return Err(SearchError::ConfigError(
                "invalid Turbopuffer embedding model".into(),
            ));
        }
        let mut driver = self.with_vector_dimensions(dimensions)?;
        driver.native_embedding = Some(model.into());
        Ok(driver)
    }

    pub async fn semantic_text<T: Searchable>(
        &self,
        text: &str,
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        let rank = self.native_rank(text)?;
        self.semantic_rank::<T>(rank, options).await
    }

    pub async fn hybrid_text<T: Searchable>(
        &self,
        text: &str,
        weights: [f64; 2],
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        let rank = self.native_rank(text)?;
        self.hybrid_rank::<T>(text, rank, weights, options).await
    }

    fn native_rank(&self, text: &str) -> Result<Value> {
        if self.native_embedding.is_none() || text.trim().is_empty() || text.len() > 8192 {
            return Err(SearchError::InvalidQuery(
                "Turbopuffer native embedding is unconfigured or input is invalid".into(),
            ));
        }
        Ok(json!([SEARCH_FIELD, "ANN", ["Embed", text]]))
    }

    /// Return ANN neighbors. Scores in the generic hit type are cosine similarity.
    pub async fn semantic<T: Searchable>(
        &self,
        vector: &[f32],
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        self.validate_vector(vector)?;
        self.semantic_rank::<T>(json!(["vector", "ANN", vector]), options)
            .await
    }

    async fn semantic_rank<T: Searchable>(
        &self,
        rank: Value,
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        validate_vector_options::<T>(&options)?;
        if options.matches_no_documents() {
            return Ok(Vec::new());
        }
        let mut payload = json!({"rank_by":rank,"offset":options.offset,"limit":options.limit,
            "exclude_attributes":[SEARCH_FIELD]});
        if let Some(filters) = attribute_filter(&options) {
            payload["filters"] = filters;
        }
        let body = response(
            self.namespace::<T>(Method::POST, true)?.json(&payload),
            true,
        )
        .await?;
        body.map_or(Ok(Vec::new()), |body| decode_hits(&body, true, &[]))
    }

    /// Fuse independently filtered BM25 and ANN results with weighted RRF.
    pub async fn hybrid<T: Searchable>(
        &self,
        query: &str,
        vector: &[f32],
        weights: [f64; 2],
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        self.validate_vector(vector)?;
        self.hybrid_rank::<T>(query, json!(["vector", "ANN", vector]), weights, options)
            .await
    }

    async fn hybrid_rank<T: Searchable>(
        &self,
        query: &str,
        rank: Value,
        weights: [f64; 2],
        options: SearchOptions,
    ) -> Result<Vec<SearchHit<T::Model>>> {
        validate_vector_options::<T>(&options)?;
        if options.offset != 0
            || query.trim().is_empty()
            || query.len() > 8192
            || weights
                .iter()
                .any(|value| !value.is_finite() || *value <= 0.0)
        {
            return Err(SearchError::InvalidQuery(
                "invalid Turbopuffer hybrid query".into(),
            ));
        }
        if options.matches_no_documents() {
            return Ok(Vec::new());
        }
        let candidates = options.limit.saturating_mul(3).min(750);
        let mut lexical = json!({"rank_by":[SEARCH_FIELD,"BM25",query],"limit":candidates,"exclude_attributes":[SEARCH_FIELD]});
        let mut vector =
            json!({"rank_by":rank,"limit":candidates,"exclude_attributes":[SEARCH_FIELD]});
        if let Some(filters) = attribute_filter(&options) {
            lexical["filters"] = filters.clone();
            vector["filters"] = filters;
        }
        let body = response(self.namespace::<T>(Method::POST,true)?.json(&json!({
            "queries":[lexical,vector],"limit":options.limit,"rerank_by":["RRF",{"weights":weights}]
        })),true).await?;
        body.map_or(Ok(Vec::new()), |body| decode_hits(&body, false, &[]))
    }

    fn validate_vector(&self, vector: &[f32]) -> Result<()> {
        if Some(vector.len()) != self.vector_dimensions
            || vector.iter().any(|value| !value.is_finite())
            || vector.iter().all(|value| *value == 0.0)
        {
            return Err(SearchError::InvalidQuery(
                "invalid Turbopuffer query vector".into(),
            ));
        }
        Ok(())
    }

    fn request(&self, method: Method, path: &[&str]) -> Result<RequestBuilder> {
        if path
            .iter()
            .any(|part| part.is_empty() || matches!(*part, "." | ".."))
        {
            return Err(SearchError::ConfigError(
                "invalid Turbopuffer namespace".into(),
            ));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| transport())?
            .pop_if_empty()
            .extend(path);
        Ok(self
            .client
            .request(method, url)
            .header(reqwest::header::AUTHORIZATION, self.authorization.clone()))
    }

    fn namespace<T: Searchable>(&self, method: Method, query: bool) -> Result<RequestBuilder> {
        let path = ["v2", "namespaces", T::index_name(), "query"];
        self.request(method, if query { &path } else { &path[..3] })
    }
}

#[async_trait::async_trait]
impl SearchDriver for TurbopufferDriver {
    async fn index<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index_many(vec![document]).await
    }

    async fn index_many<T: Searchable>(&self, documents: Vec<&T>) -> Result<()> {
        let fields = T::searchable_fields();
        if fields.is_empty() {
            return Err(SearchError::ConfigError(
                "Turbopuffer requires searchable fields".into(),
            ));
        }
        for batch in documents.chunks(100) {
            let rows = batch
                .iter()
                .map(|document| {
                    let id = document.search_id();
                    validate_id(&id)?;
                    let mut value =
                        serde_json::to_value(document.to_searchable()).map_err(serialization)?;
                    let row = value.as_object_mut().ok_or_else(|| {
                        SearchError::SerializationError(
                            "Turbopuffer requires document objects".into(),
                        )
                    })?;
                    if row.contains_key(SEARCH_FIELD) || row.contains_key(ORIGINAL_ID) {
                        return Err(SearchError::SerializationError(
                            "document uses reserved Turbopuffer attributes".into(),
                        ));
                    }
                    if self.vector_dimensions.is_some()
                        && (self.native_embedding.is_none() || row.contains_key("vector"))
                    {
                        let vector: Vec<f32> = serde_json::from_value(
                            row.get("vector").cloned().ok_or_else(|| {
                                SearchError::SerializationError(
                                    "missing Turbopuffer vector field".into(),
                                )
                            })?,
                        )
                        .map_err(serialization)?;
                        self.validate_vector(&vector)?;
                    }
                    let text = fields
                        .iter()
                        .filter_map(|field| row.get(*field).and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if let Some(original) = row.insert("id".into(), json!(id)) {
                        row.insert(ORIGINAL_ID.into(), json!(original.to_string()));
                    }
                    for (index, field) in fields.iter().enumerate() {
                        let key = format!("{HIGHLIGHT_SOURCE}{index}");
                        let text = row
                            .get(*field)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if row.insert(key, json!(text)).is_some() {
                            return Err(SearchError::SerializationError(
                                "reserved Turbopuffer highlight attribute".into(),
                            ));
                        }
                    }
                    row.insert(SEARCH_FIELD.into(), json!(text));
                    Ok(value)
                })
                .collect::<Result<Vec<_>>>()?;
            let mut payload = json!({"upsert_rows":rows,
                "schema":{(SEARCH_FIELD):{"type":"string","full_text_search":true}},
            });
            for index in 0..fields.len() {
                payload["schema"][format!("{HIGHLIGHT_SOURCE}{index}")] =
                    json!({"type":"string","full_text_search":true});
            }
            if let Some(dimensions) = self.vector_dimensions {
                payload["distance_metric"] = json!("cosine_distance");
                payload["schema"]["vector"] =
                    json!({"type":format!("[{dimensions}]f32"),"ann":true});
                if let Some(model) = &self.native_embedding {
                    payload["schema"][SEARCH_FIELD]["embed"] =
                        json!({"model":model,"dims":dimensions,"attribute":"vector"});
                }
            }
            response(
                self.namespace::<T>(Method::POST, false)?.json(&payload),
                false,
            )
            .await?;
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
        if !(1..=250).contains(&options.limit)
            || options.offset.saturating_add(options.limit) > 10_000
            || query.len() > 8192
        {
            return Err(SearchError::InvalidQuery(
                "unsupported Turbopuffer page or query length".into(),
            ));
        }
        let query = query.trim();
        if options.matches_no_documents() {
            return Ok(SearchResult::new(query.into()));
        }
        let mut predicates = attribute_predicates(&options);
        if !query.is_empty() {
            predicates.push(json!([SEARCH_FIELD, "ContainsAnyToken", query]));
        }
        let rank = match &options.sort {
            Some((field, asc)) => json!([field, if *asc { "asc" } else { "desc" }]),
            None if query.is_empty() => json!(["id", "asc"]),
            None => json!([SEARCH_FIELD, "BM25", query]),
        };
        let mut listing = json!({"rank_by":rank,"offset":options.offset,"limit":options.limit,"exclude_attributes":[SEARCH_FIELD]});
        let fields = T::searchable_fields();
        listing["exclude_attributes"] = json!(std::iter::once(SEARCH_FIELD.to_owned())
            .chain((0..fields.len()).map(|index| format!("{HIGHLIGHT_SOURCE}{index}")))
            .collect::<Vec<_>>());
        let mut highlights = Vec::new();
        let mut computed = serde_json::Map::new();
        for field in &options.highlight_fields {
            let index = fields
                .iter()
                .position(|name| *name == field)
                .ok_or_else(|| {
                    SearchError::InvalidQuery("highlight field is not searchable".into())
                })?;
            let key = format!("{HIGHLIGHT_RESULT}{index}");
            if !query.is_empty() {
                computed.insert(key.clone(), json!(["Highlight",format!("{HIGHLIGHT_SOURCE}{index}"),{
                    "rank_fragments_by":["$fragment","BM25",query],"fragment_limit":3,"include_offsets":"utf-8"
                }]));
                highlights.push((key, field.clone()));
            }
        }
        if !computed.is_empty() {
            listing["compute_attributes"] = Value::Object(computed);
        }
        let mut counting = json!({"aggregate_by":{"total":["Count"]}});
        if !predicates.is_empty() {
            let filter = json!(["And", predicates]);
            listing["filters"] = filter.clone();
            counting["filters"] = filter;
        }
        let start = Instant::now();
        let body = response(
            self.namespace::<T>(Method::POST, true)?
                .json(&json!({"queries":[listing,counting]})),
            true,
        )
        .await?;
        let mut result = SearchResult::new(query.into())
            .with_processing_time(start.elapsed().as_millis() as u64);
        result.per_page = Some(options.limit);
        if options.offset.is_multiple_of(options.limit) {
            result.page = Some(options.offset / options.limit + 1);
        }
        if let Some(body) = body {
            result.total = aggregate(&body["results"][1])?;
            result.hits = decode_hits(&body["results"][0], false, &highlights)?;
        }
        Ok(result)
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        response(
            self.namespace::<T>(Method::POST, false)?
                .json(&json!({"deletes":[id]})),
            true,
        )
        .await?;
        Ok(())
    }

    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index(document).await
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        response(self.namespace::<T>(Method::DELETE, false)?, true).await?;
        Ok(())
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        let body = response(
            self.namespace::<T>(Method::POST, true)?
                .json(&json!({"aggregate_by":{"total":["Count"]}})),
            true,
        )
        .await?;
        body.map_or(Ok(0), |body| aggregate(&body))
    }

    async fn health_check(&self) -> Result<()> {
        response(
            self.request(Method::GET, &["v1", "namespaces"])?
                .query(&[("page_size", 1)]),
            false,
        )
        .await?;
        Ok(())
    }
}

fn validate_vector_options<T: Searchable>(options: &SearchOptions) -> Result<()> {
    options.validate_fields::<T>()?;
    if !(1..=250).contains(&options.limit)
        || options.offset.saturating_add(options.limit) > 10_000
        || !options.highlight_fields.is_empty()
        || options.sort.is_some()
    {
        return Err(SearchError::InvalidQuery(
            "unsupported Turbopuffer vector paging, highlighting or sort".into(),
        ));
    }
    Ok(())
}
fn attribute_filter(options: &SearchOptions) -> Option<Value> {
    let predicates = attribute_predicates(options);
    (!predicates.is_empty()).then(|| json!(["And", predicates]))
}

fn attribute_predicates(options: &SearchOptions) -> Vec<Value> {
    options
        .filters
        .iter()
        .map(|(field, value)| json!([field, "Eq", value]))
        .chain(
            options
                .membership_filters
                .iter()
                .filter(|filter| !filter.values.is_empty())
                .map(|filter| {
                    let operator = if filter.negated { "NotIn" } else { "In" };
                    json!([filter.field, operator, filter.values])
                }),
        )
        .collect()
}

fn decode_hits<T: serde::de::DeserializeOwned>(
    body: &Value,
    cosine: bool,
    highlights: &[(String, String)],
) -> Result<Vec<SearchHit<T>>> {
    let rows = body["rows"].as_array().ok_or_else(invalid_response)?;
    rows.iter()
        .cloned()
        .map(|mut row| {
            let fields = row.as_object_mut().ok_or_else(invalid_response)?;
            let score = fields
                .remove("$dist")
                .and_then(|value| value.as_f64())
                .unwrap_or_default();
            if let Some(original) = fields.remove(ORIGINAL_ID) {
                let original = original.as_str().ok_or_else(invalid_response)?;
                fields.insert(
                    "id".into(),
                    serde_json::from_str(original).map_err(serialization)?,
                );
            }
            fields.retain(|key, _| key != SEARCH_FIELD && !key.starts_with(HIGHLIGHT_SOURCE));
            let mut snippets = std::collections::HashMap::new();
            for (key, field) in highlights {
                if let Some(fragments) = fields
                    .remove(key)
                    .and_then(|value| value.as_array().cloned())
                {
                    snippets.insert(
                        field.clone(),
                        fragments.iter().filter_map(mark_fragment).collect(),
                    );
                }
            }
            let hit = SearchHit::new(
                serde_json::from_value(row).map_err(serialization)?,
                if cosine { 1.0 - score } else { score },
            );
            Ok(if snippets.is_empty() {
                hit
            } else {
                hit.with_highlights(snippets)
            })
        })
        .collect()
}

fn mark_fragment(value: &Value) -> Option<String> {
    let text = value["text"].as_str()?;
    let base = usize::try_from(value["fragment_range"][0].as_u64()?).ok()?;
    let mut offset = 0;
    let mut marked = String::new();
    for pair in value["match_ranges"].as_array()? {
        let start = usize::try_from(pair[0].as_u64()?).ok()?.checked_sub(base)?;
        let end = usize::try_from(pair[1].as_u64()?).ok()?.checked_sub(base)?;
        escape(&mut marked, text.get(offset..start)?);
        marked.push_str("<mark>");
        escape(&mut marked, text.get(start..end)?);
        marked.push_str("</mark>");
        offset = end;
    }
    escape(&mut marked, text.get(offset..)?);
    Some(marked)
}

fn escape(output: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            _ => output.push(ch),
        }
    }
}

async fn response(request: RequestBuilder, missing_is_empty: bool) -> Result<Option<Value>> {
    let response = request.send().await.map_err(|_| transport())?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND && missing_is_empty {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(SearchError::QueryError(format!(
            "Turbopuffer returned status {}",
            status.as_u16()
        )));
    }
    Ok(Some(response.json().await.map_err(|_| invalid_response())?))
}

fn aggregate(body: &Value) -> Result<usize> {
    body["aggregations"]["total"]
        .as_u64()
        .and_then(|total| total.try_into().ok())
        .ok_or_else(invalid_response)
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        return Err(SearchError::IndexError(
            "invalid Turbopuffer document ID".into(),
        ));
    }
    Ok(())
}

fn invalid_response() -> SearchError {
    SearchError::QueryError("invalid Turbopuffer response".into())
}
fn transport() -> SearchError {
    SearchError::ConnectionError("Turbopuffer HTTP transport failed".into())
}
fn serialization(_: serde_json::Error) -> SearchError {
    SearchError::SerializationError("invalid Turbopuffer document".into())
}
