//! Durable user-scoped conversations over an existing chat provider.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use thiserror::Error;
use uuid::Uuid;

use crate::{
    AiError, ChatProvider, ChatRequest, ChatResponse, ContentBlock, Message, Role, DEFAULT_MODEL,
};

#[path = "approvals.rs"]
mod approvals;
mod attachments;
pub mod converse;
pub use attachments::Attachment;

use approvals::RegisteredTool;
pub use approvals::{
    ApprovalDecision, ApprovalId, ApprovalPhase, ApprovedToolCall, ReviewedTurn, ToolApproval,
};

/// Stable identifier for a stored conversation.
pub type ThreadId = Uuid;

#[derive(Error)]
pub enum ConversationError {
    #[error("conversation not found")]
    NotFound,
    #[error("another request is processing this conversation")]
    Busy,
    #[error("the conversation changed before the turn could be stored")]
    StaleTurn,
    #[error("nonempty authenticated identity and assistant scope are required")]
    InvalidScope,
    #[error("this conversation has an unfinished tool approval")]
    ApprovalPending,
    #[error("this tool approval has already been decided or abandoned")]
    ApprovalAlreadyDecided,
    #[error("the tool approval has no saved result yet")]
    ApprovalNotReady,
    #[error("the approved tool is unavailable or its registration has changed")]
    ToolUnavailable,
    #[error("a unique tool name, object schema and nonempty version are required")]
    InvalidToolRegistration,
    #[error("the tool did not return before its deadline; review its outcome before abandoning the approval")]
    ToolTimeout,
    #[error("conversation prompt must not be empty")]
    EmptyPrompt,
    #[error("conversation attachment is malformed or unsupported")]
    InvalidAttachment,
    #[error("conversation attachment limit was reached")]
    AttachmentLimit,
    #[error("provider did not produce a usable response for this turn")]
    InvalidResponse,
    #[error("chat provider failed")]
    Provider(#[source] AiError),
    #[error("chat provider timed out")]
    Timeout,
    #[error("conversation database operation failed")]
    Database(#[from] sqlx::Error),
    #[error("could not open conversation database file")]
    File(#[from] std::io::Error),
    #[error("conversation data could not be encoded or decoded")]
    Serialization(#[from] serde_json::Error),
}

impl std::fmt::Debug for ConversationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Raw provider and SQL errors may include conversation contents.
        formatter
            .debug_tuple("ConversationError")
            .field(&self.to_string())
            .finish()
    }
}

pub type ConversationResult<T> = Result<T, ConversationError>;

/// Public metadata for an authenticated owner's thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    /// Number of committed turns.
    pub revision: i64,
}

/// One newest-first page of thread metadata for an authenticated owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPage {
    pub threads: Vec<Thread>,
    pub before: Option<ThreadId>,
}

/// A complete prompt and provider response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTurn {
    pub revision: i64,
    pub prompt: String,
    pub response: ChatResponse,
}

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const SQLITE_BUSY: i32 = 5;

const PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);
const LEASE_SECONDS: i64 = 45;
const CONTEXT_TURNS: i64 = 32;
const HISTORY_LIMIT: i64 = 100;

/// SQLite-backed history for workers sharing the same database file.
#[derive(Clone)]
pub struct ConversationStore {
    pool: SqlitePool,
}

impl ConversationStore {
    /// Open a file-backed store. Deploy it in an application-owned directory
    /// with restricted permissions for the database and SQLite sidecar files.
    /// A legacy database is switched to WAL before schema initialization. A
    /// competing connection can delay the mode change for up to five seconds.
    pub async fn open(path: impl AsRef<Path>) -> ConversationResult<Self> {
        Self::from_pool(Self::open_database(path.as_ref()).await?).await
    }

    pub(crate) async fn open_database(path: &Path) -> ConversationResult<SqlitePool> {
        // SQLite file creation follows the process umask. Create new files
        // privately on Unix before allowing SQLite to open the database.
        let mut file = std::fs::OpenOptions::new();
        file.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        drop(file.open(path)?);

        let options = SqliteConnectOptions::new()
            .filename(path)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new().connect_with(options).await?;
        Self::enable_wal(&pool).await?;
        Ok(pool)
    }

    async fn enable_wal(pool: &SqlitePool) -> ConversationResult<()> {
        let mut connection = pool.acquire().await?;
        // WAL persists in the file. Switch mode explicitly so subsequent pool
        // connections do not all try to change the database's journal mode.
        // SQLite may return BUSY immediately for a mode change, skipping the
        // connection's busy handler. Retry only that transient error.
        tokio::time::timeout(SQLITE_BUSY_TIMEOUT, async {
            loop {
                let result = sqlx::query_scalar::<_, String>("PRAGMA journal_mode = WAL")
                    .fetch_one(&mut *connection)
                    .await;
                match result {
                    Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
                    Ok(_) => {
                        return Err(sqlx::Error::Protocol(
                            "SQLite WAL mode is unavailable".into(),
                        ))
                    }
                    Err(error) if is_sqlite_busy(&error) => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| {
            sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out enabling SQLite WAL mode",
            ))
        })??;
        Ok(())
    }

    /// Initialize the schema in an existing pool. Use a file-backed SQLite pool
    /// with foreign keys and a busy timeout for independent workers.
    pub async fn from_pool(pool: SqlitePool) -> ConversationResult<Self> {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_ai_threads (
                id TEXT PRIMARY KEY NOT NULL,
                namespace TEXT NOT NULL,
                owner TEXT NOT NULL,
                tenant TEXT,
                revision INTEGER NOT NULL DEFAULT 0,
                last_activity INTEGER NOT NULL DEFAULT (unixepoch()),
                lease_token TEXT,
                lease_until INTEGER,
                CHECK (revision >= 0),
                CHECK ((lease_token IS NULL) = (lease_until IS NULL))
            )",
        )
        .execute(&mut *tx)
        .await?;
        let has_tenant = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('rf_ai_threads') WHERE name = 'tenant')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !has_tenant {
            sqlx::query("ALTER TABLE rf_ai_threads ADD COLUMN tenant TEXT")
                .execute(&mut *tx)
                .await?;
        }

        let has_activity = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('rf_ai_threads') WHERE name = 'last_activity')",
        ).fetch_one(&mut *tx).await?;
        if !has_activity {
            sqlx::query(
                "ALTER TABLE rf_ai_threads ADD COLUMN last_activity INTEGER NOT NULL DEFAULT 0",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query("UPDATE rf_ai_threads SET last_activity=unixepoch()")
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_ai_threads_activity ON rf_ai_threads(namespace, tenant, owner, last_activity)",
        ).execute(&mut *tx).await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_ai_turns (
                thread_id TEXT NOT NULL REFERENCES rf_ai_threads(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL,
                prompt TEXT NOT NULL,
                response TEXT NOT NULL,
                PRIMARY KEY (thread_id, revision)
            )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_ai_tool_context (
                thread_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                messages TEXT NOT NULL,
                PRIMARY KEY (thread_id, revision),
                FOREIGN KEY (thread_id, revision) REFERENCES rf_ai_turns(thread_id, revision) ON DELETE CASCADE
            )",
        ).execute(&mut *tx).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_ai_turn_keys (
                thread_id TEXT NOT NULL,
                key TEXT NOT NULL,
                revision INTEGER NOT NULL,
                PRIMARY KEY (thread_id, key),
                FOREIGN KEY (thread_id, revision) REFERENCES rf_ai_turns(thread_id, revision) ON DELETE CASCADE
            )",
        ).execute(&mut *tx).await?;
        approvals::initialize(&mut tx).await?;
        attachments::initialize(&mut tx).await?;
        tx.commit().await?;
        Ok(Self { pool })
    }
}

fn is_sqlite_busy(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .and_then(|code| code.parse::<i32>().ok())
        // SQLite extended result codes keep the primary result in the low byte.
        .is_some_and(|code| code & 0xff == SQLITE_BUSY)
}

/// Provider and settings for conversations within an application namespace.
///
/// Use the same stable namespace for all workers serving the same assistant.
pub struct Conversations<P> {
    provider: P,
    store: ConversationStore,
    namespace: String,
    model: String,
    system: Option<String>,
    approval_tools: BTreeMap<String, RegisteredTool>,
    retain_tool_context: bool,
}

impl<P: ChatProvider> Conversations<P> {
    pub fn new(
        provider: P,
        store: ConversationStore,
        namespace: impl Into<String>,
    ) -> ConversationResult<Self> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() {
            return Err(ConversationError::InvalidScope);
        }
        Ok(Self {
            provider,
            store,
            namespace,
            model: DEFAULT_MODEL.into(),
            system: None,
            approval_tools: BTreeMap::new(),
            retain_tool_context: false,
        })
    }

    /// Retain tool transcripts for subsequent prompts within the same user
    /// scope. Enable this only for tools whose inputs and outputs may be stored
    /// in the application's confidential conversation database.
    pub fn retain_tool_context(mut self, enabled: bool) -> Self {
        self.retain_tool_context = enabled;
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Bind an authenticated principal to the legacy, single-tenant scope.
    /// Use [Self::for_tenant] for a separate tenant identity.
    pub fn for_user(
        &self,
        authenticated_owner: impl Into<String>,
    ) -> ConversationResult<UserConversations<'_, P>> {
        self.bind_user(None, authenticated_owner.into())
    }

    /// Bind tenant and user identities obtained from server-side authentication.
    /// Existing threads created with [Self::for_user] stay in that separate scope.
    pub fn for_tenant(
        &self,
        authenticated_tenant: impl Into<String>,
        authenticated_owner: impl Into<String>,
    ) -> ConversationResult<UserConversations<'_, P>> {
        self.bind_user(
            Some(authenticated_tenant.into()),
            authenticated_owner.into(),
        )
    }

    fn bind_user(
        &self,
        tenant: Option<String>,
        owner: String,
    ) -> ConversationResult<UserConversations<'_, P>> {
        if owner.trim().is_empty() || tenant.as_ref().is_some_and(|id| id.trim().is_empty()) {
            return Err(ConversationError::InvalidScope);
        }
        Ok(UserConversations {
            conversations: self,
            owner,
            tenant,
        })
    }
}

/// Authenticated user's view of one assistant's conversation store.
pub struct UserConversations<'a, P> {
    conversations: &'a Conversations<P>,
    owner: String,
    tenant: Option<String>,
}

impl<P: ChatProvider> UserConversations<'_, crate::Agent<P>> {
    /// Execute a tool-aware turn and forward progress while it runs.
    /// Progress is provisional until the returned turn commits. If a client
    /// loses that response, use the current history before resubmitting.
    pub async fn send_with_events<F, Emit>(
        &self,
        id: ThreadId,
        expected_revision: i64,
        prompt: impl Into<String>,
        emit: F,
    ) -> ConversationResult<ConversationTurn>
    where
        F: FnMut(crate::AgentEvent) -> Emit + Send,
        Emit: std::future::Future<Output = crate::AiResult<()>> + Send,
    {
        self.send_idempotent_with_events(id, expected_revision, prompt, None, emit)
            .await
    }

    /// Execute a turn or return its previously committed response for the same
    /// key, prompt and source revision. Tool side effects before commit still
    /// require their own idempotency contract.
    pub async fn send_idempotent_with_events<F, Emit>(
        &self,
        id: ThreadId,
        expected_revision: i64,
        prompt: impl Into<String>,
        key: Option<&str>,
        emit: F,
    ) -> ConversationResult<ConversationTurn>
    where
        F: FnMut(crate::AgentEvent) -> Emit + Send,
        Emit: std::future::Future<Output = crate::AiResult<()>> + Send,
    {
        self.send_idempotent_with_attachments_and_events(
            id,
            expected_revision,
            prompt,
            key,
            &[],
            emit,
        )
        .await
    }

    /// Execute a multimodal streaming turn, including attachment identity in
    /// the replay check. A committed response can replay after attachments expire.
    pub async fn send_idempotent_with_attachments_and_events<F, Emit>(
        &self,
        id: ThreadId,
        expected_revision: i64,
        prompt: impl Into<String>,
        key: Option<&str>,
        attachments: &[Uuid],
        emit: F,
    ) -> ConversationResult<ConversationTurn>
    where
        F: FnMut(crate::AgentEvent) -> Emit + Send,
        Emit: std::future::Future<Output = crate::AiResult<()>> + Send,
    {
        let prompt = prompt.into();
        if prompt.trim().is_empty() {
            return Err(ConversationError::EmptyPrompt);
        }
        if let Some(key) = key {
            if !valid_turn_key(key) {
                return Err(ConversationError::InvalidScope);
            }
            if let Some(turn) = self
                .replay(id, expected_revision, &prompt, key, attachments)
                .await?
            {
                return Ok(turn);
            }
        }
        let lease = match self.reserve(id, Some(expected_revision), None).await {
            Ok(lease) => lease,
            Err(ConversationError::StaleTurn) if key.is_some() => {
                let key = key.ok_or(ConversationError::StaleTurn)?;
                return self
                    .replay(id, expected_revision, &prompt, key, attachments)
                    .await?
                    .ok_or(ConversationError::StaleTurn);
            }
            Err(error) => return Err(error),
        };
        let result = async {
            let mut request = self.request(id, &lease, &prompt).await?;
            let blocks = self.attachment_blocks(id, attachments).await?;
            if let Some(message) = request.messages.last_mut() {
                message.content.extend(blocks);
            }
            let agent = &self.conversations.provider;
            let outcome =
                tokio::time::timeout_at(lease.deadline, agent.execute_with_events(&request, emit))
                    .await
                    .map_err(|_| ConversationError::Timeout)?
                    .map_err(ConversationError::Provider)?;
            let new_messages = &outcome.messages[request.messages.len()..];
            let context = if self.conversations.retain_tool_context
                && new_messages.iter().any(|message| {
                    message
                        .content
                        .iter()
                        .any(|item| matches!(item, ContentBlock::ToolUse { .. }))
                }) {
                let encoded = serde_json::to_string(new_messages)?;
                if encoded.len() > 262_144 {
                    return Err(ConversationError::InvalidResponse);
                }
                Some(encoded)
            } else {
                None
            };
            let completion = TurnCompletion::Agent {
                context,
                key,
                attachments,
            };
            self.commit(id, &lease, prompt, outcome.response, completion)
                .await
        }
        .await;
        if result.is_err() {
            let _ = self.release(id, &lease).await;
        }
        result
    }

    async fn replay(
        &self,
        id: ThreadId,
        expected_revision: i64,
        prompt: &str,
        key: &str,
        attachments: &[Uuid],
    ) -> ConversationResult<Option<ConversationTurn>> {
        let row = sqlx::query_as::<_, (i64, String, String, Option<String>)>(
            "SELECT turns.revision, turns.prompt, turns.response, attachments.ids
             FROM rf_ai_turn_keys keys JOIN rf_ai_turns turns
               ON keys.thread_id = turns.thread_id AND keys.revision = turns.revision
             JOIN rf_ai_threads threads ON threads.id = turns.thread_id
             LEFT JOIN rf_ai_turn_attachment_keys attachments
               ON attachments.thread_id=turns.thread_id AND attachments.revision=turns.revision
             WHERE keys.thread_id = ? AND keys.key = ? AND threads.namespace = ?
               AND threads.owner = ? AND threads.tenant IS ?",
        )
        .bind(id.to_string())
        .bind(key)
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .fetch_optional(&self.conversations.store.pool)
        .await?;
        let Some((revision, saved_prompt, response, attachment_ids)) = row else {
            return Ok(None);
        };
        let saved = attachment_ids
            .as_deref()
            .map(serde_json::from_str::<Vec<Uuid>>)
            .transpose()?
            .unwrap_or_default();
        if expected_revision.checked_add(1) != Some(revision)
            || saved_prompt != prompt
            || saved != attachments
        {
            return Err(ConversationError::StaleTurn);
        }
        Ok(Some(ConversationTurn {
            revision,
            prompt: saved_prompt,
            response: serde_json::from_str(&response)?,
        }))
    }
}

impl<P: ChatProvider> UserConversations<'_, P> {
    /// Start an empty thread without a provider request.
    pub async fn start(&self) -> ConversationResult<Thread> {
        let thread = Thread {
            id: Uuid::new_v4(),
            revision: 0,
        };
        sqlx::query("INSERT INTO rf_ai_threads (id, namespace, owner, tenant, last_activity) VALUES (?, ?, ?, ?, unixepoch())")
            .bind(thread.id.to_string())
            .bind(&self.conversations.namespace)
            .bind(&self.owner)
            .bind(self.tenant.as_deref())
            .execute(&self.conversations.store.pool)
            .await?;
        Ok(thread)
    }

    /// Retrieve current metadata for a thread owned by this principal.
    pub async fn thread(&self, id: ThreadId) -> ConversationResult<Thread> {
        let revision = sqlx::query_scalar(
            "SELECT revision FROM rf_ai_threads WHERE id = ? AND namespace = ? AND owner = ? AND tenant IS ?",
        )
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .fetch_optional(&self.conversations.store.pool)
        .await?
        .ok_or(ConversationError::NotFound)?;
        Ok(Thread { id, revision })
    }

    /// List this principal's threads in reverse creation order. Pass the
    /// returned `before` cursor to fetch another page.
    pub async fn threads(
        &self,
        before: Option<ThreadId>,
        limit: u16,
    ) -> ConversationResult<ThreadPage> {
        if !(1..=100).contains(&limit) {
            return Err(ConversationError::InvalidScope);
        }
        let cursor = if let Some(before) = before {
            Some(
                sqlx::query_scalar::<_, i64>(
                    "SELECT rowid FROM rf_ai_threads WHERE id=? AND namespace=? AND owner=? AND tenant IS ?",
                )
                .bind(before.to_string())
                .bind(&self.conversations.namespace)
                .bind(&self.owner)
                .bind(self.tenant.as_deref())
                .fetch_optional(&self.conversations.store.pool)
                .await?
                .ok_or(ConversationError::NotFound)?,
            )
        } else {
            None
        };
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id,revision FROM rf_ai_threads
             WHERE namespace=? AND owner=? AND tenant IS ? AND (? IS NULL OR rowid<?)
             ORDER BY rowid DESC LIMIT ?",
        )
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(cursor)
        .bind(cursor)
        .bind(i64::from(limit) + 1)
        .fetch_all(&self.conversations.store.pool)
        .await?;
        let has_more = rows.len() > usize::from(limit);
        let threads = rows
            .into_iter()
            .take(usize::from(limit))
            .map(|(id, revision)| {
                Ok(Thread {
                    id: id.parse().map_err(|_| ConversationError::InvalidScope)?,
                    revision,
                })
            })
            .collect::<ConversationResult<Vec<_>>>()?;
        let before = threads.last().filter(|_| has_more).map(|thread| thread.id);
        Ok(ThreadPage { threads, before })
    }

    /// Read up to 100 committed turns in ascending order, starting after the
    /// supplied revision. Pass zero for the first page.
    pub async fn history(
        &self,
        id: ThreadId,
        after: i64,
    ) -> ConversationResult<Vec<ConversationTurn>> {
        self.thread(id).await?;
        let turns = sqlx::query_as::<_, (i64, String, String)>(
            "SELECT turns.revision, turns.prompt, turns.response
             FROM rf_ai_turns AS turns
             JOIN rf_ai_threads AS threads ON threads.id = turns.thread_id
             WHERE threads.id = ? AND threads.namespace = ? AND threads.owner = ?
               AND threads.tenant IS ? AND turns.revision > ?
             ORDER BY turns.revision LIMIT ?",
        )
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(after)
        .bind(HISTORY_LIMIT)
        .fetch_all(&self.conversations.store.pool)
        .await?;
        decode_turns(turns)
    }

    /// Continue a conversation and commit a whole turn on provider success.
    ///
    /// One worker holds the thread reservation at a time. A cancelled task or
    /// crashed worker's reservation expires. The stale worker cannot save a reply.
    pub async fn send(
        &self,
        id: ThreadId,
        prompt: impl Into<String>,
    ) -> ConversationResult<ConversationTurn> {
        self.send_inner(id, None, prompt.into()).await
    }

    /// Continue only if the caller's revision is still current. This avoids
    /// replaying a committed prompt when an HTTP client retries after losing
    /// the response.
    pub async fn send_if_revision(
        &self,
        id: ThreadId,
        revision: i64,
        prompt: impl Into<String>,
    ) -> ConversationResult<ConversationTurn> {
        self.send_inner(id, Some(revision), prompt.into()).await
    }

    async fn send_inner(
        &self,
        id: ThreadId,
        expected_revision: Option<i64>,
        prompt: String,
    ) -> ConversationResult<ConversationTurn> {
        self.send_turn(id, expected_revision, prompt, TurnCompletion::Plain)
            .await
    }

    async fn send_turn(
        &self,
        id: ThreadId,
        expected_revision: Option<i64>,
        prompt: String,
        completion: TurnCompletion<'_>,
    ) -> ConversationResult<ConversationTurn> {
        self.send_turn_with_attachments(id, expected_revision, prompt, completion, &[], Vec::new())
            .await
    }

    async fn send_turn_with_attachments(
        &self,
        id: ThreadId,
        expected_revision: Option<i64>,
        prompt: String,
        completion: TurnCompletion<'_>,
        attachments: &[Uuid],
        platform_files: Vec<ContentBlock>,
    ) -> ConversationResult<ConversationTurn> {
        if prompt.trim().is_empty() {
            return Err(ConversationError::EmptyPrompt);
        }
        let lease = self.reserve(id, expected_revision, None).await?;
        let result = async {
            let mut request = self.request(id, &lease, &prompt).await?;
            let blocks = self.attachment_blocks(id, attachments).await?;
            if let Some(message) = request.messages.last_mut() {
                message.content.extend(blocks);
                message.content.extend(platform_files);
            }
            let response = self.chat(&lease, &request).await?;
            self.commit(id, &lease, prompt, response, completion).await
        }
        .await;
        if result.is_err() {
            // Preserve the original error if cleanup cannot reach the database.
            let _ = self.release(id, &lease).await;
        }
        result
    }

    async fn reserve(
        &self,
        id: ThreadId,
        expected_revision: Option<i64>,
        resumed_approval: Option<ApprovalId>,
    ) -> ConversationResult<Lease> {
        let deadline = tokio::time::Instant::now() + PROVIDER_TIMEOUT;
        let token = Uuid::new_v4().to_string();
        let approval_id = resumed_approval.map(|id| id.to_string());
        let revision = sqlx::query_scalar::<_, i64>(
            "UPDATE rf_ai_threads SET lease_token = ?, lease_until = unixepoch() + ?,
                 last_activity=unixepoch()
             WHERE id = ? AND namespace = ? AND owner = ? AND tenant IS ?
             AND (lease_token IS NULL OR lease_until <= unixepoch())
             AND (? IS NULL OR revision = ?)
             AND (
                 (? IS NULL AND NOT EXISTS (SELECT 1 FROM rf_ai_tool_approvals
                   WHERE thread_id = rf_ai_threads.id AND phase IN ('pending', 'executing', 'ready')))
                 OR EXISTS (SELECT 1 FROM rf_ai_tool_approvals
                   WHERE thread_id = rf_ai_threads.id AND id = ? AND phase = 'ready')
             )
             RETURNING revision",
        )
        .bind(&token)
        .bind(LEASE_SECONDS)
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(expected_revision)
        .bind(expected_revision)
        .bind(approval_id.as_deref())
        .bind(approval_id.as_deref())
        .fetch_optional(&self.conversations.store.pool)
        .await?;
        match revision {
            Some(revision) => Ok(Lease {
                token,
                revision,
                deadline,
            }),
            None => {
                let actual = self.thread(id).await?.revision;
                if expected_revision.is_some_and(|revision| revision != actual) {
                    Err(ConversationError::StaleTurn)
                } else if resumed_approval.is_none() && self.pending_approval(id).await?.is_some() {
                    Err(ConversationError::ApprovalPending)
                } else {
                    Err(ConversationError::Busy)
                }
            }
        }
    }

    async fn request(
        &self,
        id: ThreadId,
        lease: &Lease,
        prompt: &str,
    ) -> ConversationResult<ChatRequest> {
        let turns = sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT turns.prompt, turns.response, context.messages
             FROM rf_ai_turns AS turns
             JOIN rf_ai_threads AS threads ON threads.id = turns.thread_id
             LEFT JOIN rf_ai_tool_context AS context ON ? AND context.thread_id = turns.thread_id AND context.revision = turns.revision
             WHERE threads.id = ? AND threads.namespace = ? AND threads.owner = ?
               AND threads.tenant IS ? AND turns.revision <= ? ORDER BY turns.revision DESC LIMIT ?",
        )
        .bind(self.conversations.retain_tool_context)
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(lease.revision)
        .bind(CONTEXT_TURNS)
        .fetch_all(&self.conversations.store.pool)
        .await?;

        let mut request = ChatRequest::new(&self.conversations.model);
        request.system.clone_from(&self.conversations.system);
        for (prompt, response, context) in turns.into_iter().rev() {
            request.messages.push(Message::user(prompt));
            if let Some(context) = context {
                request
                    .messages
                    .extend(serde_json::from_str::<Vec<Message>>(&context)?);
            } else {
                let response: ChatResponse = serde_json::from_str(&response)?;
                request
                    .messages
                    .push(Message::with_blocks(Role::Assistant, response.content));
            }
        }
        request.messages.push(Message::user(prompt));
        Ok(request)
    }

    async fn chat(&self, lease: &Lease, request: &ChatRequest) -> ConversationResult<ChatResponse> {
        if tokio::time::Instant::now() >= lease.deadline {
            return Err(ConversationError::Timeout);
        }
        tokio::time::timeout_at(lease.deadline, self.conversations.provider.chat(request))
            .await
            .map_err(|_| ConversationError::Timeout)?
            .map_err(ConversationError::Provider)
    }

    async fn commit(
        &self,
        id: ThreadId,
        lease: &Lease,
        prompt: String,
        response: ChatResponse,
        completion: TurnCompletion<'_>,
    ) -> ConversationResult<ConversationTurn> {
        if response.role != Role::Assistant
            || response.stopped_for_tools()
            || response.text().trim().is_empty()
            || !response
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. }))
        {
            return Err(ConversationError::InvalidResponse);
        }

        let encoded = serde_json::to_string(&response)?;
        let mut tx = self.conversations.store.pool.begin().await?;
        let revision = sqlx::query_scalar::<_, i64>(
            "UPDATE rf_ai_threads SET revision = revision + 1, lease_token = NULL, lease_until = NULL, last_activity=unixepoch()
             WHERE id = ? AND namespace = ? AND owner = ? AND tenant IS ? AND revision = ?
             AND lease_token = ? AND lease_until > unixepoch() RETURNING revision",
        )
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(lease.revision)
        .bind(&lease.token)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ConversationError::StaleTurn)?;
        sqlx::query(
            "INSERT INTO rf_ai_turns (thread_id, revision, prompt, response) VALUES (?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(revision)
        .bind(&prompt)
        .bind(encoded)
        .execute(&mut *tx)
        .await?;
        match completion {
            TurnCompletion::Plain => {}
            TurnCompletion::Agent {
                context,
                key,
                attachments,
            } => {
                if let Some(messages) = context {
                    sqlx::query("INSERT INTO rf_ai_tool_context(thread_id,revision,messages) VALUES (?,?,?)")
                        .bind(id.to_string()).bind(revision).bind(messages).execute(&mut *tx).await?;
                }
                if let Some(key) = key {
                    sqlx::query(
                        "INSERT INTO rf_ai_turn_keys(thread_id,key,revision) VALUES (?,?,?)",
                    )
                    .bind(id.to_string())
                    .bind(key)
                    .bind(revision)
                    .execute(&mut *tx)
                    .await?;
                    if !attachments.is_empty() {
                        sqlx::query(
                            "INSERT INTO rf_ai_turn_attachment_keys(thread_id,revision,ids) VALUES (?,?,?)",
                        )
                        .bind(id.to_string())
                        .bind(revision)
                        .bind(serde_json::to_string(attachments)?)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
            }
            TurnCompletion::Approval(approval_id) => {
                let count = sqlx::query(
                    "UPDATE rf_ai_tool_approvals SET phase = 'completed',
                     provider_config=json_remove(provider_config, '$.prompt_attachments')
                     WHERE id = ? AND thread_id = ? AND base_revision = ? AND phase = 'ready'",
                )
                .bind(approval_id.to_string())
                .bind(id.to_string())
                .bind(lease.revision)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if count != 1 {
                    return Err(ConversationError::StaleTurn);
                }
            }
            TurnCompletion::Webhook { job_id, job_token } => {
                converse::save_reply(&mut tx, job_id, job_token, &response.text()).await?;
            }
        }
        tx.commit().await?;

        Ok(ConversationTurn {
            revision,
            prompt,
            response,
        })
    }

    async fn release(&self, id: ThreadId, lease: &Lease) -> ConversationResult<()> {
        sqlx::query(
            "UPDATE rf_ai_threads SET lease_token = NULL, lease_until = NULL
             WHERE id = ? AND namespace = ? AND owner = ? AND tenant IS ? AND lease_token = ?",
        )
        .bind(id.to_string())
        .bind(&self.conversations.namespace)
        .bind(&self.owner)
        .bind(self.tenant.as_deref())
        .bind(&lease.token)
        .execute(&self.conversations.store.pool)
        .await?;
        Ok(())
    }
}

fn valid_turn_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

enum TurnCompletion<'a> {
    Plain,
    Agent {
        context: Option<String>,
        key: Option<&'a str>,
        attachments: &'a [Uuid],
    },
    Approval(ApprovalId),
    Webhook {
        job_id: &'a str,
        job_token: &'a str,
    },
}

struct Lease {
    token: String,
    revision: i64,
    deadline: tokio::time::Instant,
}

fn decode_turns(turns: Vec<(i64, String, String)>) -> ConversationResult<Vec<ConversationTurn>> {
    turns
        .into_iter()
        .map(|(revision, prompt, response)| {
            Ok(ConversationTurn {
                revision,
                prompt,
                response: serde_json::from_str(&response)?,
            })
        })
        .collect()
}
