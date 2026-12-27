//! OpenAI and compatible HTTP APIs.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::{AiError, AiResult};
use crate::message::{ContentBlock, Message, Role, Source};
use crate::request::ChatRequest;
use crate::response::{ChatResponse, Usage};
use crate::tool::ToolChoice;

use super::{ChatProvider, EmbeddingProvider};

/// An OpenAI provider for chat, embeddings and supported media operations.
/// Choose a model explicitly for each capability. A custom base URL includes
/// the API prefix (for example, `http://localhost:8080/v1`).
#[derive(Clone)]
pub struct OpenAiProvider {
    api_key: String,
    azure_api_key: bool,
    base_url: String,
    http: reqwest::Client,
    embedding_model: String,
    embedding_dimensions: Option<u32>,
}

impl OpenAiProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::try_new(api_key).expect("failed to initialize OpenAI HTTP client")
    }

    pub fn try_new(api_key: impl Into<String>) -> Result<Self, rf_tls::Error> {
        Ok(Self {
            api_key: api_key.into(),
            azure_api_key: false,
            base_url: "https://api.openai.com/v1".into(),
            http: rf_tls::http_client_builder()?
                .no_proxy()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(rf_tls::Error::Http)?,
            embedding_model: "text-embedding-3-small".into(),
            embedding_dimensions: None,
        })
    }

    /// An empty API key omits the Authorization header for local providers.
    pub fn with_base_url(mut self, prefix: impl Into<String>) -> Self {
        self.base_url = prefix.into();
        self
    }

    /// Use the Azure OpenAI v1 API and its API-key authentication.
    /// Pass a trusted Azure resource origin or an explicit loopback fixture.
    pub fn with_azure_endpoint(mut self, origin: impl Into<String>) -> Self {
        self.base_url = format!("{}/openai/v1", origin.into().trim_end_matches('/'));
        self.azure_api_key = true;
        self
    }

    pub fn with_embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = model.into();
        self
    }

    pub fn with_embedding_dimensions(mut self, dimensions: u32) -> Self {
        self.embedding_dimensions = Some(dimensions);
        self
    }

    pub(crate) fn endpoint(&self, path: &str) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, path)
    }

    pub(crate) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self
            .http
            .request(method, super::protected_url(&self.base_url, path));
        if self.azure_api_key {
            request.header("api-key", &self.api_key)
        } else if self.api_key.is_empty() {
            request
        } else {
            request.bearer_auth(&self.api_key)
        }
    }
}

pub(crate) async fn send(request: reqwest::RequestBuilder) -> AiResult<reqwest::Response> {
    let mut response = request.send().await?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        let Some(chunk) = response.chunk().await.unwrap_or_default() else {
            break;
        };
        let count = (4096 - bytes.len()).min(chunk.len());
        bytes.extend_from_slice(&chunk[..count]);
    }
    Err(AiError::Api {
        status: status.as_u16(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

fn invalid(message: impl Into<String>) -> AiError {
    AiError::Serialization(message.into())
}

pub(super) fn messages(request: &ChatRequest) -> AiResult<Vec<Value>> {
    let mut messages = Vec::new();
    if let Some(system) = &request.system {
        messages.push(json!({"role":"system","content":system}));
    }
    for message in &request.messages {
        encode_message(message, &mut messages)?;
    }
    Ok(messages)
}

fn encode_message(message: &Message, messages: &mut Vec<Value>) -> AiResult<()> {
    let mut content = Vec::new();
    let mut tool_calls = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text } => {
                content.push(json!({"type":"text","text":text}));
            }
            ContentBlock::Image {
                source: Source::Base64 { media_type, data },
            } if message.role == Role::User => {
                content.push(json!({
                    "type":"image_url",
                    "image_url":{"url":format!("data:{media_type};base64,{data}")}
                }));
            }
            ContentBlock::Document {
                source: Source::Text { data, .. },
            } => {
                content.push(json!({"type":"text","text":data}));
            }
            ContentBlock::Document {
                source: Source::Base64 { media_type, data },
            } if message.role == Role::User && media_type == "application/pdf" => {
                content.push(json!({
                    "type":"file",
                    "file":{"filename":"attachment.pdf",
                            "file_data":format!("data:{media_type};base64,{data}")}
                }));
            }
            ContentBlock::ToolUse { id, name, input } if message.role == Role::Assistant => {
                tool_calls.push(json!({
                    "id":id,"type":"function","function":{"name":name,"arguments":input.to_string()}
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content: output,
                is_error,
            } if message.role == Role::User => {
                if !content.is_empty() {
                    messages.push(json!({"role":"user","content":std::mem::take(&mut content)}));
                }
                let output = if *is_error {
                    format!("Tool error: {output}")
                } else {
                    output.clone()
                };
                messages.push(json!({"role":"tool","tool_call_id":tool_use_id,"content":output}));
            }
            _ => return Err(invalid("unsupported OpenAI message block for this role")),
        }
    }
    match message.role {
        Role::User if !content.is_empty() => {
            messages.push(json!({"role":"user","content":content}))
        }
        Role::Assistant => {
            // Assistant input allows text parts and tool calls; tool-only turns omit content.
            let mut assistant = json!({"role":"assistant"});
            if !content.is_empty() {
                assistant["content"] = json!(content);
            }
            if !tool_calls.is_empty() {
                assistant["tool_calls"] = json!(tool_calls);
            }
            messages.push(assistant);
        }
        _ => {}
    }
    Ok(())
}

#[derive(Deserialize)]
struct Completion {
    id: String,
    model: String,
    choices: Vec<Choice>,
    usage: Option<CompletionUsage>,
}

#[derive(Deserialize)]
struct Choice {
    finish_reason: Option<String>,
    message: Assistant,
}

#[derive(Deserialize)]
struct Assistant {
    content: Option<String>,
    refusal: Option<String>,
    #[serde(default)]
    tool_calls: Vec<Invocation>,
}

#[derive(Deserialize)]
struct Invocation {
    id: String,
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    arguments: String,
}

#[derive(Deserialize)]
struct CompletionUsage {
    prompt_tokens: u32,
    completion_tokens: u32,
}

fn append_delta(output: &mut String, value: &Value, limit: usize) -> AiResult<()> {
    if let Some(fragment) = value.as_str() {
        if fragment.len() > limit.saturating_sub(output.len()) {
            return Err(invalid("streamed chat content exceeded its size limit"));
        }
        output.push_str(fragment);
    }
    Ok(())
}

fn chat_body(request: &ChatRequest) -> AiResult<Value> {
    let mut body = json!({
        "model":request.model,
        "messages":messages(request)?,
        "max_completion_tokens":request.max_tokens
    });
    if !request.tools.is_empty() {
        body["tools"] = json!(request
            .tools
            .iter()
            .map(|tool| json!({
                "type":"function",
                "function":{
                    "name":tool.name,
                    "description":tool.description,
                    "parameters":tool.input_schema
                }
            }))
            .collect::<Vec<_>>());
    }
    if let Some(choice) = &request.tool_choice {
        body["tool_choice"] = match choice {
            ToolChoice::Auto | ToolChoice::AutoSingle => json!("auto"),
            ToolChoice::None => json!("none"),
            ToolChoice::Any => json!("required"),
            ToolChoice::Tool(name) => json!({"type":"function","function":{"name":name}}),
        };
        if matches!(choice, ToolChoice::AutoSingle) {
            body["parallel_tool_calls"] = json!(false);
        }
    }
    Ok(body)
}

#[async_trait]
impl ChatProvider for OpenAiProvider {
    async fn stream_chat(&self, request: &ChatRequest) -> AiResult<Option<super::ChatStream>> {
        use futures::TryStreamExt;

        let mut body = chat_body(request)?;
        body["stream"] = json!(true);
        body["stream_options"] = json!({"include_usage": true});
        let frames = super::stream::sse(self.endpoint("/chat/completions").json(&body), |data| {
            Ok(if data == "[DONE]" {
                super::stream::Event::End
            } else {
                super::stream::Event::Text(data.to_owned())
            })
        })
        .await?;
        struct Turn {
            response: ChatResponse,
            text: String,
            calls: std::collections::BTreeMap<u64, (String, String, String)>,
        }
        let turn = Turn {
            response: ChatResponse {
                id: String::new(),
                model: request.model.clone(),
                role: Role::Assistant,
                stop_reason: None,
                content: Vec::new(),
                usage: Usage::default(),
            },
            text: String::new(),
            calls: Default::default(),
        };
        Ok(Some(Box::pin(futures::stream::try_unfold(
            Some((frames, turn)),
            |state| async move {
                let Some((mut frames, mut turn)) = state else {
                    return Ok(None);
                };
                while let Some(raw) = frames.try_next().await? {
                    let frame: Value = serde_json::from_str(&raw)?;
                    if frame.get("error").is_some()
                        || frame["choices"][0]["delta"]["refusal"].is_string()
                    {
                        return Err(invalid(
                            "OpenAI returned an error or refusal in the chat stream",
                        ));
                    }
                    if let Some(id) = frame["id"].as_str() {
                        turn.response.id = id.to_owned();
                    }
                    if let Some(model) = frame["model"].as_str() {
                        turn.response.model = model.to_owned();
                    }
                    if let Some(reason) = frame["choices"][0]["finish_reason"].as_str() {
                        turn.response.stop_reason = Some(
                            if reason == "tool_calls" {
                                "tool_use"
                            } else {
                                reason
                            }
                            .to_owned(),
                        );
                    }
                    if let Some(usage) = frame.get("usage").filter(|usage| !usage.is_null()) {
                        let usage: CompletionUsage = serde_json::from_value(usage.clone())?;
                        turn.response.usage = Usage {
                            input_tokens: usage.prompt_tokens,
                            output_tokens: usage.completion_tokens,
                        };
                    }
                    let delta = &frame["choices"][0]["delta"];
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for call in calls {
                            let index = call["index"]
                                .as_u64()
                                .filter(|index| *index < 64)
                                .ok_or_else(|| invalid("invalid streamed tool index"))?;
                            let (id, name, arguments) = turn.calls.entry(index).or_default();
                            append_delta(id, &call["id"], 1024)?;
                            append_delta(name, &call["function"]["name"], 1024)?;
                            append_delta(arguments, &call["function"]["arguments"], 1_048_576)?;
                        }
                    }
                    if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
                        append_delta(&mut turn.text, &delta["content"], 8_388_608)?;
                        return Ok(Some((
                            super::ChatEvent::Text(text.to_owned()),
                            Some((frames, turn)),
                        )));
                    }
                }
                if turn.response.stop_reason.is_none()
                    || turn.response.stopped_for_tools() == turn.calls.is_empty()
                {
                    return Err(invalid(
                        "OpenAI stream omitted or contradicted its finish reason",
                    ));
                }
                if !turn.text.is_empty() {
                    turn.response.content.push(ContentBlock::text(turn.text));
                }
                for (_, (id, name, arguments)) in turn.calls {
                    if id.is_empty() || name.is_empty() {
                        return Err(invalid("incomplete streamed tool call"));
                    }
                    turn.response.content.push(ContentBlock::ToolUse {
                        id,
                        name,
                        input: serde_json::from_str(&arguments)?,
                    });
                }
                Ok(Some((super::ChatEvent::Complete(turn.response), None)))
            },
        ))))
    }

    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        let body = chat_body(request)?;
        let completion: Completion = send(self.endpoint("/chat/completions").json(&body))
            .await?
            .json()
            .await?;
        let choice = completion
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| invalid("OpenAI completion has no choices"))?;
        let mut content = Vec::new();
        if let Some(text) = choice.message.content.or(choice.message.refusal) {
            content.push(ContentBlock::text(text));
        }
        let mut call_ids = std::collections::HashSet::new();
        for invocation in choice.message.tool_calls {
            if invocation.id.is_empty() || !call_ids.insert(invocation.id.clone()) {
                return Err(invalid("invalid OpenAI tool call ID"));
            }
            let input: Value = serde_json::from_str(&invocation.function.arguments)?;
            if !input.is_object() {
                return Err(invalid("OpenAI tool arguments must be an object"));
            }
            content.push(ContentBlock::ToolUse {
                id: invocation.id,
                name: invocation.function.name,
                input,
            });
        }
        let stop_reason = match (call_ids.is_empty(), choice.finish_reason.as_deref()) {
            (false, _) => Some("tool_use".to_owned()),
            (true, Some("tool_calls")) => {
                return Err(invalid("OpenAI requested tools without calls"))
            }
            (true, Some("stop")) => Some("end_turn".to_owned()),
            (true, Some("length")) => Some("max_tokens".to_owned()),
            (true, _) => choice.finish_reason,
        };
        Ok(ChatResponse {
            id: completion.id,
            model: completion.model,
            role: Role::Assistant,
            stop_reason,
            content,
            usage: completion
                .usage
                .map(|usage| Usage {
                    input_tokens: usage.prompt_tokens,
                    output_tokens: usage.completion_tokens,
                })
                .unwrap_or_default(),
        })
    }
}

#[derive(Deserialize)]
struct Embeddings {
    data: Vec<Embedding>,
}

#[derive(Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

#[async_trait]
impl EmbeddingProvider for OpenAiProvider {
    async fn embed(&self, texts: &[String]) -> AiResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = json!({
            "model":self.embedding_model,
            "input":texts,
            "encoding_format":"float"
        });
        if let Some(dimensions) = self.embedding_dimensions {
            body["dimensions"] = json!(dimensions);
        }
        let embeddings: Embeddings = send(self.endpoint("/embeddings").json(&body))
            .await?
            .json()
            .await?;
        let mut ordered = vec![None; texts.len()];
        let mut dimensions = self.embedding_dimensions.map(|value| value as usize);
        for row in embeddings.data {
            let slot = ordered
                .get_mut(row.index)
                .ok_or_else(|| invalid("OpenAI embedding index outside the input batch"))?;
            if slot.is_some() {
                return Err(invalid("duplicate OpenAI embedding index"));
            }
            let size = row.embedding.len();
            if size == 0
                || size != *dimensions.get_or_insert(size)
                || row.embedding.iter().any(|value| !value.is_finite())
            {
                return Err(invalid(
                    "invalid OpenAI embedding dimensions or coordinates",
                ));
            }
            *slot = Some(row.embedding);
        }
        ordered
            .into_iter()
            .map(|row| row.ok_or_else(|| invalid("missing OpenAI embedding for an input")))
            .collect()
    }
}
