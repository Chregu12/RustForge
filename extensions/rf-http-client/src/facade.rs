use crate::{
    testing::HttpFake, ClientError, HttpClient, HttpClientBuilder, RequestBuilder, RequestMethod,
};
use std::{future::Future, sync::OnceLock};

static POOL: OnceLock<HttpClient> = OnceLock::new();

tokio::task_local! {
    // A failed fake must never fall back to a real network request.
    static CURRENT: Option<HttpClient>;
}

/// Shared HTTP client with optional task-local overrides.
///
/// A request captures the selected client when the builder is created.
/// Build the request inside `with_client` or `with_fake`. Spawned tasks
/// need an explicitly passed client or a builder created in the parent.
///
/// ```rust
/// use rf_http_client::{Http, Method, StatusCode, testing::FakeResponse};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> anyhow::Result<()> {
/// Http::with_fake(|fake| async move {
///     fake.respond(Method::GET, "https://example.test/items",
///         FakeResponse::new(StatusCode::OK, "ready"));
///     let response = Http::get("https://example.test/items").send().await?;
///     assert_eq!(response.text().await?, "ready");
///     fake.assert_sent_count(1);
///     Ok::<_, anyhow::Error>(())
/// }).await?;
/// # Ok(())
/// # }
/// ```
pub struct Http;

impl Http {
    /// Configure a separate client for use with `with_client`.
    pub fn builder() -> HttpClientBuilder {
        HttpClient::builder()
    }

    /// Get a handle to the active connection pool.
    pub fn client() -> Result<HttpClient, ClientError> {
        if let Ok(local) = CURRENT.try_with(Clone::clone) {
            return local.ok_or(ClientError::ClientConfiguration);
        }
        if let Some(client) = POOL.get() {
            return Ok(client.clone());
        }
        let client = HttpClient::builder()
            .timeout(30)
            .build()
            .map_err(|_| ClientError::ClientConfiguration)?;
        Ok(POOL.get_or_init(|| client).clone())
    }

    /// Use a configured client while polling a future. Nested overrides
    /// restore the previous client even if the future is cancelled.
    pub async fn with_client<F: Future>(client: HttpClient, future: F) -> F::Output {
        CURRENT.scope(Some(client), future).await
    }

    /// Capture requests and prevent unmatched network calls in this scope.
    pub async fn with_fake<F: Future>(run: impl FnOnce(HttpFake) -> F) -> F::Output {
        let fake = HttpFake::new();
        let client = HttpClient::builder().fake(fake.clone()).build().ok();
        CURRENT.scope(client, async move { run(fake).await }).await
    }

    fn request_with_method(method: RequestMethod, url: impl Into<String>) -> RequestBuilder {
        RequestBuilder::new(Self::client().ok(), method, url)
    }

    pub fn request(method: crate::Method, url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Custom(method), url)
    }

    pub fn get(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Get, url)
    }

    pub fn post(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Post, url)
    }

    pub fn put(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Put, url)
    }

    pub fn patch(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Patch, url)
    }

    pub fn delete(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Delete, url)
    }

    pub fn head(url: impl Into<String>) -> RequestBuilder {
        Self::request_with_method(RequestMethod::Head, url)
    }
}
