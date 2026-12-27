//! Rerank a bounded set of existing search results with a scoring provider.

use std::{net::SocketAddr, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum candidate count and requested result count.
pub const MAX_DOCUMENTS: usize = 128;
/// Maximum UTF-8 byte length of the query.
pub const MAX_QUERY_BYTES: usize = 4 * 1024;
/// Maximum UTF-8 byte length of each document.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024;
/// Maximum combined UTF-8 bytes of the query and candidate texts.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;
/// Maximum bytes of a successful loopback HTTP response.
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_TIMEOUT: Duration = Duration::from_secs(120);

/// A candidate retrieved by the application. Only its text goes to the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankDocument<Id, Metadata = ()> {
    pub id: Id,
    pub text: String,
    pub metadata: Metadata,
}

/// A scored reference to the original candidate.
#[derive(Debug, PartialEq)]
pub struct RankedDocument<'a, Id, Metadata> {
    pub index: usize,
    pub score: f64,
    pub document: &'a RerankDocument<Id, Metadata>,
}

/// Validated positional input available to a scoring provider.
#[derive(Serialize)]
pub struct RerankRequest<'a> {
    query: &'a str,
    documents: &'a [&'a str],
    limit: usize,
}

impl<'a> RerankRequest<'a> {
    pub fn query(&self) -> &'a str {
        self.query
    }

    pub fn documents(&self) -> &'a [&'a str] {
        self.documents
    }

    pub fn limit(&self) -> usize {
        self.limit
    }
}

/// A candidate position and relevance score returned by a provider.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
pub struct RerankScore {
    pub index: usize,
    #[serde(alias = "relevance_score")]
    pub score: f64,
}

/// Errors from request validation, scoring, or the local transport.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RerankError {
    #[error("invalid reranking input: {0}")]
    InvalidInput(&'static str),
    #[error("reranking timed out")]
    Timeout,
    #[error("reranking provider failed")]
    ProviderFailure,
    #[error("reranking endpoint must be a loopback address with a nonzero port")]
    InvalidEndpoint,
    #[error("reranking HTTP transport failed")]
    Transport,
    #[error("reranking endpoint returned HTTP {0}")]
    HttpStatus(u16),
    #[error("reranking HTTP response exceeds its byte limit")]
    ResponseTooLarge,
    #[error("invalid reranking JSON response")]
    InvalidResponse,
    #[error("reranking provider returned too many results")]
    TooManyResults,
    #[error("reranking provider referenced unknown candidate index {0}")]
    UnknownIndex(usize),
    #[error("reranking provider repeated candidate index {0}")]
    DuplicateIndex(usize),
    #[error("reranking provider returned a non-finite score for candidate index {0}")]
    NonFiniteScore(usize),
}

/// A service that scores candidate texts relative to a query.
/// Return at most the requested count. The caller validates and sorts the positions.
#[async_trait]
pub trait RerankProvider: Send + Sync {
    async fn score(&self, request: &RerankRequest<'_>) -> Result<Vec<RerankScore>, RerankError>;
}

/// Applies input limits, a deadline, and validation to any scoring provider.
pub struct Reranker<P> {
    provider: P,
    timeout: Duration,
}

impl<P: RerankProvider> Reranker<P> {
    /// Create a reranker with a 30-second provider timeout.
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            timeout: Duration::from_secs(30),
        }
    }

    /// Set a positive provider timeout of at most 120 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, RerankError> {
        if timeout.is_zero() || timeout > MAX_TIMEOUT {
            return Err(RerankError::InvalidInput("timeout must be in (0, 120s]"));
        }
        self.timeout = timeout;
        Ok(self)
    }

    /// Score existing candidates. Results use descending scores with ties in
    /// original input order. The provider may return a subset. An empty
    /// candidate slice returns an empty result without contacting the provider.
    pub async fn rerank<'a, Id, Metadata>(
        &self,
        query: &str,
        candidates: &'a [RerankDocument<Id, Metadata>],
        limit: usize,
    ) -> Result<Vec<RankedDocument<'a, Id, Metadata>>, RerankError> {
        if query.len() > MAX_QUERY_BYTES || query.trim().is_empty() {
            return Err(RerankError::InvalidInput("empty or oversized query"));
        }
        if candidates.len() > MAX_DOCUMENTS {
            return Err(RerankError::InvalidInput("too many candidates"));
        }
        if !(1..=MAX_DOCUMENTS).contains(&limit) {
            return Err(RerankError::InvalidInput("limit must be in 1..=128"));
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let documents: Vec<_> = candidates.iter().map(|item| item.text.as_str()).collect();
        let mut input_bytes = query.len();
        for text in &documents {
            if text.len() > MAX_DOCUMENT_BYTES || text.trim().is_empty() {
                return Err(RerankError::InvalidInput(
                    "empty or oversized candidate text",
                ));
            }
            input_bytes += text.len();
        }
        if input_bytes > MAX_INPUT_BYTES {
            return Err(RerankError::InvalidInput(
                "combined text exceeds its byte limit",
            ));
        }

        let request = RerankRequest {
            query,
            documents: &documents,
            limit: limit.min(documents.len()),
        };
        let scores = tokio::time::timeout(self.timeout, self.provider.score(&request))
            .await
            .map_err(|_| RerankError::Timeout)??;
        if scores.len() > request.limit {
            return Err(RerankError::TooManyResults);
        }

        let mut seen = vec![false; candidates.len()];
        let mut ranked = Vec::with_capacity(scores.len());
        for RerankScore { index, score } in scores {
            let document = candidates
                .get(index)
                .ok_or(RerankError::UnknownIndex(index))?;
            if seen[index] {
                return Err(RerankError::DuplicateIndex(index));
            }
            if !score.is_finite() {
                return Err(RerankError::NonFiniteScore(index));
            }
            seen[index] = true;
            ranked.push(RankedDocument {
                index,
                score,
                document,
            });
        }
        ranked.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .expect("scores were validated as finite")
                .then(left.index.cmp(&right.index))
        });
        Ok(ranked)
    }
}

/// HTTP adapter for a scoring server on a literal loopback socket.
/// Uses `POST /rerank` with JSON and bypasses proxies and redirects.
pub struct LoopbackRerankProvider {
    endpoint: String,
    http: reqwest::Client,
}

impl LoopbackRerankProvider {
    pub fn new(address: SocketAddr) -> Result<Self, RerankError> {
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err(RerankError::InvalidEndpoint);
        }
        let http = rf_tls::http_client_builder()
            .map_err(|_| RerankError::Transport)?
            .no_proxy()
            .retry(reqwest::retry::never())
            .timeout(MAX_TIMEOUT)
            .build()
            .map_err(|_| RerankError::Transport)?;
        let address = SocketAddr::new(address.ip(), address.port());
        Ok(Self {
            endpoint: format!("http://{address}/rerank"),
            http,
        })
    }
}

#[derive(Deserialize)]
struct ScoreResponse {
    results: Vec<RerankScore>,
}

#[async_trait]
impl RerankProvider for LoopbackRerankProvider {
    async fn score(&self, request: &RerankRequest<'_>) -> Result<Vec<RerankScore>, RerankError> {
        let response = self
            .http
            .post(&self.endpoint)
            .json(request)
            .send()
            .await
            .map_err(http_error)?;
        parse_scores(response).await
    }
}

/// Native Cohere v2 scoring with positional results and bounded response size.
pub struct CohereRerankProvider {
    api_key: String,
    model: String,
    base_url: String,
    http: reqwest::Client,
}

impl CohereRerankProvider {
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Result<Self, RerankError> {
        let http = rf_tls::http_client_builder()
            .map_err(|_| RerankError::Transport)?
            .no_proxy()
            .timeout(MAX_TIMEOUT)
            .build()
            .map_err(|_| RerankError::Transport)?;
        Ok(Self {
            api_key: api_key.into(),
            model: model.into(),
            base_url: "https://api.cohere.com/v2".into(),
            http,
        })
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

#[async_trait]
impl RerankProvider for CohereRerankProvider {
    async fn score(&self, request: &RerankRequest<'_>) -> Result<Vec<RerankScore>, RerankError> {
        let endpoint = crate::provider::protected_url(&self.base_url, "/rerank");
        let response = self
            .http
            .post(endpoint)
            .bearer_auth(&self.api_key)
            .json(&serde_json::json!({
                "model":self.model, "query":request.query(),
                "documents":request.documents(), "top_n":request.limit(),
            }))
            .send()
            .await
            .map_err(http_error)?;
        parse_scores(response).await
    }
}

async fn parse_scores(mut response: reqwest::Response) -> Result<Vec<RerankScore>, RerankError> {
    let status = response.status();
    if !status.is_success() {
        return Err(RerankError::HttpStatus(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(RerankError::ResponseTooLarge);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            return Err(RerankError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let parsed: ScoreResponse =
        serde_json::from_slice(&body).map_err(|_| RerankError::InvalidResponse)?;
    Ok(parsed.results)
}

fn http_error(error: reqwest::Error) -> RerankError {
    if error.is_timeout() {
        RerankError::Timeout
    } else {
        RerankError::Transport
    }
}
