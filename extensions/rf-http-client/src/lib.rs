//! Foundry HTTP Client - Guzzle-style HTTP Client
//!
//! Provides a fluent request builder with:
//! - GET, POST, PUT, PATCH, DELETE methods
//! - JSON & Form data support
//! - Headers & Authentication (Basic, Bearer, Custom)
//! - Timeout & Retry logic
//! - Response parsing
//! - Certificate validation
//! - Middleware support
//!
//! # Example
//!
//! ```rust,no_run
//! use rf_http_client::HttpClient;
//!
//! # #[derive(serde::Deserialize)]
//! # struct User {
//! #     id: u64,
//! #     name: String,
//! # }
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let client = HttpClient::new();
//!
//!     let response = client
//!         .get("https://api.example.com/users")
//!         .header("Accept", "application/json")
//!         .bearer_auth("token123")
//!         .timeout(30)
//!         .send()
//!         .await?;
//!
//!     let users: Vec<User> = response.json().await?;
//!     Ok(())
//! }
//! ```

pub mod auth;
mod batch;
mod error;
mod facade;
mod headers;
pub mod middleware;
pub mod request;
pub mod response;
pub mod retry;
pub mod testing;
mod transport;

pub use auth::{Auth, AuthType};
pub use batch::send_batch;
pub use error::ClientError;
pub use facade::Http;
pub use middleware::{
    AfterResponseHook, HeaderMiddleware, LoggingMiddleware, Middleware, MiddlewareChain,
};
pub use request::{RequestBuilder, RequestMethod};
pub use reqwest::multipart;
pub use reqwest::{Method, StatusCode};
pub use response::Response;
pub use retry::{RetryConfig, RetryPolicy};
pub use transport::{HttpVersion, ProxyMode, TlsKeyExchange, TransportOptions};

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;

/// Maximum decoded body size for the buffering response helpers by default.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Main HTTP client
#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    anonymous_client: Option<Client>,
    middlewares: Arc<MiddlewareChain>,
    retry_config: RetryConfig,
    fake: Option<Arc<FakeTransport>>,
    max_response_bytes: usize,
    client_identity_origin: Option<reqwest::Url>,
    allow_remote_cleartext: bool,
}

struct FakeTransport {
    fake: testing::HttpFake,
    default_headers: HeaderMap,
}

impl HttpClient {
    pub fn new() -> Self {
        Self::builder().build().expect("initialize HTTP transport")
    }

    pub fn builder() -> HttpClientBuilder {
        HttpClientBuilder::new()
    }

    pub fn request(&self, method: Method, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Custom(method), url)
    }

    pub fn get(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Get, url)
    }

    pub fn post(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Post, url)
    }

    pub fn put(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Put, url)
    }

    pub fn patch(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Patch, url)
    }

    pub fn delete(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Delete, url)
    }

    pub fn head(&self, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(self.clone(), RequestMethod::Head, url)
    }

    /// Access the raw reqwest transport. Client certificates are only
    /// available through the framework request methods, which enforce the origin.
    /// By default, use those methods for loopback HTTP as well. This raw client
    /// requires HTTPS unless the transport explicitly permits remote cleartext.
    pub fn inner(&self) -> &Client {
        self.anonymous_client.as_ref().unwrap_or(&self.client)
    }

    pub fn retry_config(&self) -> &RetryConfig {
        &self.retry_config
    }

    pub fn middlewares(&self) -> &MiddlewareChain {
        &self.middlewares
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Builder for HTTP client
pub struct HttpClientBuilder {
    timeout: Option<Duration>,
    user_agent: Option<String>,
    default_headers: Vec<(String, String)>,
    middlewares: Vec<Box<dyn Middleware>>,
    retry_config: RetryConfig,
    verify_ssl: bool,
    transport_options: TransportOptions,
    fake: Option<testing::HttpFake>,
    max_response_bytes: usize,
}

impl HttpClientBuilder {
    pub fn new() -> Self {
        Self {
            timeout: None,
            user_agent: None,
            default_headers: Vec::new(),
            middlewares: Vec::new(),
            retry_config: RetryConfig::default(),
            verify_ssl: true,
            transport_options: TransportOptions::default(),
            fake: None,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = Some(Duration::from_secs(seconds));
        self
    }

    /// Limit the decoded bytes buffered by text, JSON and byte readers.
    /// A zero limit permits only empty bodies.
    pub fn max_response_bytes(mut self, limit: usize) -> Self {
        self.max_response_bytes = limit;
        self
    }

    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    pub fn default_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.push((key.into(), value.into()));
        self
    }

    pub fn middleware(mut self, middleware: Box<dyn Middleware>) -> Self {
        self.middlewares.push(middleware);
        self
    }

    pub fn retry_config(mut self, config: RetryConfig) -> Self {
        self.retry_config = config;
        self
    }

    /// Require certificate and hostname verification. A false setting fails at build time.
    pub fn verify_ssl(mut self, verify: bool) -> Self {
        self.verify_ssl = verify;
        self
    }

    /// Ignore environment and system proxies for this client.
    pub fn no_proxy(mut self) -> Self {
        self.transport_options.proxy = ProxyMode::Direct;
        self
    }

    /// Select reusable connection-level options for this client.
    pub fn with_options(mut self, options: TransportOptions) -> Self {
        self.transport_options = options;
        self
    }

    /// Dispatch this client to the specified in-process fake. Unmatched
    /// requests fail and this client's raw reqwest transport cannot connect.
    pub fn fake(mut self, fake: testing::HttpFake) -> Self {
        self.fake = Some(fake);
        self
    }

    pub fn build(self) -> anyhow::Result<HttpClient> {
        self.retry_config.validate()?;
        let client_identity_origin = self.transport_options.client_identity_origin();
        if !self.verify_ssl {
            return Err(ClientError::ClientConfiguration.into());
        }
        let mut headers = HeaderMap::new();

        if let Some(user_agent) = self.user_agent {
            let (name, value) = headers::parse_header(USER_AGENT.as_str(), &user_agent)?;
            headers.insert(name, value);
        }
        for (name, value) in self.default_headers {
            let (name, value) = headers::parse_header(&name, &value)?;
            headers.insert(name, value);
        }
        // Reqwest also defaults to */*, after request middleware has run.
        headers
            .entry(ACCEPT)
            .or_insert(HeaderValue::from_static("*/*"));
        let fake = self.fake.is_some();
        let roots = if fake {
            rf_tls::webpki_roots()
        } else {
            self.transport_options.load_roots()?
        };
        let build_transport = |present_identity, raw| {
            let mut builder = self.transport_options.apply(
                Client::builder().retry(reqwest::retry::never()),
                fake,
                present_identity,
                raw,
                &roots,
            )?;
            if let Some(timeout) = self.timeout {
                builder = builder.timeout(timeout);
            }
            if fake {
                let tls = rf_tls::client_config(TlsKeyExchange::default(), roots.clone())
                    .map_err(|_| ClientError::ClientConfiguration)?;
                builder = builder
                    .no_proxy()
                    .use_preconfigured_tls(tls)
                    .connector_layer(testing::NoNetwork);
            }
            builder
                .default_headers(headers.clone())
                .build()
                .map_err(|_| ClientError::ClientConfiguration)
        };
        let client = build_transport(true, false)?;
        let allow_remote_cleartext = self.transport_options.allow_remote_cleartext;
        let separate_raw_transport =
            self.fake.is_none() && !self.transport_options.https_only && !allow_remote_cleartext;
        let anonymous_client = if client_identity_origin.is_some() || separate_raw_transport {
            Some(build_transport(false, true)?)
        } else {
            None
        };
        let fake = self.fake.map(|fake| {
            Arc::new(FakeTransport {
                fake,
                default_headers: headers,
            })
        });

        let mut chain = MiddlewareChain::new();
        for middleware in self.middlewares {
            chain.add(middleware);
        }

        Ok(HttpClient {
            client,
            anonymous_client,
            middlewares: Arc::new(chain),
            retry_config: self.retry_config,
            fake,
            max_response_bytes: self.max_response_bytes,
            client_identity_origin,
            allow_remote_cleartext,
        })
    }
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}
