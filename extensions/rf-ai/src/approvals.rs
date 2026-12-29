//! Durable, explicit human review for one tool call in a conversation turn.

use std::{future::Future, pin::Pin, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Sqlite, Transaction};

use super::{
    ChatProvider, ChatResponse, ContentBlock, ConversationError, ConversationResult,
    ConversationTurn, Conversations, Lease, Message, Role, ThreadId, TurnCompletion,
    UserConversations, Uuid,
};
use crate::{AiResult, ChatRequest, Tool, ToolChoice};

/// Identifier for a specific request to run a tool.
pub type ApprovalId = Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPhase {
    /// Waiting for the authenticated owner of the thread.
    Pending,
    /// Claimed by one worker. The effect might already have happened.
    Executing,
    /// The decision and tool result are stored and the model can resume.
    Ready,
    /// The provider's final response is in the thread history.
    Completed,
    /// The unfinished turn was discarded.
    Abandoned,
}

/// The full tool arguments are available to the authenticated reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolApproval {
    pub id: ApprovalId,
    pub thread_id: ThreadId,
    pub base_revision: i64,
    pub tool: String,
    pub arguments: Value,
    pub phase: ApprovalPhase,
    pub decision: Option<ApprovalDecision>,
}

/// Result of starting a turn with tools that require review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "data", rename_all = "snake_case")]
pub enum ReviewedTurn {
    Completed(ConversationTurn),
    AwaitingApproval(ToolApproval),
}

/// Server-authenticated identity and original arguments given to the tool handler.
pub struct ApprovedToolCall {
    /// Application handlers can use this as an idempotency key.
    pub approval_id: ApprovalId,
    pub thread_id: ThreadId,
    pub tenant: Option<String>,
    pub owner: String,
    pub arguments: Value,
}

type HandlerFuture = Pin<Box<dyn Future<Output = AiResult<String>> + Send>>;

pub(super) struct RegisteredTool {
    definition: Tool,
    version: String,
    handler: Box<dyn Fn(ApprovedToolCall) -> HandlerFuture + Send + Sync>,
}

const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_RESULT_BYTES: usize = 32 * 1024;
const TOOL_TIMEOUT: Duration = Duration::from_secs(20);
const CLAIM_SECONDS: i64 = 30;

pub(super) async fn initialize(tx: &mut Transaction<'_, Sqlite>) -> ConversationResult<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_ai_tool_approvals (
             id TEXT PRIMARY KEY NOT NULL,
             thread_id TEXT NOT NULL REFERENCES rf_ai_threads(id) ON DELETE CASCADE,
             base_revision INTEGER NOT NULL,
             phase TEXT NOT NULL DEFAULT 'pending',
             decision TEXT,
             prompt TEXT NOT NULL,
             tool_response TEXT NOT NULL,
             tool_version TEXT NOT NULL,
             provider_config TEXT NOT NULL,
             tool_result TEXT,
             claim_until INTEGER,
             CHECK (phase IN ('pending', 'executing', 'ready', 'completed', 'abandoned')),
             CHECK (decision IN ('approve', 'reject')),
             CHECK ((phase = 'executing') = (claim_until IS NOT NULL)),
             CHECK (phase NOT IN ('ready', 'completed') OR tool_result IS NOT NULL)
         )",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS rf_ai_one_open_approval ON rf_ai_tool_approvals (thread_id)
         WHERE phase IN ('pending', 'executing', 'ready')",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl<P: ChatProvider> Conversations<P> {
    /// Register an application tool that may execute only after explicit review.
    ///
    /// Register the same version on all workers. Change the version when an
    /// existing request should no longer authorize the handler's new behavior.
    /// The handler should validate the arguments and enforce its own application
    /// permissions for the authenticated identity before performing an effect.
    pub fn approval_tool<F, Fut>(
        mut self,
        definition: Tool,
        version: impl Into<String>,
        handler: F,
    ) -> ConversationResult<Self>
    where
        F: Fn(ApprovedToolCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AiResult<String>> + Send + 'static,
    {
        let version = version.into();
        if definition.name.is_empty()
            || definition.name.len() > 64
            || !definition
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            || !definition.input_schema.is_object()
            || version.trim().is_empty()
            || self.approval_tools.contains_key(&definition.name)
        {
            return Err(ConversationError::InvalidToolRegistration);
        }
        self.approval_tools.insert(
            definition.name.clone(),
            RegisteredTool {
                definition,
                version,
                handler: Box::new(move |call| Box::pin(handler(call))),
            },
        );
        Ok(self)
    }
}

impl<P: ChatProvider> UserConversations<'_, P> {
    /// Start a revision-checked turn. A tool call pauses the turn without running
    /// the handler or advancing the thread revision.
    pub async fn request_turn(
        &self,
        thread: ThreadId,
        revision: i64,
        prompt: impl Into<String>,
    ) -> ConversationResult<ReviewedTurn> {
        self.request_turn_with_attachments(thread, revision, prompt, &[])
            .await
    }

    /// Prompt with previously staged attachments while enforcing the same tool-approval workflow.
    pub async fn request_turn_with_attachments(
        &self,
        thread: ThreadId,
        revision: i64,
        prompt: impl Into<String>,
        attachments: &[uuid::Uuid],
    ) -> ConversationResult<ReviewedTurn> {
        let prompt = prompt.into();
        if prompt.trim().is_empty() {
            return Err(ConversationError::EmptyPrompt);
        }
        let lease = self.reserve(thread, Some(revision), None).await?;
        let result = async {
            let mut request = self.request(thread, &lease, &prompt).await?;
            let blocks = self.attachment_blocks(thread, attachments).await?;
            if let Some(message) = request.messages.last_mut() {
                message.content.extend(blocks);
            }

            request.tools = self
                .conversations
                .approval_tools
                .values()
                .map(|tool| tool.definition.clone())
                .collect();
            if !request.tools.is_empty() {
                request.tool_choice = Some(ToolChoice::AutoSingle);
            }
            let response = self.chat(&lease, &request).await?;
            if response.stopped_for_tools() {
                let (_, name, input) = reviewed_call(&response)?;
                if !input.is_object() || serde_json::to_vec(input)?.len() > MAX_ARGUMENT_BYTES {
                    return Err(ConversationError::InvalidResponse);
                }
                let registration = self
                    .conversations
                    .approval_tools
                    .get(name)
                    .ok_or(ConversationError::ToolUnavailable)?;
                let approval = self
                    .pause(
                        thread,
                        &lease,
                        &prompt,
                        &response,
                        &registration.version,
                        request,
                    )
                    .await?;
                Ok(ReviewedTurn::AwaitingApproval(approval))
            } else {
                let turn = self
                    .commit(thread, &lease, prompt, response, TurnCompletion::Plain)
                    .await?;
                Ok(ReviewedTurn::Completed(turn))
            }
        }
        .await;
        if result.is_err() {
            let _ = self.release(thread, &lease).await;
        }
        result
    }

    /// Get the unresolved approval after refreshing a page or changing workers.
    pub async fn pending_approval(
        &self,
        thread: ThreadId,
    ) -> ConversationResult<Option<ToolApproval>> {
        self.thread(thread).await?;
        let row = self.read_approval(thread, None).await?;
        row.as_ref().map(StoredApproval::public).transpose()
    }

    /// Get a particular approval, including completed reviews, on this thread.
    pub async fn approval(
        &self,
        thread: ThreadId,
        id: ApprovalId,
    ) -> ConversationResult<ToolApproval> {
        self.load_approval(thread, id).await?.public()
    }

    /// Consume a pending decision. A duplicate cannot run the handler again.
    ///
    /// A rejection becomes a tool error that [Self::resume_tool] sends to the
    /// provider. Approval executes an application handler at most once. If
    /// the worker stops between its claim and saving the output, the outcome
    /// is uncertain. The application should check its own side effects before
    /// calling [Self::abandon_approval].
    pub async fn decide_tool(
        &self,
        thread: ThreadId,
        id: ApprovalId,
        decision: ApprovalDecision,
    ) -> ConversationResult<ToolApproval> {
        let approval = self.load_approval(thread, id).await?;
        let review = approval.public()?;
        if review.phase != ApprovalPhase::Pending {
            return Err(ConversationError::ApprovalAlreadyDecided);
        }
        let (call_id, name, arguments) = reviewed_call(&approval.response)?;
        let registration = match decision {
            ApprovalDecision::Reject => None,
            ApprovalDecision::Approve => Some(
                self.conversations
                    .approval_tools
                    .get(name)
                    .filter(|registered| registered.version == approval.version)
                    .ok_or(ConversationError::ToolUnavailable)?,
            ),
        };
        let rejected = ContentBlock::tool_error(call_id, "The user rejected this tool call.");
        let (phase, decision, result, claim_for) = if registration.is_some() {
            ("executing", "approve", None, Some(CLAIM_SECONDS))
        } else {
            (
                "ready",
                "reject",
                Some(serde_json::to_string(&rejected)?),
                None,
            )
        };

        let execution_deadline = tokio::time::Instant::now() + TOOL_TIMEOUT;
        let updated = sqlx::query(
            "UPDATE rf_ai_tool_approvals
             SET phase = ?, decision = ?, tool_result = ?, claim_until = unixepoch() + ?
             WHERE id = ? AND thread_id = ? AND phase = 'pending'
             AND EXISTS (SELECT 1 FROM rf_ai_threads WHERE id = thread_id AND namespace = ?
                         AND owner = ? AND tenant IS ? AND revision = base_revision)",
        )
        .bind(phase)
        .bind(decision)
        .bind(result)
        .bind(claim_for)
        .bind(id.to_string())
        .bind(thread.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .execute(&self.conversations.store.pool)
        .await?
        .rows_affected();
        if updated != 1 {
            return Err(ConversationError::ApprovalAlreadyDecided);
        }

        if let Some(registration) = registration {
            let call = ApprovedToolCall {
                approval_id: id,
                thread_id: thread,
                tenant: self.tenant.clone(),
                owner: self.owner.clone(),
                arguments: arguments.clone(),
            };
            if tokio::time::Instant::now() >= execution_deadline {
                return Err(ConversationError::ToolTimeout);
            }
            let output = tokio::time::timeout_at(execution_deadline, async {
                (registration.handler)(call).await
            })
            .await
            .map_err(|_| ConversationError::ToolTimeout)?;
            let result = match output {
                Ok(text) if text.len() <= MAX_RESULT_BYTES => {
                    ContentBlock::tool_result(call_id, text)
                }
                Ok(_) => ContentBlock::tool_error(call_id, "The tool output was too large."),
                Err(_) => ContentBlock::tool_error(call_id, "The tool returned an error."),
            };
            let saved = sqlx::query(
                "UPDATE rf_ai_tool_approvals SET phase = 'ready', tool_result = ?, claim_until = NULL
                 WHERE id = ? AND thread_id = ? AND phase = 'executing' AND claim_until > unixepoch()",
            )
            .bind(serde_json::to_string(&result)?)
            .bind(id.to_string())
            .bind(thread.to_string())
            .execute(&self.conversations.store.pool)
            .await?
            .rows_affected();
            if saved != 1 {
                return Err(ConversationError::ToolTimeout);
            }
        }
        self.approval(thread, id).await
    }

    /// Finish a decided turn with its saved tool result and no new tool calls.
    /// Retry this method after a provider failure. The tool will not run again.
    pub async fn resume_tool(
        &self,
        thread: ThreadId,
        id: ApprovalId,
    ) -> ConversationResult<ConversationTurn> {
        let approval = self.load_approval(thread, id).await?;
        let tool_result = match approval.phase {
            ApprovalPhase::Pending | ApprovalPhase::Executing => {
                return Err(ConversationError::ApprovalNotReady)
            }
            ApprovalPhase::Completed | ApprovalPhase::Abandoned => {
                return Err(ConversationError::ApprovalAlreadyDecided)
            }
            ApprovalPhase::Ready => approval.result.ok_or(ConversationError::InvalidResponse)?,
        };
        let lease = self
            .reserve(thread, Some(approval.base_revision), Some(id))
            .await?;
        let result = async {
            let mut request = self.request(thread, &lease, &approval.prompt).await?;
            request.model = approval.provider_config.model;
            request.system = approval.provider_config.system;
            request.tools = approval.provider_config.tools;
            request.tool_choice = Some(ToolChoice::None);
            if let Some(message) = request.messages.last_mut() {
                message
                    .content
                    .extend(approval.provider_config.prompt_attachments);
            }
            request.messages.push(Message::with_blocks(
                Role::Assistant,
                approval.response.content,
            ));
            request
                .messages
                .push(Message::with_blocks(Role::User, vec![tool_result]));
            let response = self.chat(&lease, &request).await?;
            self.commit(
                thread,
                &lease,
                approval.prompt,
                response,
                TurnCompletion::Approval(id),
            )
            .await
        }
        .await;
        if result.is_err() {
            let _ = self.release(thread, &lease).await;
        }
        result
    }

    /// Discard an unfinished turn. A running handler or provider blocks this
    /// operation until its claim expires. Any tool effects remain in place.
    pub async fn abandon_approval(
        &self,
        thread: ThreadId,
        id: ApprovalId,
    ) -> ConversationResult<()> {
        let approval = self.load_approval(thread, id).await?;
        let updated = sqlx::query(
            "UPDATE rf_ai_tool_approvals SET phase = 'abandoned', claim_until = NULL,
             provider_config=json_remove(provider_config, '$.prompt_attachments')
             WHERE id = ? AND thread_id = ?
             AND (phase IN ('pending', 'ready') OR (phase = 'executing' AND claim_until <= unixepoch()))
             AND EXISTS (SELECT 1 FROM rf_ai_threads WHERE id = thread_id AND namespace = ?
                         AND owner = ? AND tenant IS ? AND revision = base_revision
                         AND (lease_token IS NULL OR lease_until <= unixepoch()))",
        )
        .bind(id.to_string())
        .bind(thread.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .execute(&self.conversations.store.pool)
        .await?
        .rows_affected();
        if updated == 1 {
            Ok(())
        } else if matches!(
            approval.phase,
            ApprovalPhase::Completed | ApprovalPhase::Abandoned
        ) {
            Err(ConversationError::ApprovalAlreadyDecided)
        } else {
            Err(ConversationError::Busy)
        }
    }

    async fn pause(
        &self,
        thread: ThreadId,
        lease: &Lease,
        prompt: &str,
        response: &ChatResponse,
        version: &str,
        request: ChatRequest,
    ) -> ConversationResult<ToolApproval> {
        let id = Uuid::new_v4();
        let mut tx = self.conversations.store.pool.begin().await?;
        let unlocked = sqlx::query(
            "UPDATE rf_ai_threads SET lease_token = NULL, lease_until = NULL
             WHERE id = ? AND namespace = ? AND owner = ? AND tenant IS ? AND revision = ?
             AND lease_token = ? AND lease_until > unixepoch()",
        )
        .bind(thread.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(lease.revision)
        .bind(&lease.token)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if unlocked != 1 {
            return Err(ConversationError::StaleTurn);
        }
        sqlx::query(
            "INSERT INTO rf_ai_tool_approvals
             (id, thread_id, base_revision, prompt, tool_response, tool_version, provider_config)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(thread.to_string())
        .bind(lease.revision)
        .bind(prompt)
        .bind(serde_json::to_string(response)?)
        .bind(version)
        .bind(serde_json::to_string(&ProviderConfig {
            model: request.model,
            system: request.system,
            tools: request.tools,
            prompt_attachments: request
                .messages
                .last()
                .into_iter()
                .flat_map(|message| message.content.iter().skip(1))
                .cloned()
                .collect(),
        })?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let (_, tool, arguments) = reviewed_call(response)?;
        Ok(ToolApproval {
            id,
            thread_id: thread,
            base_revision: lease.revision,
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            phase: ApprovalPhase::Pending,
            decision: None,
        })
    }

    async fn load_approval(
        &self,
        thread: ThreadId,
        id: ApprovalId,
    ) -> ConversationResult<StoredApproval> {
        self.read_approval(thread, Some(id))
            .await?
            .ok_or(ConversationError::NotFound)
    }

    async fn read_approval(
        &self,
        thread: ThreadId,
        id: Option<ApprovalId>,
    ) -> ConversationResult<Option<StoredApproval>> {
        let id = id.map(|id| id.to_string());
        let row = sqlx::query_as::<_, (String, i64, String, Option<String>, String, String, String, String, Option<String>)>(
            "SELECT a.id, a.base_revision, a.phase, a.decision, a.prompt, a.tool_response, a.tool_version, a.provider_config, a.tool_result
             FROM rf_ai_tool_approvals AS a JOIN rf_ai_threads AS t ON t.id = a.thread_id
             WHERE t.id = ? AND t.namespace = ? AND t.owner = ? AND t.tenant IS ?
             AND ((? IS NULL AND a.phase IN ('pending', 'executing', 'ready')) OR a.id = ?)",
        )
        .bind(thread.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(id.as_deref())
        .bind(id.as_deref())
        .fetch_optional(&self.conversations.store.pool)
        .await?;

        row.map(
            |(
                id,
                base_revision,
                phase,
                decision,
                prompt,
                response,
                version,
                provider_config,
                result,
            )| {
                let id = Uuid::parse_str(&id).map_err(|_| ConversationError::InvalidResponse)?;
                let phase = match phase.as_str() {
                    "pending" => ApprovalPhase::Pending,
                    "executing" => ApprovalPhase::Executing,
                    "ready" => ApprovalPhase::Ready,
                    "completed" => ApprovalPhase::Completed,
                    "abandoned" => ApprovalPhase::Abandoned,
                    _ => return Err(ConversationError::InvalidResponse),
                };
                let decision = match decision.as_deref() {
                    Some("approve") => Some(ApprovalDecision::Approve),
                    Some("reject") => Some(ApprovalDecision::Reject),
                    None => None,
                    _ => return Err(ConversationError::InvalidResponse),
                };
                Ok(StoredApproval {
                    id,
                    thread,
                    base_revision,
                    phase,
                    decision,
                    prompt,
                    response: serde_json::from_str(&response)?,
                    version,
                    provider_config: serde_json::from_str(&provider_config)?,
                    result: result.as_deref().map(serde_json::from_str).transpose()?,
                })
            },
        )
        .transpose()
    }
}

#[derive(Serialize, Deserialize)]
struct ProviderConfig {
    model: String,
    system: Option<String>,
    tools: Vec<Tool>,
    #[serde(default)]
    prompt_attachments: Vec<ContentBlock>,
}

struct StoredApproval {
    id: ApprovalId,
    thread: ThreadId,
    base_revision: i64,
    phase: ApprovalPhase,
    decision: Option<ApprovalDecision>,
    prompt: String,
    response: ChatResponse,
    version: String,
    provider_config: ProviderConfig,
    result: Option<ContentBlock>,
}

impl StoredApproval {
    fn public(&self) -> ConversationResult<ToolApproval> {
        let (_, tool, arguments) = reviewed_call(&self.response)?;
        Ok(ToolApproval {
            id: self.id,
            thread_id: self.thread,
            base_revision: self.base_revision,
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            phase: self.phase,
            decision: self.decision,
        })
    }
}

fn reviewed_call(response: &ChatResponse) -> ConversationResult<(&str, &str, &Value)> {
    let mut call = None;
    if response.role != Role::Assistant || !response.stopped_for_tools() {
        return Err(ConversationError::InvalidResponse);
    }
    for block in &response.content {
        match block {
            ContentBlock::Text { .. } => {}
            ContentBlock::ToolUse { id, name, input } if call.is_none() && !id.is_empty() => {
                call = Some((id.as_str(), name.as_str(), input));
            }
            _ => return Err(ConversationError::InvalidResponse),
        }
    }
    call.ok_or(ConversationError::InvalidResponse)
}
