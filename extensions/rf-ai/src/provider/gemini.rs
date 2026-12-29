//! Native Gemini generate-content and embedding endpoints.

mod arguments;
use arguments::Calls;

use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    AiError, AiResult, ChatProvider, ChatRequest, ChatResponse, ContentBlock, EmbeddingProvider,
    Role, Source, ToolChoice, Usage,
};

use super::{
    send,
    stream::{self, Event},
    StreamingProvider, TextStream,
};

#[derive(Clone)]
pub struct GeminiProvider {
    key: String,
    base_url: String,
    embedding_model: String,
    client: reqwest::Client,
    stream_tool_arguments: bool,
    tool_state: Arc<Mutex<HashMap<String, ToolState>>>,
}

struct ToolState {
    id: Option<String>,
    name: String,
    turn: Arc<NativeToolTurn>,
    model: String,
    created: Instant,
}

struct NativeToolTurn {
    public: Vec<ContentBlock>,
    parts: Vec<Value>,
    bytes: usize,
}

const TOOL_STATE_TTL: Duration = Duration::from_secs(600);
const MAX_TOOL_STATE: usize = 512;
const MAX_NATIVE_TOOL_CACHE_BYTES: usize = 8 * 1024 * 1024;

impl GeminiProvider {
    pub fn new(key: impl Into<String>, embedding_model: impl Into<String>) -> Self {
        Self::try_new(key, embedding_model).expect("failed to initialize Gemini HTTP client")
    }

    pub fn try_new(
        key: impl Into<String>,
        embedding_model: impl Into<String>,
    ) -> Result<Self, rf_tls::Error> {
        Ok(Self {
            key: key.into(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
            embedding_model: embedding_model.into(),
            tool_state: Arc::default(),
            stream_tool_arguments: false,
            client: rf_tls::http_client_builder()?
                .no_proxy()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(rf_tls::Error::Http)?,
        })
    }

    /// Request incremental tool arguments on models supporting the Gemini
    /// GenerateContent argument-streaming option.
    pub fn with_streamed_tool_arguments(mut self, enabled: bool) -> Self {
        self.stream_tool_arguments = enabled;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self.tool_state = Arc::default();
        self
    }

    pub(crate) fn file_search_base(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn file_search_request(
        &self,
        method: reqwest::Method,
        url: &str,
    ) -> reqwest::RequestBuilder {
        self.client
            .request(method, url)
            .header("x-goog-api-key", &self.key)
    }

    pub(crate) fn endpoint(&self, model: &str, action: &str) -> AiResult<reqwest::RequestBuilder> {
        if model.is_empty()
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            || matches!(model, "." | "..")
        {
            return Err(AiError::Serialization("invalid Gemini model name".into()));
        }
        let endpoint = super::protected_url(&self.base_url, &format!("/models/{model}:{action}"));
        Ok(self
            .client
            .post(endpoint)
            .header("x-goog-api-key", &self.key))
    }
    fn tool_part(&self, block: &ContentBlock, model: &str) -> AiResult<Value> {
        let id = match block {
            ContentBlock::ToolUse { id, .. } => id,
            ContentBlock::ToolResult { tool_use_id, .. } => tool_use_id,
            _ => {
                return Err(AiError::Serialization(
                    "unsupported Gemini content block".into(),
                ))
            }
        };
        let states = self
            .tool_state
            .lock()
            .map_err(|_| AiError::Serialization("Gemini tool state unavailable".into()))?;
        let state = states
            .get(id)
            .filter(|state| state.created.elapsed() < TOOL_STATE_TTL && state.model == model)
            .ok_or_else(|| {
                AiError::Serialization(
                    "Gemini tool state expired or belongs to another model".into(),
                )
            })?;
        match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let result = if *is_error {
                    json!({"error":content})
                } else {
                    json!({"output":content})
                };
                let mut part = json!({"functionResponse":{"name":state.name,"response":result}});
                if let Some(id) = &state.id {
                    part["functionResponse"]["id"] = json!(id);
                }
                Ok(part)
            }
            _ => Err(AiError::Serialization(
                "Gemini tool context did not match".into(),
            )),
        }
    }

    fn replay_model_parts(
        &self,
        message: &crate::Message,
        model: &str,
    ) -> AiResult<Option<Vec<Value>>> {
        let Some(ContentBlock::ToolUse { id, .. }) = message
            .content
            .iter()
            .find(|block| matches!(block, ContentBlock::ToolUse { .. }))
        else {
            return Ok(None);
        };
        let states = self
            .tool_state
            .lock()
            .map_err(|_| AiError::Serialization("Gemini tool state unavailable".into()))?;
        let state = states
            .get(id)
            .filter(|state| {
                state.created.elapsed() < TOOL_STATE_TTL
                    && state.model == model
                    && state.turn.public == message.content
            })
            .ok_or_else(|| {
                AiError::Serialization("Gemini native tool turn expired or was modified".into())
            })?;
        Ok(Some(state.turn.parts.clone()))
    }

    fn response_blocks(&self, frame: &Value, model: &str) -> AiResult<Vec<ContentBlock>> {
        let candidate = candidate(frame)?;
        let mut blocks = Vec::new();
        let mut states = Vec::new();
        let mut native = Vec::new();
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["thought"] != true)
        {
            let continuity = part["thoughtSignature"].as_str();
            if continuity.is_some_and(|text| text.len() > 65_536) {
                return Err(AiError::Serialization(
                    "Gemini tool context exceeds its size limit".into(),
                ));
            }
            if let Some(call) = part.get("functionCall") {
                if call["willContinue"] == true || call.get("partialArgs").is_some() {
                    return Err(AiError::Serialization(
                        "Gemini tool arguments were not fully assembled".into(),
                    ));
                }
                let name = call["name"]
                    .as_str()
                    .filter(|name| !name.is_empty() && name.len() <= 128)
                    .ok_or_else(|| AiError::Serialization("Gemini tool missing a name".into()))?;
                let input = call.get("args").cloned().unwrap_or_else(|| json!({}));
                if !input.is_object() {
                    return Err(AiError::Serialization(
                        "Gemini tool arguments must be an object".into(),
                    ));
                }
                let id = uuid::Uuid::new_v4().simple().to_string();
                states.push((
                    id.clone(),
                    call["id"].as_str().map(str::to_owned),
                    name.to_owned(),
                ));
                let mut part = part.clone();
                part["functionCall"]["args"] = input.clone();
                native.push(part);
                blocks.push(ContentBlock::ToolUse {
                    id,
                    name: name.to_owned(),
                    input,
                });
            } else if let Some(text) = part["text"].as_str().filter(|_| part["thought"] != true) {
                blocks.push(ContentBlock::text(text));
                native.push(part.clone());
            }
        }
        if !states.is_empty() {
            let mut cache = self
                .tool_state
                .lock()
                .map_err(|_| AiError::Serialization("Gemini tool state unavailable".into()))?;
            cache.retain(|_, state| state.created.elapsed() < TOOL_STATE_TTL);
            if cache.len() + states.len() > MAX_TOOL_STATE {
                return Err(AiError::Serialization(
                    "Gemini tool state capacity exceeded".into(),
                ));
            }
            let bytes = serde_json::to_vec(&native)?.len().saturating_mul(2);
            let retained = cache.values().map(|state| state.turn.bytes).sum::<usize>();
            if bytes.saturating_mul(states.len()).saturating_add(retained)
                > MAX_NATIVE_TOOL_CACHE_BYTES
            {
                return Err(AiError::Serialization(
                    "Gemini tool state capacity exceeded".into(),
                ));
            }
            let turn = Arc::new(NativeToolTurn {
                public: blocks.clone(),
                parts: native,
                bytes,
            });
            cache.extend(states.into_iter().map(|(key, id, name)| {
                (
                    key,
                    ToolState {
                        id,
                        name,
                        turn: turn.clone(),
                        model: model.to_owned(),
                        created: Instant::now(),
                    },
                )
            }));
        }
        Ok(blocks)
    }
}

fn content(provider: &GeminiProvider, request: &ChatRequest) -> AiResult<Value> {
    let mut contents = Vec::new();
    for message in &request.messages {
        if message.role == Role::Assistant {
            if let Some(parts) = provider.replay_model_parts(message, &request.model)? {
                contents.push(json!({"role":"model","parts":parts}));
                continue;
            }
        }
        let mut parts = Vec::new();
        for block in &message.content {
            let part = match block {
                ContentBlock::Text { text } => json!({"text":text}),
                ContentBlock::Image {
                    source: Source::Base64 { media_type, data },
                }
                | ContentBlock::Document {
                    source: Source::Base64 { media_type, data },
                } => {
                    json!({"inlineData":{"mimeType":media_type,"data":data}})
                }
                ContentBlock::Document {
                    source: Source::Text { data, .. },
                } => json!({"text":data}),
                ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. } => {
                    provider.tool_part(block, &request.model)?
                }
                _ => {
                    return Err(AiError::Serialization(
                        "unsupported Gemini content block".into(),
                    ))
                }
            };
            parts.push(part);
        }
        contents.push(json!({
            "role": if message.role == Role::User { "user" } else { "model" }, "parts":parts
        }));
    }
    let mut body =
        json!({"contents":contents,"generationConfig":{"maxOutputTokens":request.max_tokens}});
    if let Some(system) = &request.system {
        body["systemInstruction"] = json!({"parts":[{"text":system}]});
    }
    if !request.tools.is_empty() {
        body["tools"] = json!([{"functionDeclarations":request.tools.iter().map(|tool| json!({
            "name":tool.name,"description":tool.description,"parametersJsonSchema":tool.input_schema
        })).collect::<Vec<_>>()}]);
    }
    if let Some(choice) = &request.tool_choice {
        let choice = match choice {
            ToolChoice::Auto | ToolChoice::AutoSingle => json!({"mode":"AUTO"}),
            ToolChoice::None => json!({"mode":"NONE"}),
            ToolChoice::Any => json!({"mode":"ANY"}),
            ToolChoice::Tool(name) => json!({"mode":"ANY","allowedFunctionNames":[name]}),
        };
        body["toolConfig"] = json!({"functionCallingConfig":choice});
    }
    Ok(body)
}

fn candidate(frame: &Value) -> AiResult<&Value> {
    let candidate = &frame["candidates"][0];
    if frame.get("error").is_some()
        || frame["promptFeedback"].get("blockReason").is_some()
        || matches!(
            candidate["finishReason"].as_str(),
            Some("SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT")
        )
    {
        return Err(AiError::Serialization(
            "Gemini rejected content or returned a stream error".into(),
        ));
    }
    Ok(candidate)
}

fn delta(frame: &Value) -> AiResult<String> {
    let candidate = candidate(frame)?;
    Ok(candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["thought"] != true)
        .filter_map(|part| part["text"].as_str())
        .collect())
}

#[async_trait]
impl ChatProvider for GeminiProvider {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        let value: Value = send(
            self.endpoint(&request.model, "generateContent")?
                .json(&content(self, request)?),
        )
        .await?
        .json()
        .await?;
        self.finish_response(&value, &request.model)
    }

    async fn stream_chat(&self, request: &ChatRequest) -> AiResult<Option<super::ChatStream>> {
        use futures::TryStreamExt;

        let mut body = content(self, request)?;
        if self.stream_tool_arguments && !request.tools.is_empty() {
            body["toolConfig"]["functionCallingConfig"]["streamFunctionCallArguments"] =
                json!(true);
        }
        let builder = self
            .endpoint(&request.model, "streamGenerateContent")?
            .query(&[("alt", "sse")])
            .json(&body);
        let frames = stream::sse(builder, |data| {
            let frame: Value = serde_json::from_str(data)?;
            let candidate = candidate(&frame)?;
            Ok(if candidate["finishReason"].is_string() {
                Event::FinalText(data.to_owned())
            } else {
                Event::Text(data.to_owned())
            })
        })
        .await?;
        let state = (
            frames,
            self.clone(),
            request.model.clone(),
            json!({}),
            Calls::default(),
            0usize,
        );
        Ok(Some(Box::pin(futures::stream::try_unfold(
            Some(state),
            |state| async move {
                let Some((mut frames, provider, model, mut envelope, mut calls, mut bytes)) = state
                else {
                    return Ok(None);
                };
                while let Some(raw) = frames.try_next().await? {
                    bytes = bytes.saturating_add(raw.len());
                    if bytes > 8 * 1024 * 1024 {
                        return Err(AiError::Serialization(
                            "Gemini streamed turn exceeded its size limit".into(),
                        ));
                    }
                    let frame: Value = serde_json::from_str(&raw)?;
                    let candidate = candidate(&frame)?;
                    let text = delta(&frame)?;
                    for key in ["responseId", "modelVersion", "usageMetadata"] {
                        if let Some(value) = frame.get(key) {
                            envelope[key] = value.clone();
                        }
                    }
                    if let Some(chunk) = candidate["content"]["parts"].as_array() {
                        for part in chunk {
                            calls.feed(part)?;
                        }
                    }
                    if candidate["finishReason"].is_string() {
                        let parts = calls.finish()?;
                        if candidate["finishReason"] != "STOP"
                            && parts.iter().any(|part| part.get("functionCall").is_some())
                        {
                            return Err(AiError::Serialization(
                                "Gemini ended before completing the tool turn".into(),
                            ));
                        }
                        envelope["candidates"] = json!([{
                            "finishReason": candidate["finishReason"],
                            "content": {"parts":parts}
                        }]);
                        let complete = provider.finish_response(&envelope, &model)?;
                        if text.is_empty() {
                            return Ok(Some((super::ChatEvent::Complete(complete), None)));
                        }
                        // Flush final text as an incremental event before the completed turn.
                        return Ok(Some((
                            super::ChatEvent::FinalText {
                                delta: text,
                                response: complete,
                            },
                            None,
                        )));
                    }
                    if !text.is_empty() {
                        return Ok(Some((
                            super::ChatEvent::Text(text),
                            Some((frames, provider, model, envelope, calls, bytes)),
                        )));
                    }
                }
                Err(AiError::Http(
                    "Gemini stream ended without a terminal candidate".into(),
                ))
            },
        ))))
    }
}

impl GeminiProvider {
    fn finish_response(&self, value: &Value, model: &str) -> AiResult<ChatResponse> {
        let blocks = self.response_blocks(value, model)?;
        if blocks.is_empty() {
            return Err(AiError::Serialization(
                "Gemini returned no usable content".into(),
            ));
        }
        let tool_turn = blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
        let token_count = |key: &str| {
            value["usageMetadata"][key]
                .as_u64()
                .map(|count| count.min(u64::from(u32::MAX)) as u32)
                .unwrap_or_default()
        };
        Ok(ChatResponse {
            id: value["responseId"].as_str().unwrap_or_default().to_owned(),
            model: value["modelVersion"].as_str().unwrap_or(model).to_owned(),
            role: Role::Assistant,
            stop_reason: Some(if tool_turn {
                "tool_use".into()
            } else if value["candidates"][0]["finishReason"] == "MAX_TOKENS" {
                "max_tokens".into()
            } else {
                "end_turn".into()
            }),
            content: blocks,
            usage: Usage {
                input_tokens: token_count("promptTokenCount"),
                output_tokens: token_count("candidatesTokenCount"),
            },
        })
    }
}

#[async_trait]
impl StreamingProvider for GeminiProvider {
    async fn stream_text(&self, request: &ChatRequest) -> AiResult<TextStream> {
        stream::require_plain(request)?;
        let request_builder = self
            .endpoint(&request.model, "streamGenerateContent")?
            .query(&[("alt", "sse")])
            .json(&content(self, request)?);
        stream::sse(request_builder, |data| {
            let frame = serde_json::from_str::<Value>(data)?;
            let text = delta(&frame)?;
            let finished = frame["candidates"][0]["finishReason"].is_string();
            Ok(match (text.is_empty(), finished) {
                (true, true) => Event::End,
                (false, true) => Event::FinalText(text),
                (true, false) => Event::Ignore,
                (false, false) => Event::Text(text),
            })
        })
        .await
    }
}

#[async_trait]
impl EmbeddingProvider for GeminiProvider {
    async fn embed(&self, texts: &[String]) -> AiResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let model = format!("models/{}", self.embedding_model);
        let requests: Vec<_> = texts
            .iter()
            .map(|text| {
                json!({
                    "model":model,"content":{"parts":[{"text":text}]}
                })
            })
            .collect();
        let body: Value = send(
            self.endpoint(&self.embedding_model, "batchEmbedContents")?
                .json(&json!({"requests":requests})),
        )
        .await?
        .json()
        .await?;
        let rows = body["embeddings"]
            .as_array()
            .filter(|rows| rows.len() == texts.len())
            .ok_or_else(|| AiError::Serialization("incorrect Gemini embedding count".into()))?;
        let mut dimensions = None;
        rows.iter()
            .map(|row| {
                let vector: Vec<f32> = serde_json::from_value(row["values"].clone())?;
                if vector.is_empty()
                    || vector.len() != *dimensions.get_or_insert(vector.len())
                    || vector.iter().any(|value| !value.is_finite())
                {
                    return Err(AiError::Serialization("invalid Gemini embedding".into()));
                }
                Ok(vector)
            })
            .collect()
    }
}
