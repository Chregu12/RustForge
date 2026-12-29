//! Request builder implementation

use crate::auth::Auth;
use crate::headers::parse_header;
use crate::response::Response;
use crate::retry::{DefaultRetryPolicy, RetryPolicy};
use crate::{ClientError, HttpClient};
use reqwest::{header, Method};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum RequestMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Custom(Method),
}

impl From<RequestMethod> for Method {
    fn from(method: RequestMethod) -> Self {
        match method {
            RequestMethod::Get => Method::GET,
            RequestMethod::Post => Method::POST,
            RequestMethod::Put => Method::PUT,
            RequestMethod::Patch => Method::PATCH,
            RequestMethod::Delete => Method::DELETE,
            RequestMethod::Head => Method::HEAD,
            RequestMethod::Custom(method) => method,
        }
    }
}

/// Fluent request builder
pub struct RequestBuilder {
    client: Option<HttpClient>,
    method: RequestMethod,
    url: String,
    headers: HashMap<String, String>,
    query: Vec<(String, String)>,
    body: Option<RequestBody>,
    auth: Option<Auth>,
    timeout: Option<Duration>,
    retry: Option<bool>,
    max_response_bytes: Option<usize>,
}

enum RequestBody {
    Json(serde_json::Value),
    Form(HashMap<String, String>),
    Text(String),
    Bytes(Vec<u8>),
    Multipart(reqwest::multipart::Form),
}

impl RequestBuilder {
    pub(crate) fn new(
        client: impl Into<Option<HttpClient>>,
        method: RequestMethod,
        url: impl Into<String>,
    ) -> Self {
        Self {
            client: client.into(),
            method,
            url: url.into(),
            headers: HashMap::new(),
            query: Vec::new(),
            body: None,
            auth: None,
            timeout: None,
            retry: None,
            max_response_bytes: None,
        }
    }

    pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(key.into().to_ascii_lowercase(), value.into());
        self
    }

    pub fn headers(mut self, headers: HashMap<String, String>) -> Self {
        let mut headers: Vec<_> = headers.into_iter().collect();
        headers.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        self.headers.extend(
            headers
                .into_iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value)),
        );
        self
    }

    pub fn query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((key.into(), value.into()));
        self
    }

    pub fn queries(mut self, queries: Vec<(String, String)>) -> Self {
        self.query.extend(queries);
        self
    }

    pub fn json<T: Serialize>(mut self, body: &T) -> anyhow::Result<Self> {
        let value = serde_json::to_value(body).map_err(|_| ClientError::Encode)?;
        self.body = Some(RequestBody::Json(value));
        Ok(self)
    }

    pub fn form(mut self, form: HashMap<String, String>) -> Self {
        self.body = Some(RequestBody::Form(form));
        self
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.body = Some(RequestBody::Text(text.into()));
        self
    }

    pub fn bytes(mut self, bytes: Vec<u8>) -> Self {
        self.body = Some(RequestBody::Bytes(bytes));
        self
    }

    /// Send a multipart form. A consumed multipart body cannot be replayed on retry.
    pub fn multipart(mut self, form: reqwest::multipart::Form) -> Self {
        self.body = Some(RequestBody::Multipart(form));
        self
    }

    pub fn auth(mut self, auth: Auth) -> Self {
        self.auth = Some(auth);
        self
    }

    pub fn bearer_auth(self, token: impl Into<String>) -> Self {
        self.auth(Auth::bearer(token))
    }

    pub fn basic_auth(self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.auth(Auth::basic(username, password))
    }

    /// Override method-based retry eligibility. A retry still requires a replayable
    /// request and a retryable failure within the client's retry budget.
    ///
    /// Enable this for POST or PATCH only if the server safely deduplicates the
    /// operation (for example, by honoring an explicit idempotency key).
    pub fn retry(mut self, enabled: bool) -> Self {
        self.retry = Some(enabled);
        self
    }

    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = Some(Duration::from_secs(seconds));
        self
    }

    /// Override the client's decoded body limit for just this request.
    pub fn max_response_bytes(mut self, limit: usize) -> Self {
        self.max_response_bytes = Some(limit);
        self
    }

    pub async fn send(mut self) -> anyhow::Result<Response> {
        let client = self.client.take().ok_or(ClientError::ClientConfiguration)?;
        let result = self.execute(&client).await;
        if let Err(error) = &result {
            // Observers see sanitized errors. Their own errors cannot replace the failure.
            let _ = client.middlewares().on_error(error).await;
        }
        result
    }

    async fn execute(self, client: &HttpClient) -> anyhow::Result<Response> {
        let retry = self.retry;
        let limit = self.max_response_bytes.unwrap_or(client.max_response_bytes);
        let mut request = client
            .middlewares()
            .process_request(self.prepare(client)?)
            .await?
            .build()
            .map_err(|_| ClientError::Build)?;
        if client
            .client_identity_origin
            .as_ref()
            .is_some_and(|origin| origin.origin() != request.url().origin())
        {
            return Err(ClientError::ClientIdentityOrigin.into());
        }
        if client.fake.is_none()
            && !client.allow_remote_cleartext
            && crate::transport::is_remote_cleartext(request.url())
        {
            return Err(ClientError::RemoteCleartext.into());
        }
        let can_retry = retry.unwrap_or_else(|| {
            matches!(
                *request.method(),
                Method::GET | Method::HEAD | Method::PUT | Method::DELETE
            )
        });
        let policy = DefaultRetryPolicy::new(client.retry_config().clone());
        let mut retries = 0;

        loop {
            let replay = if can_retry && retries < client.retry_config().max_retries {
                request.try_clone()
            } else {
                None
            };

            let attempt = if let Some(transport) = &client.fake {
                for (name, value) in &transport.default_headers {
                    request
                        .headers_mut()
                        .entry(name)
                        .or_insert_with(|| value.clone());
                }
                Ok(transport.fake.dispatch(&request)?)
            } else {
                client.client.execute(request).await
            };
            let delay = match attempt {
                Ok(response) => {
                    match replay
                        .as_ref()
                        .and_then(|_| policy.response_delay(retries, &response))
                    {
                        Some(delay) => delay,
                        None => {
                            let response = client.middlewares().process_response(response).await?;
                            return Ok(Response::new(response, limit));
                        }
                    }
                }
                Err(error) => {
                    if replay.is_none() || !policy.should_retry(retries, &error) {
                        let attempts = u64::from(retries) + 1;
                        let error = if error.is_timeout() {
                            ClientError::Timeout { attempts }
                        } else {
                            ClientError::Transport { attempts }
                        };
                        return Err(error.into());
                    }
                    policy.delay(retries)
                }
            };

            request = replay.expect("only retry when the request can be replayed");
            retries += 1;
            tokio::time::sleep(delay).await;
        }
    }

    fn prepare(self, client: &HttpClient) -> anyhow::Result<reqwest::RequestBuilder> {
        let mut request = client.client.request(Method::from(self.method), &self.url);

        let mut headers = header::HeaderMap::new();
        for (name, value) in self.headers {
            let (name, value) = parse_header(&name, &value)?;
            headers.insert(name, value);
        }
        let content_type = match &self.body {
            Some(RequestBody::Text(_)) => Some("text/plain"),
            Some(RequestBody::Bytes(_)) => Some("application/octet-stream"),
            _ => None,
        };
        if let Some(content_type) = content_type {
            headers
                .entry(header::CONTENT_TYPE)
                .or_insert(header::HeaderValue::from_static(content_type));
        }
        request = request.headers(headers);

        if !self.query.is_empty() {
            request = request.query(&self.query);
        }

        if let Some(body) = self.body {
            request = match body {
                RequestBody::Json(json) => request.json(&json),
                RequestBody::Form(form) => request.form(&form),
                RequestBody::Text(text) => request.body(text),
                RequestBody::Bytes(bytes) => request.body(bytes),
                RequestBody::Multipart(form) => request.multipart(form),
            };
        }

        if let Some(auth) = self.auth {
            request = auth.apply(request)?;
        }
        if let Some(timeout) = self.timeout {
            request = request.timeout(timeout);
        }

        Ok(request)
    }
}

impl fmt::Debug for RequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestBuilder")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}
