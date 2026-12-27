//! Explicit fallback across configured providers and models.

use async_trait::async_trait;
use std::sync::Arc;

use super::{ChatProvider, ChatStream, StreamingProvider, TextStream};
use crate::{AiError, AiResult, ChatRequest, ChatResponse, ContentBlock};

struct Target<P: ?Sized> {
    provider: Arc<P>,
    model: String,
}

/// Try the given provider first with the requested model. Additional targets
/// require explicit models and receive the same prompt only after a transient
/// failure. Configure only providers approved to process the prompt contents.
pub struct Fallback<P: ?Sized> {
    primary: Arc<P>,
    next: Vec<Target<P>>,
}

impl<P: ?Sized> Fallback<P> {
    pub fn new(primary: Arc<P>) -> Self {
        Self {
            primary,
            next: Vec::new(),
        }
    }

    pub fn then(mut self, provider: Arc<P>, model: impl Into<String>) -> Self {
        self.next.push(Target {
            provider,
            model: model.into(),
        });
        self
    }
}

fn retryable(error: &AiError) -> bool {
    matches!(
        error,
        AiError::Http(_)
            | AiError::Api {
                status: 408 | 429 | 500..=599,
                ..
            }
    )
}

fn has_model_tool_state(request: &ChatRequest) -> bool {
    request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| {
            matches!(
                block,
                ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
            )
        })
}

#[async_trait]
impl<P: ChatProvider + ?Sized> ChatProvider for Fallback<P> {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        let mut response = self.primary.chat(request).await;
        if !request.tools.is_empty()
            || request.tool_choice.is_some()
            || has_model_tool_state(request)
        {
            return response;
        }
        let mut alternate = request.clone();
        for target in &self.next {
            if !response.as_ref().is_err_and(retryable) {
                break;
            }
            alternate.model.clone_from(&target.model);
            response = target.provider.chat(&alternate).await;
        }
        response
    }
    async fn stream_chat(&self, request: &ChatRequest) -> AiResult<Option<ChatStream>> {
        let mut response = self.primary.stream_chat(request).await;
        if !request.tools.is_empty()
            || request.tool_choice.is_some()
            || has_model_tool_state(request)
        {
            return response;
        }
        let mut alternate = request.clone();
        for target in &self.next {
            if !response.as_ref().is_err_and(retryable) {
                break;
            }
            alternate.model.clone_from(&target.model);
            response = match target.provider.stream_chat(&alternate).await {
                Ok(None) => target.provider.chat(&alternate).await.map(|response| {
                    let text = response.text();
                    let events = (!text.is_empty())
                        .then_some(Ok(super::ChatEvent::Text(text)))
                        .into_iter()
                        .chain(std::iter::once(Ok(super::ChatEvent::Complete(response))));
                    Some(Box::pin(futures::stream::iter(events)) as ChatStream)
                }),
                outcome => outcome,
            };
        }
        response
    }
}

#[async_trait]
impl<P: StreamingProvider + ?Sized> StreamingProvider for Fallback<P> {
    async fn stream_text(&self, request: &ChatRequest) -> AiResult<TextStream> {
        let mut response = self.primary.stream_text(request).await;
        let mut alternate = request.clone();
        for target in &self.next {
            if !response.as_ref().is_err_and(retryable) {
                break;
            }
            alternate.model.clone_from(&target.model);
            response = target.provider.stream_text(&alternate).await;
        }
        // A stream which has been opened belongs to its original provider.
        response
    }
}
