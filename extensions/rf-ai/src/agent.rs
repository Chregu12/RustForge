//! A tool-calling agent loop over any [`ChatProvider`].

use std::{collections::HashMap, future::Future, pin::Pin};

use async_trait::async_trait;
use futures::TryStreamExt;

use crate::error::{AiError, AiResult};
use crate::message::{ContentBlock, Message, Role};
use crate::provider::{ChatEvent, ChatProvider};
use crate::request::{ChatRequest, DEFAULT_MODEL};
use crate::response::ChatResponse;
use crate::tool::Tool;

/// A function that executes a tool, given its JSON input, returning a string.
pub type ToolHandler = Box<dyn Fn(serde_json::Value) -> AiResult<String> + Send + Sync>;

type ToolFuture = Pin<Box<dyn Future<Output = AiResult<String>> + Send>>;
type AsyncToolHandler = Box<dyn Fn(serde_json::Value) -> ToolFuture + Send + Sync>;

/// Default maximum number of provider round-trips per [`Agent::run`].
const DEFAULT_MAX_TURNS: usize = 8;

/// The final reply and full message sequence, including tool calls and results.
/// Handle the transcript as confidential application data.
pub struct AgentResult {
    pub response: ChatResponse,
    pub messages: Vec<Message>,
}

/// Progress emitted as the agent executes provider turns and tools.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    ToolStarted { id: String, name: String },
    ToolFinished { id: String, failed: bool },
    Text { delta: String },
}

/// An agent that drives a tool-calling loop against a [`ChatProvider`].
///
/// Register tools with [`Agent::tool`]; each registration adds both the schema
/// (sent to the model) and the executor (run when the model calls it). When the
/// model stops to call tools, the agent executes the handlers, feeds the results
/// back, and continues until the model produces a final text answer or the turn
/// limit is reached.
pub struct Agent<P: ChatProvider> {
    provider: P,
    model: String,
    system: Option<String>,
    tools: Vec<Tool>,
    handlers: HashMap<String, AsyncToolHandler>,
    max_turns: usize,
}

impl<P: ChatProvider> Agent<P> {
    /// Create an agent over `provider` using [`DEFAULT_MODEL`].
    pub fn new(provider: P) -> Self {
        Agent {
            provider,
            model: DEFAULT_MODEL.to_string(),
            system: None,
            tools: Vec::new(),
            handlers: HashMap::new(),
            max_turns: DEFAULT_MAX_TURNS,
        }
    }

    /// Set the model id.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set the system prompt.
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Register a tool: its schema is advertised to the model and `handler`
    /// executes it when called.
    pub fn tool<F>(mut self, tool: Tool, handler: F) -> Self
    where
        F: Fn(serde_json::Value) -> AiResult<String> + Send + Sync + 'static,
    {
        self.insert_tool(
            tool,
            Box::new(move |input| Box::pin(std::future::ready(handler(input)))),
        );
        self
    }

    /// Register a tool that performs asynchronous I/O. The handler must validate
    /// model-supplied arguments and enforce the application's permissions.
    pub fn async_tool<F, Fut>(mut self, tool: Tool, handler: F) -> Self
    where
        F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AiResult<String>> + Send + 'static,
    {
        self.insert_tool(tool, Box::new(move |input| Box::pin(handler(input))));
        self
    }

    fn insert_tool(&mut self, tool: Tool, handler: AsyncToolHandler) {
        if let Some(existing) = self
            .tools
            .iter_mut()
            .find(|existing| existing.name == tool.name)
        {
            *existing = tool.clone();
        } else {
            self.tools.push(tool.clone());
        }
        self.handlers.insert(tool.name, handler);
    }

    /// Set the maximum number of provider round-trips.
    pub fn max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = max_turns;
        self
    }

    /// Begin a fluent, single-prompt run: `agent.prompt("..").run().await`.
    ///
    /// Returns a [`PromptRun`] borrowing this agent. The returned builder can
    /// carry a per-call [system prompt](PromptRun::system) override before being
    /// awaited via [`PromptRun::run`]. This is the ergonomic entry point for the
    /// vision surface; it drives the exact same tool-calling loop as [`Agent::run`].
    pub fn prompt(&self, user_message: impl Into<String>) -> PromptRun<'_, P> {
        PromptRun {
            agent: self,
            user_message: user_message.into(),
            system: None,
            attachments: Vec::new(),
        }
    }

    /// Run the loop with an initial user message and return the final text.
    ///
    /// On each turn the agent sends the conversation to the provider. If the
    /// response stops for tool use, every [`ContentBlock::ToolUse`] is dispatched
    /// to its registered handler — a missing handler yields [`AiError::MissingTool`]
    /// — and the assistant turn plus the tool results are appended before looping.
    /// If the loop runs `max_turns` times without a final answer, it returns
    /// [`AiError::MaxTurns`].
    pub async fn run(&self, user_message: impl Into<String>) -> AiResult<String> {
        self.run_inner(Message::user(user_message.into()), self.system.clone())
            .await
    }

    /// The shared tool-calling loop backing both [`Agent::run`] and
    /// [`PromptRun::run`]. `first_message` is the initial user turn (which may
    /// carry attachment blocks) and `system` is the effective system prompt.
    async fn run_inner(&self, first_message: Message, system: Option<String>) -> AiResult<String> {
        let mut request = ChatRequest::new(&self.model).message(first_message);
        request.system = system;
        Ok(self.respond(&request).await?.text())
    }

    /// Run the tool loop against a supplied conversation history and return the
    /// final provider message with cumulative token usage. This is the basis
    /// for using a configured agent inside a durable chat service.
    pub async fn respond(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        Ok(self.execute(request).await?.response)
    }

    /// Run the tool loop and return a transcript for an explicit follow-up.
    /// A caller can reuse the returned messages with `ChatRequest::messages`.
    pub async fn execute(&self, request: &ChatRequest) -> AiResult<AgentResult> {
        self.execute_inner(request, false, |_| std::future::ready(Ok(())))
            .await
    }

    /// Forward progress to an asynchronous sink while running the registered
    /// tools. A sink error stops the run. The sink receives tool identifiers and
    /// outcome classes without seeing tool arguments or results.
    pub async fn execute_with_events<F, Emit>(
        &self,
        request: &ChatRequest,
        emit: F,
    ) -> AiResult<AgentResult>
    where
        F: FnMut(AgentEvent) -> Emit + Send,
        Emit: Future<Output = AiResult<()>> + Send,
    {
        self.execute_inner(request, true, emit).await
    }

    async fn execute_inner<F, Emit>(
        &self,
        request: &ChatRequest,
        streaming: bool,
        mut emit: F,
    ) -> AiResult<AgentResult>
    where
        F: FnMut(AgentEvent) -> Emit + Send,
        Emit: Future<Output = AiResult<()>> + Send,
    {
        if !request.tools.is_empty() || request.tool_choice.is_some() {
            return Err(AiError::Serialization(
                "an agent request cannot supply additional tools or a tool choice".to_owned(),
            ));
        }
        let mut request = request.clone();
        if request.system.is_none() {
            request.system.clone_from(&self.system);
        }
        request.tools.clone_from(&self.tools);
        let mut usage = crate::response::Usage::default();
        for _ in 0..self.max_turns {
            let stream = if streaming {
                self.provider.stream_chat(&request).await?
            } else {
                None
            };
            let native = stream.is_some();
            let mut response = if let Some(mut stream) = stream {
                loop {
                    match stream.try_next().await? {
                        Some(ChatEvent::Text(delta)) => emit(AgentEvent::Text { delta }).await?,
                        Some(ChatEvent::Complete(response)) => break response,
                        Some(ChatEvent::FinalText { delta, response }) => {
                            emit(AgentEvent::Text { delta }).await?;
                            break response;
                        }
                        None => {
                            return Err(AiError::Http(
                                "provider stream omitted the completed turn".into(),
                            ))
                        }
                    }
                }
            } else {
                self.provider.chat(&request).await?
            };
            usage.input_tokens = usage
                .input_tokens
                .saturating_add(response.usage.input_tokens);
            usage.output_tokens = usage
                .output_tokens
                .saturating_add(response.usage.output_tokens);
            if !response.stopped_for_tools() {
                let delta = response.text();
                if !native && !delta.is_empty() {
                    emit(AgentEvent::Text { delta }).await?;
                }
                response.usage = usage;
                request.messages.push(Message::with_blocks(
                    response.role,
                    response.content.clone(),
                ));
                return Ok(AgentResult {
                    response,
                    messages: request.messages,
                });
            }

            let calls = response.tool_uses();
            if calls.is_empty() || response.role != Role::Assistant {
                return Err(AiError::Serialization(
                    "provider returned an invalid tool turn".into(),
                ));
            }
            let mut ids = std::collections::HashSet::new();
            for call in &calls {
                if let ContentBlock::ToolUse { id, name, .. } = call {
                    if id.is_empty() || !ids.insert(id) {
                        return Err(AiError::Serialization(
                            "duplicate or empty tool call ID".into(),
                        ));
                    }
                    if !self.handlers.contains_key(name) {
                        return Err(AiError::MissingTool(name.clone()));
                    }
                }
            }
            let mut results = Vec::with_capacity(calls.len());
            for call in calls {
                if let ContentBlock::ToolUse { id, name, input } = call {
                    let handler = self
                        .handlers
                        .get(name)
                        .ok_or_else(|| AiError::MissingTool(name.clone()))?;
                    emit(AgentEvent::ToolStarted {
                        id: id.clone(),
                        name: name.clone(),
                    })
                    .await?;
                    let outcome = handler(input.clone()).await;
                    let failed = outcome.is_err();
                    match outcome {
                        Ok(output) => results.push(ContentBlock::tool_result(id, output)),
                        Err(_) => results.push(ContentBlock::tool_error(
                            id,
                            "The tool could not complete the request.",
                        )),
                    }
                    emit(AgentEvent::ToolFinished {
                        id: id.clone(),
                        failed,
                    })
                    .await?;
                }
            }
            request
                .messages
                .push(Message::with_blocks(Role::Assistant, response.content));
            request
                .messages
                .push(Message::with_blocks(Role::User, results));
        }

        Err(AiError::MaxTurns(self.max_turns))
    }
}

/// Allows a configured tool-calling agent to handle text turns in
/// `Conversations`. A supplied request retains its model and system overrides.
#[async_trait]
impl<P: ChatProvider> ChatProvider for Agent<P> {
    async fn chat(&self, request: &ChatRequest) -> AiResult<ChatResponse> {
        self.respond(request).await
    }
}

/// A fluent, single-prompt run produced by [`Agent::prompt`].
///
/// Holds the user message (and an optional per-call system override) and borrows
/// the originating [`Agent`]. Await [`PromptRun::run`] to execute the full
/// tool-calling loop and obtain the final text answer.
///
/// ```rust
/// use rf_ai::prelude::*;
/// use rf_ai::mock::MockChatProvider;
///
/// # fn main() -> AiResult<()> {
/// let agent = Agent::new(MockChatProvider::text("Paris."));
/// let answer = futures::executor::block_on(
///     agent.prompt("Capital of France?").run(),
/// )?;
/// assert_eq!(answer, "Paris.");
/// # Ok(())
/// # }
/// ```
pub struct PromptRun<'a, P: ChatProvider> {
    agent: &'a Agent<P>,
    user_message: String,
    system: Option<String>,
    attachments: Vec<ContentBlock>,
}

impl<'a, P: ChatProvider> PromptRun<'a, P> {
    /// Override the system prompt for just this run (does not mutate the agent).
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Attach an image from raw bytes (base64-encoded into the message).
    ///
    /// `media_type` is the image MIME type, e.g. `image/png`. This is the vision
    /// surface: `agent.prompt("..").image("image/png", bytes).run()`.
    pub fn image(mut self, media_type: impl Into<String>, bytes: impl AsRef<[u8]>) -> Self {
        self.attachments
            .push(ContentBlock::image(media_type, bytes));
        self
    }

    /// Attach a base64 document such as a PDF, from raw bytes.
    ///
    /// `media_type` is the document MIME type, typically `application/pdf`.
    pub fn document(mut self, media_type: impl Into<String>, bytes: impl AsRef<[u8]>) -> Self {
        self.attachments
            .push(ContentBlock::document(media_type, bytes));
        self
    }

    /// Attach an inline plain-text document (`text/plain`).
    pub fn text_document(mut self, text: impl Into<String>) -> Self {
        self.attachments.push(ContentBlock::text_document(text));
        self
    }

    /// Append an already-built attachment [`ContentBlock`] (e.g. one produced by
    /// [`ContentBlock::image_base64`] or [`ContentBlock::document_base64`]).
    pub fn attachment(mut self, block: ContentBlock) -> Self {
        self.attachments.push(block);
        self
    }

    /// Execute the tool-calling loop and return the final text answer.
    ///
    /// The initial user turn carries any attachments first, followed by the text
    /// prompt — the order Anthropic recommends for image/document inputs.
    pub async fn run(self) -> AiResult<String> {
        let system = self.system.or_else(|| self.agent.system.clone());
        let mut content = self.attachments;
        content.push(ContentBlock::text(self.user_message));
        let first_message = Message::with_blocks(Role::User, content);
        self.agent.run_inner(first_message, system).await
    }
}
