//! Incremental text streaming for provider-native SSE responses.

use async_trait::async_trait;
use futures::{stream, Stream};
use serde_json::Value;
use std::pin::Pin;

use super::{send, AnthropicProvider, OpenAiProvider};
use crate::{AiError, AiResult, ChatRequest};

pub type TextStream = Pin<Box<dyn Stream<Item = AiResult<String>> + Send>>;

#[async_trait]
pub trait StreamingProvider: Send + Sync {
    /// Stream plain text. Use the agent interface for tool calls.
    async fn stream_text(&self, request: &ChatRequest) -> AiResult<TextStream>;
}

pub(super) fn require_plain(request: &ChatRequest) -> AiResult<()> {
    if !request.tools.is_empty() || request.tool_choice.is_some() {
        return Err(AiError::Serialization(
            "text streams cannot execute tools".into(),
        ));
    }
    Ok(())
}

#[async_trait]
impl StreamingProvider for OpenAiProvider {
    async fn stream_text(&self, request: &ChatRequest) -> AiResult<TextStream> {
        require_plain(request)?;
        let body = serde_json::json!({
            "model":request.model,
            "messages":super::openai::messages(request)?,
            "max_completion_tokens":request.max_tokens,
            "stream":true
        });
        sse(self.endpoint("/chat/completions").json(&body), openai).await
    }
}

#[async_trait]
impl StreamingProvider for AnthropicProvider {
    async fn stream_text(&self, request: &ChatRequest) -> AiResult<TextStream> {
        require_plain(request)?;
        let mut body = serde_json::to_value(request)?;
        body["stream"] = Value::Bool(true);
        sse(self.endpoint().json(&body), anthropic).await
    }
}

pub(super) enum Event {
    Ignore,
    Text(String),
    FinalText(String),
    End,
}

fn openai(data: &str) -> AiResult<Event> {
    if data == "[DONE]" {
        return Ok(Event::End);
    }
    let frame: Value = serde_json::from_str(data)?;
    if frame.get("error").is_some() || frame["choices"][0]["delta"].get("tool_calls").is_some() {
        return Err(AiError::Serialization(
            "OpenAI returned a stream error or unexpected tool call".into(),
        ));
    }
    Ok(frame["choices"][0]["delta"]["content"]
        .as_str()
        .map_or(Event::Ignore, |text| Event::Text(text.to_owned())))
}

fn anthropic(data: &str) -> AiResult<Event> {
    let frame: Value = serde_json::from_str(data)?;
    match frame["type"].as_str() {
        Some("message_stop") => Ok(Event::End),
        Some("error") => Err(AiError::Serialization(
            "Anthropic reported a stream error".into(),
        )),
        Some("content_block_start") if frame["content_block"]["type"] == "tool_use" => Err(
            AiError::Serialization("unexpected tool call in Anthropic text stream".into()),
        ),
        Some("content_block_delta") => Ok(frame["delta"]["text"]
            .as_str()
            .map_or(Event::Ignore, |text| Event::Text(text.to_owned()))),
        _ => Ok(Event::Ignore),
    }
}

const MAX_EVENT_BYTES: usize = 1_048_576;

pub(super) async fn sse(
    request: reqwest::RequestBuilder,
    parse: fn(&str) -> AiResult<Event>,
) -> AiResult<TextStream> {
    let response = send(request.header("accept", "text/event-stream")).await?;
    if response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| value.split(';').next() != Some("text/event-stream"))
    {
        return Err(AiError::Serialization(
            "provider did not return an SSE response".into(),
        ));
    }
    Ok(Box::pin(stream::try_unfold(
        (Some(response), Vec::<u8>::new()),
        move |(mut response, mut buffer)| async move {
            let Some(mut response) = response.take() else {
                return Ok(None);
            };
            loop {
                let delimiter = buffer
                    .windows(2)
                    .position(|part| part == b"\n\n")
                    .map(|i| (i, 2))
                    .into_iter()
                    .chain(
                        buffer
                            .windows(4)
                            .position(|part| part == b"\r\n\r\n")
                            .map(|i| (i, 4)),
                    )
                    .min();
                if let Some((end, length)) = delimiter {
                    if end > MAX_EVENT_BYTES {
                        return Err(AiError::Serialization(
                            "provider SSE event exceeded size limit".into(),
                        ));
                    }
                    let event = std::str::from_utf8(&buffer[..end]).map_err(|_| {
                        AiError::Serialization("provider SSE data was not UTF-8".into())
                    })?;
                    let data = event
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .map(|value| value.strip_prefix(' ').unwrap_or(value))
                        .collect::<Vec<_>>()
                        .join("\n");
                    buffer.drain(..end + length);
                    if data.is_empty() {
                        continue;
                    }
                    match parse(&data)? {
                        Event::Ignore => continue,
                        Event::Text(delta) => return Ok(Some((delta, (Some(response), buffer)))),
                        Event::FinalText(delta) => return Ok(Some((delta, (None, Vec::new())))),
                        Event::End => return Ok(None),
                    }
                } else {
                    if buffer.len() > MAX_EVENT_BYTES {
                        return Err(AiError::Serialization(
                            "provider SSE event exceeded size limit".into(),
                        ));
                    }
                    let chunk = response.chunk().await?.ok_or_else(|| {
                        AiError::Http("provider stream ended without a terminal frame".into())
                    })?;
                    buffer.extend_from_slice(&chunk);
                }
            }
        },
    )))
}

pub(super) async fn anthropic_chat(
    request: reqwest::RequestBuilder,
) -> AiResult<super::ChatStream> {
    use crate::{ChatResponse, ContentBlock, Role};
    use futures::TryStreamExt;

    struct Block {
        content: ContentBlock,
        arguments: String,
        closed: bool,
    }

    let frames = sse(request, |data| {
        let frame: Value = serde_json::from_str(data)?;
        Ok(if frame["type"] == "message_stop" {
            Event::End
        } else {
            Event::Text(data.to_owned())
        })
    })
    .await?;
    let blocks = std::collections::BTreeMap::<u64, Block>::new();
    Ok(Box::pin(stream::try_unfold(
        Some((frames, None::<ChatResponse>, blocks)),
        |state| async move {
            let Some((mut frames, mut message, mut blocks)) = state else {
                return Ok(None);
            };
            let invalid = || AiError::Serialization("invalid Anthropic streamed turn".into());
            while let Some(data) = frames.try_next().await? {
                let frame: Value = serde_json::from_str(&data)?;
                let index = || {
                    frame["index"]
                        .as_u64()
                        .filter(|index| *index < 64)
                        .ok_or_else(invalid)
                };
                match frame["type"].as_str() {
                    Some("error") => {
                        return Err(AiError::Serialization(
                            "Anthropic reported a stream error".into(),
                        ))
                    }
                    Some("message_start") => {
                        if message.is_some() {
                            return Err(invalid());
                        }
                        let response: ChatResponse =
                            serde_json::from_value(frame["message"].clone())?;
                        if response.role != Role::Assistant || !response.content.is_empty() {
                            return Err(invalid());
                        }
                        message = Some(response);
                    }
                    Some("message_delta") => {
                        let message = message.as_mut().ok_or_else(invalid)?;
                        if let Some(reason) = frame["delta"]["stop_reason"].as_str() {
                            message.stop_reason = Some(reason.to_owned());
                        }
                        if let Some(tokens) = frame["usage"]["output_tokens"].as_u64() {
                            message.usage.output_tokens = tokens.min(u64::from(u32::MAX)) as u32;
                        }
                    }
                    Some("content_block_start") => {
                        let index = index()?;
                        let content: ContentBlock =
                            serde_json::from_value(frame["content_block"].clone())?;
                        let delta = match &content {
                            ContentBlock::Text { text } if !text.is_empty() => Some(text.clone()),
                            ContentBlock::Text { .. } | ContentBlock::ToolUse { .. } => None,
                            _ => return Err(invalid()),
                        };
                        if blocks
                            .insert(
                                index,
                                Block {
                                    content,
                                    arguments: String::new(),
                                    closed: false,
                                },
                            )
                            .is_some()
                        {
                            return Err(invalid());
                        }
                        if let Some(delta) = delta {
                            return Ok(Some((
                                super::ChatEvent::Text(delta),
                                Some((frames, message, blocks)),
                            )));
                        }
                    }
                    Some("content_block_delta") => {
                        let block = blocks
                            .get_mut(&index()?)
                            .filter(|block| !block.closed)
                            .ok_or_else(invalid)?;
                        let delta = &frame["delta"];
                        match (&mut block.content, delta["type"].as_str()) {
                            (ContentBlock::Text { text }, Some("text_delta")) => {
                                let part = delta["text"].as_str().ok_or_else(invalid)?;
                                if part.len() > 1_048_576usize.saturating_sub(text.len()) {
                                    return Err(invalid());
                                }
                                text.push_str(part);
                                if !part.is_empty() {
                                    return Ok(Some((
                                        super::ChatEvent::Text(part.to_owned()),
                                        Some((frames, message, blocks)),
                                    )));
                                }
                            }
                            (ContentBlock::ToolUse { .. }, Some("input_json_delta")) => {
                                let part = delta["partial_json"].as_str().ok_or_else(invalid)?;
                                if part.len() > 1_048_576usize.saturating_sub(block.arguments.len())
                                {
                                    return Err(invalid());
                                }
                                block.arguments.push_str(part);
                            }
                            _ => return Err(invalid()),
                        }
                    }
                    Some("content_block_stop") => {
                        let block = blocks
                            .get_mut(&index()?)
                            .filter(|block| !block.closed)
                            .ok_or_else(invalid)?;
                        if let ContentBlock::ToolUse { input, .. } = &mut block.content {
                            if !block.arguments.is_empty() {
                                *input = serde_json::from_str(&block.arguments)?;
                            }
                            if !input.is_object() {
                                return Err(invalid());
                            }
                        }
                        block.closed = true;
                    }
                    _ => (),
                }
            }
            let mut message = message.ok_or_else(invalid)?;
            if message.stop_reason.is_none() || blocks.values().any(|block| !block.closed) {
                return Err(invalid());
            }
            message.content = blocks.into_values().map(|block| block.content).collect();
            if message.stopped_for_tools() == message.tool_uses().is_empty() {
                return Err(invalid());
            }
            Ok(Some((super::ChatEvent::Complete(message), None)))
        },
    )))
}
