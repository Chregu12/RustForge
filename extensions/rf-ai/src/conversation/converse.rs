//! Webhook routing and a durable per-thread job queue over the AI SDK.
//!
//! An authenticated platform adapter converts a request into a normalized
//! event. The HTTP handler queues it, and independent workers run agents and
//! deliver replies. The transcript and queued reply commit in one transaction.

mod accounts;
mod debounce;
mod middleware;
mod platform;
mod prune;
mod queue;
mod review;
mod schedule;
mod subscriptions;
mod web_files;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use super::{
    ChatProvider, ConversationError, ConversationResult, ConversationStore, Conversations,
    TurnCompletion,
};

pub use accounts::LinkedAccount;
pub use middleware::TurnSource;
pub use platform::{
    ActionButton, ActionMenu, GitHub, GitHubComment, GitHubIdentity, GitHubReaction, LinkCard,
    PlatformAttachment, Slack, SlackChannel, SlackChannelKind, SlackChannelPage, SlackHistoryPage,
    SlackMessage, SlackMessageId, Teams, TeamsActivityId, TeamsTarget, Telegram, TelegramMessageId,
    WebChat, WebChatPrincipal,
};
pub(super) use queue::save_reply;
pub use schedule::{ScheduleCadence, ScheduleDays, ScheduledTurn, TurnTarget};

type Bot = Conversations<Arc<dyn ChatProvider>>;
type BindingKey = (String, String);

struct Binding {
    bot: Bot,
    connection: Arc<dyn WebhookAdapter>,
    middleware: Vec<Arc<middleware::Filter>>,
    require_linked_account: bool,
}

const MAX_BINDINGS: usize = 256;
const MAX_BODY: usize = 1_048_576;
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(20);

/// An identity obtained from the platform signature or application authentication.
#[derive(Clone)]
pub struct Principal {
    pub tenant: String,
    pub owner: String,
}

impl Principal {
    pub fn new(tenant: impl Into<String>, owner: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            owner: owner.into(),
        }
    }
}

/// A platform-normalized incoming event. Field values are stored in SQLite.
pub struct InboundMessage {
    pub principal: Principal,
    pub event_id: String,
    pub thread_key: String,
    pub prompt: String,
    /// Platform recipient, such as a channel, thread, or issue. Never use
    /// unverified URLs supplied here to forward credentials.
    pub destination: Value,
}

pub enum WebhookEvent {
    Ignore,
    Challenge(Value),
    Message(InboundMessage),
    /// WebChat message referencing previously staged, owner-scoped uploads.
    BrowserMessage {
        event: InboundMessage,
        attachments: Vec<Uuid>,
    },
    /// An authenticated message with provider-native file references. Fetch
    /// these in the worker only after the message is durably accepted.
    NativeFiles {
        event: InboundMessage,
        files: Vec<String>,
        require_subscription: bool,
    },
    /// Ordinary platform follow-up that requires an active subscription.
    Followup(InboundMessage),
    /// A link code from an authenticated platform message. This never enters
    /// the model queue or transcript.
    AccountLink {
        event: InboundMessage,
        private: bool,
    },
    /// Enqueue first, then return the transport's acknowledgement.
    Interaction {
        event: InboundMessage,
        acknowledgement: Option<Value>,
    },
}

/// Outbound reply. Use the stable job ID as the provider's idempotency key
/// whenever its outbound endpoint supports that feature.
#[derive(Clone)]
pub struct OutboundReply<'a> {
    pub job_id: &'a str,
    pub destination: &'a Value,
    pub text: &'a str,
}

/// Native operations exposed by an installed adapter. Credentials and
/// channel policy still determine whether a specific request is authorized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    EditMessage,
    DeleteMessage,
    AddReaction,
    RemoveReaction,
    UpdateStatus,
    SendAttachment,
    DownloadAttachment,
    SendEphemeralMessage,
    OpenDirectMessage,
    MessageHistory,
    ChannelInventory,
    ActionButtons,
    ActionMenus,
    PrivateAccountLink,
    OAuthAccountLink,
    RawMessage,
}

/// Normalize a platform's webhook and send its replies. A custom adapter
/// authenticates each request before parsing or trusting sender information.
/// HTTP handlers reject the request without enqueueing on authentication errors.
#[async_trait]
pub trait WebhookAdapter: Send + Sync {
    async fn receive(&self, headers: &HeaderMap, body: &[u8])
        -> Result<WebhookEvent, AdapterError>;
    async fn deliver(&self, reply: OutboundReply<'_>) -> Result<(), AdapterError>;

    async fn download_inbound_file(&self, _id: &str) -> Result<PlatformAttachment, AdapterError> {
        Err(AdapterError::Invalid)
    }

    fn supports(&self, _capability: Capability) -> bool {
        false
    }

    /// Optional authenticated identity for polling status over HTTP.
    async fn status_principal(&self, _headers: &HeaderMap) -> Result<Principal, AdapterError> {
        Err(AdapterError::Unauthorized)
    }
}

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("webhook authentication failed")]
    Unauthorized,
    #[error("invalid webhook payload")]
    Invalid,
    #[error("platform delivery failed")]
    Delivery,
    #[error("platform requested a retry delay")]
    RateLimited(Duration),
}

#[derive(Debug, Error)]
pub enum ConverseError {
    #[error("invalid or duplicate bot registration")]
    Configuration,
    #[error("conversation operation failed")]
    Conversation(#[from] ConversationError),
    #[error("conversation job operation failed")]
    Database(#[from] sqlx::Error),
    #[error("conversation job data is invalid")]
    Serialization(#[from] serde_json::Error),
    #[error("a platform attachment requested a retry delay")]
    AttachmentRateLimited(Duration),
    #[error("conversation job lease expired")]
    LostLease,
    #[error("account verification failed")]
    AccountVerification,
    #[error("platform account belongs to a different application identity")]
    AccountAlreadyLinked,
    #[error("conversation event was filtered by the application")]
    Filtered,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Pending,
    Ready,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobStatus {
    pub id: String,
    pub phase: JobPhase,
    pub reply: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebhookReceipt {
    pub id: String,
    pub duplicate: bool,
}

/// Wiring for an agent service. Register explicit bots and named connections,
/// mount its Axum router, and run one or more workers against the same store.
pub struct Converse {
    store: ConversationStore,
    bindings: BTreeMap<BindingKey, Binding>,
    worker: WorkerOptions,
    schedules: BTreeMap<(String, String), ScheduledTurn>,
    account_linking: bool,
    debounce: BTreeMap<BindingKey, i64>,
    short_rate_limit_wait: Duration,
}

#[derive(Debug, Clone)]
pub struct WorkerOptions {
    pub max_attempts: u32,
    pub retry_delay: Duration,
    pub idle_delay: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            retry_delay: Duration::from_secs(5),
            idle_delay: Duration::from_millis(250),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkOutcome {
    Idle,
    ReplyStored { id: String },
    Delivered { id: String },
    RetryScheduled { id: String },
    Failed { id: String },
}

impl Converse {
    pub async fn new(store: ConversationStore) -> Result<Self, ConverseError> {
        queue::initialize(&store.pool).await?;
        Ok(Self {
            store,
            bindings: BTreeMap::new(),
            worker: WorkerOptions::default(),
            schedules: BTreeMap::new(),
            account_linking: false,
            debounce: BTreeMap::new(),
            short_rate_limit_wait: Duration::from_secs(5),
        })
    }

    pub fn worker_options(mut self, options: WorkerOptions) -> Result<Self, ConverseError> {
        if options.max_attempts == 0
            || options.idle_delay.is_zero()
            || options.retry_delay > Duration::from_secs(86_400)
        {
            return Err(ConverseError::Configuration);
        }
        self.worker = options;
        Ok(self)
    }

    /// Limit the wait performed inside a platform delivery attempt. Longer
    /// provider backoff is persisted in the queue for another worker iteration.
    pub fn short_rate_limit_wait(mut self, wait: Duration) -> Result<Self, ConverseError> {
        if wait > Duration::from_secs(10) {
            return Err(ConverseError::Configuration);
        }
        self.short_rate_limit_wait = wait;
        Ok(self)
    }

    pub fn register(
        mut self,
        bot_name: &str,
        connection_name: &str,
        provider: impl ChatProvider + 'static,
        model: &str,
        instructions: &str,
        adapter: impl WebhookAdapter + 'static,
    ) -> Result<Self, ConverseError> {
        let key = (bot_name.to_owned(), connection_name.to_owned());
        if !valid_route(bot_name)
            || !valid_route(connection_name)
            || model.trim().is_empty()
            || self.bindings.len() >= MAX_BINDINGS
            || self.bindings.contains_key(&key)
        {
            return Err(ConverseError::Configuration);
        }
        let namespace = format!("converse/{bot_name}/{connection_name}");
        let bot = Conversations::new(
            Arc::new(provider) as Arc<dyn ChatProvider>,
            self.store.clone(),
            namespace,
        )?
        .model(model)
        .system(instructions);
        self.bindings.insert(
            key,
            Binding {
                bot,
                connection: Arc::new(adapter),
                middleware: Vec::new(),
                require_linked_account: false,
            },
        );
        Ok(self)
    }

    /// Check whether a registered adapter exposes a native operation.
    pub fn supports(
        &self,
        bot: &str,
        connection: &str,
        capability: Capability,
    ) -> Result<bool, ConverseError> {
        let binding = self
            .bindings
            .get(&(bot.to_owned(), connection.to_owned()))
            .ok_or(ConverseError::Configuration)?;
        Ok(binding.connection.supports(capability))
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .merge(web_files::routes())
            .route("/converse/{bot}/{connection}", post(webhook))
            .route("/converse/{bot}/{connection}/jobs/{id}", get(job_status))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .with_state(self.clone())
    }

    /// Process a single queue step. Agents persist their reply before a
    /// separate delivery claim. A transport failure retries delivery without
    /// changing the transcript or asking the model to repeat the turn.
    pub async fn run_once(&self) -> Result<WorkOutcome, ConverseError> {
        let Some(job) = queue::claim(&self.store.pool, self.bindings.keys()).await? else {
            return Ok(WorkOutcome::Idle);
        };
        if job.attempts > i64::from(self.worker.max_attempts) {
            let stage = if job.reply.is_some() {
                "platform_delivery"
            } else {
                "agent_response"
            };
            return self.fail(&job, stage).await;
        }
        let binding = self
            .bindings
            .get(&(job.bot.clone(), job.connection.clone()))
            .ok_or(ConverseError::Configuration)?;
        if let Some(text) = &job.reply {
            let destination = serde_json::from_str(&job.destination)?;
            let reply = OutboundReply {
                job_id: &job.id,
                destination: &destination,
                text,
            };
            let delivery = async {
                let first = binding.connection.deliver(reply.clone()).await;
                match first {
                    Err(AdapterError::RateLimited(delay))
                        if !self.short_rate_limit_wait.is_zero()
                            && delay <= self.short_rate_limit_wait =>
                    {
                        tokio::time::sleep(delay).await;
                        binding.connection.deliver(reply).await
                    }
                    result => result,
                }
            };
            match tokio::time::timeout(DELIVERY_TIMEOUT, delivery).await {
                Ok(Ok(())) => {
                    queue::complete(&self.store.pool, &job).await?;
                    Ok(WorkOutcome::Delivered { id: job.id })
                }
                Ok(Err(AdapterError::RateLimited(delay))) => {
                    self.fail_at(&job, "platform_rate_limited", delay).await
                }
                _ => self.fail(&job, "platform_delivery").await,
            }
        } else {
            let platform_files = match Self::native_files(binding.connection.as_ref(), &job).await {
                Ok(files) => files,
                Err(ConverseError::AttachmentRateLimited(delay)) => {
                    return self.fail_at(&job, "platform_rate_limited", delay).await;
                }
                Err(_) => return self.fail(&job, "platform_attachment").await,
            };
            let result = async {
                let scoped = binding.bot.for_tenant(&job.tenant, &job.owner)?;
                let attachments = job
                    .attachment_json
                    .as_deref()
                    .map(serde_json::from_str::<Vec<Uuid>>)
                    .transpose()?
                    .unwrap_or_default();
                scoped
                    .send_turn_with_attachments(
                        job.thread_id
                            .parse()
                            .map_err(|_| ConversationError::InvalidScope)?,
                        None,
                        job.prompt.clone(),
                        TurnCompletion::Webhook {
                            job_id: &job.id,
                            job_token: &job.token,
                        },
                        &attachments,
                        platform_files,
                    )
                    .await
            }
            .await;
            match result {
                Ok(_) => Ok(WorkOutcome::ReplyStored { id: job.id }),
                Err(_) => self.fail(&job, "agent_response").await,
            }
        }
    }

    async fn native_files(
        adapter: &dyn WebhookAdapter,
        job: &queue::Job,
    ) -> Result<Vec<crate::ContentBlock>, ConverseError> {
        let Some(ids) = &job.native_file_json else {
            return Ok(Vec::new());
        };
        let ids: Vec<String> = serde_json::from_str(ids)?;
        tokio::time::timeout(DELIVERY_TIMEOUT, async {
            let mut total = 0;
            let mut blocks = Vec::with_capacity(ids.len());
            for id in ids {
                let file =
                    adapter
                        .download_inbound_file(&id)
                        .await
                        .map_err(|error| match error {
                            AdapterError::RateLimited(delay) => {
                                ConverseError::AttachmentRateLimited(delay)
                            }
                            _ => ConverseError::Conversation(ConversationError::InvalidAttachment),
                        })?;
                total += file.bytes.len();
                if total > 4 * 1024 * 1024 {
                    return Err(ConverseError::Conversation(
                        ConversationError::AttachmentLimit,
                    ));
                }
                blocks.push(super::attachments::native_block(file.bytes)?);
            }
            Ok(blocks)
        })
        .await
        .map_err(|_| ConverseError::Conversation(ConversationError::Timeout))?
    }

    async fn fail(&self, job: &queue::Job, stage: &str) -> Result<WorkOutcome, ConverseError> {
        self.fail_at(job, stage, self.worker.retry_delay).await
    }

    async fn fail_at(
        &self,
        job: &queue::Job,
        stage: &str,
        delay: Duration,
    ) -> Result<WorkOutcome, ConverseError> {
        let exhausted = job.attempts >= i64::from(self.worker.max_attempts);
        queue::fail(
            &self.store.pool,
            job,
            stage,
            exhausted,
            delay.min(Duration::from_secs(86_400)),
        )
        .await?;
        Ok(if exhausted {
            WorkOutcome::Failed { id: job.id.clone() }
        } else {
            WorkOutcome::RetryScheduled { id: job.id.clone() }
        })
    }

    /// Run until the supplied shutdown future resolves. An active iteration
    /// finishes before returning so graceful shutdown can release its claim.
    pub async fn run_until(
        &self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<(), ConverseError> {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                () = std::future::ready(()) => {}
            }
            if self.run_once().await? == WorkOutcome::Idle {
                tokio::select! {
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(self.worker.idle_delay) => {}
                }
            }
        }
    }
}

async fn webhook(
    State(service): State<Arc<Converse>>,
    Path(route): Path<BindingKey>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(binding) = service.bindings.get(&route) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let event = match binding.connection.receive(&headers, &body).await {
        Ok(mut event) => match service.screen_webhook(&route, binding, &mut event).await {
            Ok(true) => Ok(event),
            Ok(false) => return StatusCode::OK.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(error) => Err(error),
    };
    match event {
        Ok(WebhookEvent::Ignore) => StatusCode::OK.into_response(),
        Ok(WebhookEvent::Challenge(challenge)) => Json(challenge).into_response(),
        Ok(WebhookEvent::Message(event)) if valid_webhook_event(&event) => {
            match queue::enqueue_debounced(
                &service.store.pool,
                &route,
                event,
                service.quiet_time(&route),
            )
            .await
            {
                Ok(receipt) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(WebhookEvent::Message(_)) => StatusCode::BAD_REQUEST.into_response(),
        Ok(WebhookEvent::BrowserMessage { event, attachments }) => {
            if !valid_webhook_event(&event)
                || attachments.len() > 4
                || attachments
                    .iter()
                    .enumerate()
                    .any(|(index, id)| attachments[..index].contains(id))
            {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let outcome =
                queue::enqueue_with_attachments(&service.store.pool, &route, event, &attachments)
                    .await;
            match outcome {
                Ok(receipt) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
                Err(ConverseError::Conversation(ConversationError::NotFound)) => {
                    StatusCode::NOT_FOUND.into_response()
                }
                Err(ConverseError::Conversation(ConversationError::AttachmentLimit)) => {
                    StatusCode::PAYLOAD_TOO_LARGE.into_response()
                }
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(WebhookEvent::NativeFiles {
            event,
            files,
            require_subscription,
        }) => {
            if !valid_webhook_event(&event)
                || files.is_empty()
                || files.len() > 4
                || files.iter().enumerate().any(|(index, id)| {
                    id.len() > 1024 || id.is_empty() || files[..index].contains(id)
                })
            {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match queue::enqueue_native_files(
                &service.store.pool,
                &route,
                event,
                &files,
                require_subscription,
            )
            .await
            {
                Ok(Some(receipt)) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
                Ok(None) => StatusCode::OK.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(WebhookEvent::AccountLink { event, private }) => {
            if !valid_webhook_event(&event) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match service
                .redeem_link(&route, &event.principal, &event.prompt, private)
                .await
            {
                Ok(true) => {
                    let reply = OutboundReply {
                        job_id: &event.event_id,
                        destination: &event.destination,
                        text: "Your account is linked.",
                    };
                    // The saved identity link stays valid if the confirmation cannot be shown.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        binding.connection.deliver(reply),
                    )
                    .await;
                    StatusCode::OK.into_response()
                }
                Ok(false) => StatusCode::OK.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(WebhookEvent::Followup(event)) => {
            if !valid_webhook_event(&event) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match queue::enqueue_subscribed(
                &service.store.pool,
                &route,
                event,
                service.quiet_time(&route),
            )
            .await
            {
                Ok(Some(receipt)) => (StatusCode::ACCEPTED, Json(receipt)).into_response(),
                Ok(None) => StatusCode::OK.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Ok(WebhookEvent::Interaction {
            event,
            acknowledgement,
        }) => {
            if !valid_webhook_event(&event) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            match queue::enqueue(&service.store.pool, &route, event).await {
                Ok(_) => acknowledgement.map_or_else(
                    || StatusCode::OK.into_response(),
                    |body| Json(body).into_response(),
                ),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(error) => adapter_status(error).into_response(),
    }
}

async fn job_status(
    State(service): State<Arc<Converse>>,
    Path((bot, connection, id)): Path<(String, String, Uuid)>,
    headers: HeaderMap,
) -> Response {
    let route = (bot, connection);
    let Some(binding) = service.bindings.get(&route) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let principal = match binding.connection.status_principal(&headers).await {
        Ok(principal) => principal,
        Err(error) => return adapter_status(error).into_response(),
    };
    match queue::status(&service.store.pool, &route, &principal, id).await {
        Ok(Some(status)) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(status),
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

fn valid_route(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn valid_event(event: &InboundMessage) -> bool {
    [
        &event.principal.tenant,
        &event.principal.owner,
        &event.event_id,
        &event.thread_key,
    ]
    .into_iter()
    .all(|id| !id.trim().is_empty() && id.len() <= 512)
        && !event.prompt.trim().is_empty()
        && event.prompt.len() <= 32_768
        && event.destination.is_object()
        && serde_json::to_vec(&event.destination).is_ok_and(|data| data.len() <= 16_384)
}

fn valid_webhook_event(event: &InboundMessage) -> bool {
    valid_event(event) && !event.event_id.starts_with(schedule::INTERNAL_PREFIX)
}

fn adapter_status(error: AdapterError) -> StatusCode {
    match error {
        AdapterError::Invalid => StatusCode::BAD_REQUEST,
        AdapterError::Unauthorized => StatusCode::UNAUTHORIZED,
        AdapterError::Delivery => StatusCode::SERVICE_UNAVAILABLE,
        AdapterError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
    }
}
