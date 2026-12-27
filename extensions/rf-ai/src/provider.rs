//! Provider traits and the live Anthropic provider.

use async_trait::async_trait;

use crate::error::AiResult;
use crate::request::ChatRequest;
use crate::response::ChatResponse;

/// Incremental output for one provider turn.
pub enum ChatEvent {
    Text(String),
    Complete(ChatResponse),
    FinalText {
        delta: String,
        response: ChatResponse,
    },
}

pub type ChatStream = std::pin::Pin<Box<dyn futures::Stream<Item = AiResult<ChatEvent>> + Send>>;

/// Something that can answer a [`ChatRequest`].
#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Send a chat request and await the response.
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse>;

    /// Return a native turn stream if the provider implements one.
    async fn stream_chat(&self, _request: &ChatRequest) -> AiResult<Option<ChatStream>> {
        Ok(None)
    }
}

/// Something that can produce embeddings for text.
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Embed each input string into a vector of floats.
    async fn embed(&self, texts: &[String]) -> AiResult<Vec<Vec<f32>>>;
}

/// A [`ChatProvider`] that talks to the real Anthropic Messages API over HTTP.
///
/// This adapter issues HTTP requests to
/// `POST {base_url}/v1/messages` with the required headers.
pub struct AnthropicProvider {
    api_key: String,
    base_url: String,
    version: String,
    http: reqwest::Client,
}

impl AnthropicProvider {
    /// Construct a provider with the default base URL and API version.
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::try_new(api_key).expect("failed to initialize Anthropic HTTP client")
    }

    pub fn try_new(api_key: impl Into<String>) -> Result<Self, rf_tls::Error> {
        Ok(AnthropicProvider {
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_string(),
            version: "2023-06-01".to_string(),
            // Never forward the API key through a provider or proxy redirect.
            http: rf_tls::http_client_builder()?
                .no_proxy()
                .build()
                .map_err(rf_tls::Error::Http)?,
        })
    }

    /// Override the base URL (useful for proxies or testing).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
    fn endpoint(&self) -> reqwest::RequestBuilder {
        self.http
            .post(protected_url(&self.base_url, "/v1/messages"))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", &self.version)
    }
}

#[async_trait]
impl ChatProvider for AnthropicProvider {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        Ok(send(self.endpoint().json(request)).await?.json().await?)
    }

    async fn stream_chat(&self, request: &ChatRequest) -> AiResult<Option<ChatStream>> {
        let mut body = serde_json::to_value(request)?;
        body["stream"] = serde_json::Value::Bool(true);
        Ok(Some(
            stream::anthropic_chat(self.endpoint().json(&body)).await?,
        ))
    }
}

/// An invalid URL makes the request builder fail before sending credentials.
pub(crate) fn protected_url(base: &str, suffix: &str) -> String {
    let approved = reqwest::Url::parse(base).is_ok_and(|url| {
        rf_tls::allows_http_endpoint(&url)
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if approved {
        format!("{}{suffix}", base.trim_end_matches('/'))
    } else {
        String::new()
    }
}

mod fallback;
pub use fallback::Fallback;
mod gemini;
pub use gemini::GeminiProvider;
mod openai;
mod stream;
pub(crate) use openai::send;
pub use openai::OpenAiProvider;
pub use stream::{StreamingProvider, TextStream};

#[async_trait]
impl<P: ChatProvider + ?Sized> ChatProvider for std::sync::Arc<P> {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        (**self).chat(request).await
    }

    async fn stream_chat(&self, request: &ChatRequest) -> AiResult<Option<ChatStream>> {
        (**self).stream_chat(request).await
    }
}

#[async_trait]
impl<P: EmbeddingProvider + ?Sized> EmbeddingProvider for std::sync::Arc<P> {
    async fn embed(&self, texts: &[String]) -> AiResult<Vec<Vec<f32>>> {
        (**self).embed(texts).await
    }
}
