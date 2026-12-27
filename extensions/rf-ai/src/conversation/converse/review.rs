//! Authenticated HTTP endpoints for durable human tool review in web chat.

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;

use super::{
    adapter_status, ChatProvider, ConversationError, Conversations, WebChat, WebhookAdapter,
};
use crate::{Agent, ApprovalDecision, ApprovalId, ConversationResult, ThreadId, UserConversations};

struct Review<P> {
    conversations: Conversations<P>,
    auth: WebChat,
}

impl<P: ChatProvider> Review<P> {
    async fn viewer(&self, headers: &HeaderMap) -> Result<UserConversations<'_, P>, StatusCode> {
        let principal = self
            .auth
            .status_principal(headers)
            .await
            .map_err(adapter_status)?;
        self.conversations
            .for_tenant(principal.tenant, principal.owner)
            .map_err(|_| StatusCode::UNAUTHORIZED)
    }
}

impl WebChat {
    /// Mount live agent chat at an application-selected prefix. The same
    /// authenticated tenant and owner scope governs thread creation, history
    /// and POST /threads/{id}/stream. Registered tools run immediately.
    pub fn streaming_router<P: ChatProvider + 'static>(
        self,
        conversations: Conversations<Agent<P>>,
    ) -> Router {
        Router::new()
            .route("/threads", get(threads::<Agent<P>>).post(start::<Agent<P>>))
            .route("/threads/{id}", get(thread::<Agent<P>>))
            .route("/threads/{id}/turns", get(history::<Agent<P>>))
            .route(
                "/threads/{id}/attachments",
                get(attachments::<Agent<P>>)
                    .post(upload::<Agent<P>>)
                    .layer(DefaultBodyLimit::max(
                        crate::conversation::attachments::MAX_ATTACHMENT_BYTES + 65_536,
                    )),
            )
            .route(
                "/threads/{id}/attachments/{attachment}",
                get(download::<Agent<P>>).delete(remove_attachment::<Agent<P>>),
            )
            .route("/threads/{id}/stream", post(stream::<P>))
            .route("/threads/{id}/events", get(replay::<Agent<P>>))
            .layer(DefaultBodyLimit::max(65_536))
            .with_state(Arc::new(Review {
                conversations,
                auth: self,
            }))
    }

    /// Mount authenticated conversation and tool approval endpoints at the
    /// caller's chosen Axum prefix. Obtain identity through the same callback
    /// used by the webhook adapter, with application-wide session security.
    pub fn review_router<P: ChatProvider + 'static>(
        self,
        conversations: Conversations<P>,
    ) -> Router {
        Router::new()
            .route("/threads", get(threads::<P>).post(start::<P>))
            .route("/threads/{id}", get(thread::<P>))
            .route("/threads/{id}/turns", get(history::<P>).post(turn::<P>))
            .route(
                "/threads/{id}/attachments",
                get(attachments::<P>)
                    .post(upload::<P>)
                    .layer(DefaultBodyLimit::max(
                        crate::conversation::attachments::MAX_ATTACHMENT_BYTES + 65_536,
                    )),
            )
            .route(
                "/threads/{id}/attachments/{attachment}",
                get(download::<P>).delete(remove_attachment::<P>),
            )
            .route("/threads/{id}/approval", get(pending::<P>))
            .route(
                "/threads/{id}/approvals/{approval}/decision",
                post(decide::<P>),
            )
            .route(
                "/threads/{id}/approvals/{approval}/resume",
                post(resume::<P>),
            )
            .layer(DefaultBodyLimit::max(65_536))
            .with_state(Arc::new(Review {
                conversations,
                auth: self,
            }))
    }
}

type Shared<P> = State<Arc<Review<P>>>;

#[derive(Deserialize)]
struct ThreadQuery {
    before: Option<ThreadId>,
    limit: Option<u16>,
}

async fn threads<P: ChatProvider>(
    State(state): Shared<P>,
    headers: HeaderMap,
    Query(query): Query<ThreadQuery>,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(
        viewer
            .threads(query.before, query.limit.unwrap_or(20))
            .await,
        StatusCode::OK,
    )
}

async fn start<P: ChatProvider>(State(state): Shared<P>, headers: HeaderMap) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.start().await, StatusCode::CREATED)
}

async fn thread<P: ChatProvider>(
    State(state): Shared<P>,
    Path(id): Path<ThreadId>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.thread(id).await, StatusCode::OK)
}

#[derive(Deserialize)]
struct History {
    #[serde(default)]
    after: i64,
}

async fn history<P: ChatProvider>(
    State(state): Shared<P>,
    Path(id): Path<ThreadId>,
    Query(query): Query<History>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.history(id, query.after.max(0)).await, StatusCode::OK)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    revision: i64,
    prompt: String,
    #[serde(default)]
    attachments: Vec<uuid::Uuid>,
}

async fn turn<P: ChatProvider>(
    State(state): Shared<P>,
    Path(id): Path<ThreadId>,
    headers: HeaderMap,
    Json(turn): Json<Turn>,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    if turn.revision < 0 || turn.prompt.len() > 32_768 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    result(
        viewer
            .request_turn_with_attachments(id, turn.revision, turn.prompt, &turn.attachments)
            .await,
        StatusCode::OK,
    )
}

async fn attachments<P: ChatProvider>(
    State(state): Shared<P>,
    Path(thread): Path<ThreadId>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.list_attachments(thread).await, StatusCode::OK)
}

async fn upload<P: ChatProvider>(
    State(state): Shared<P>,
    Path(thread): Path<ThreadId>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    if let Err(error) = viewer.thread(thread).await {
        return result::<crate::Thread>(Err(error), StatusCode::OK);
    }
    let (name, media_type, data) = match read_upload(form).await {
        Ok(upload) => upload,
        Err(status) => return status.into_response(),
    };
    result(
        viewer
            .upload_attachment(thread, &name, &media_type, &data)
            .await,
        StatusCode::CREATED,
    )
}

pub(super) async fn read_upload(
    mut form: Multipart,
) -> Result<(String, String, axum::body::Bytes), StatusCode> {
    let field = form
        .next_field()
        .await
        .map_err(|error| error.status())?
        .filter(|field| field.name() == Some("file"))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let name = field.file_name().ok_or(StatusCode::BAD_REQUEST)?.to_owned();
    let media_type = field
        .content_type()
        .ok_or(StatusCode::BAD_REQUEST)?
        .to_owned();
    let bytes = field.bytes().await.map_err(|error| error.status())?;
    if form
        .next_field()
        .await
        .map_err(|error| error.status())?
        .is_some()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((name, media_type, bytes))
}

async fn download<P: ChatProvider>(
    State(state): Shared<P>,
    Path((thread, attachment)): Path<(ThreadId, uuid::Uuid)>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    download_response(viewer.attachment(thread, attachment).await)
}

pub(super) fn download_response(
    value: ConversationResult<(crate::Attachment, Vec<u8>)>,
) -> Response {
    match value {
        Ok((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, "attachment"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CACHE_CONTROL, "private, no-store"),
            ],
            bytes,
        )
            .into_response(),
        Err(error) => result::<crate::Attachment>(Err(error), StatusCode::OK),
    }
}

async fn remove_attachment<P: ChatProvider>(
    State(state): Shared<P>,
    Path((thread, attachment)): Path<(ThreadId, uuid::Uuid)>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    match viewer.delete_attachment(thread, attachment).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => result::<crate::Attachment>(Err(error), StatusCode::OK),
    }
}

async fn stream<P: ChatProvider + 'static>(
    State(state): Shared<Agent<P>>,
    Path(id): Path<ThreadId>,
    headers: HeaderMap,
    Json(turn): Json<Turn>,
) -> Response {
    let principal = match state.auth.status_principal(&headers).await {
        Ok(principal) => principal,
        Err(error) => return adapter_status(error).into_response(),
    };
    if turn.revision < 0
        || turn.prompt.len() > 32_768
        || turn.prompt.trim().is_empty()
        || turn.attachments.len() > 4
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let key = match headers.get("idempotency-key") {
        Some(value) => match value.to_str() {
            Ok(key) if super::super::valid_turn_key(key) => Some(key.to_owned()),
            _ => return StatusCode::BAD_REQUEST.into_response(),
        },
        None => None,
    };
    let viewer = match state
        .conversations
        .for_tenant(&principal.tenant, &principal.owner)
    {
        Ok(viewer) => viewer,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };
    match viewer.thread(id).await {
        Ok(thread) if thread.revision == turn.revision || key.is_some() => {}
        Ok(_) => return StatusCode::CONFLICT.into_response(),
        Err(ConversationError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let (mut sender, receiver) = futures::channel::mpsc::channel(16);
    tokio::spawn(async move {
        let Ok(viewer) = state
            .conversations
            .for_tenant(principal.tenant, principal.owner)
        else {
            return;
        };
        let outcome = viewer
            .send_idempotent_with_attachments_and_events(
                id,
                turn.revision,
                turn.prompt,
                key.as_deref(),
                &turn.attachments,
                |event| {
                    let mut sender = sender.clone();
                    async move {
                        if let Ok(event) = Event::default().event("progress").json_data(event) {
                            // A disconnected client can recover the committed turn through history.
                            let _ = sender.send(event).await;
                        }
                        Ok(())
                    }
                },
            )
            .await;
        let event = match outcome {
            Ok(turn) => Event::default()
                .event("commit")
                .id(turn.revision.to_string())
                .json_data(serde_json::json!({"revision":turn.revision})),
            Err(error) => {
                let code = match error {
                    ConversationError::StaleTurn
                    | ConversationError::Busy
                    | ConversationError::ApprovalPending => "conflict",
                    ConversationError::Timeout => "timeout",
                    ConversationError::NotFound
                    | ConversationError::InvalidAttachment
                    | ConversationError::AttachmentLimit => "invalid_attachment",
                    _ => "turn_failed",
                };
                Event::default()
                    .event("error")
                    .json_data(serde_json::json!({"code":code}))
            }
        };
        if let Ok(event) = event {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), sender.send(event)).await;
        }
    });
    (
        [(header::CACHE_CONTROL, "private, no-store")],
        Sse::new(receiver.map(Ok::<_, std::convert::Infallible>)).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

async fn replay<P: ChatProvider>(
    State(state): Shared<P>,
    Path(id): Path<ThreadId>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    let after = match headers.get("last-event-id") {
        None => 0,
        Some(value) => match value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
        {
            Some(value) if value >= 0 => value,
            _ => return StatusCode::BAD_REQUEST.into_response(),
        },
    };
    let turns = match viewer.history(id, after).await {
        Ok(turns) => turns,
        Err(ConversationError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let events = turns.into_iter().map(|turn| {
        Event::default()
            .event("commit")
            .id(turn.revision.to_string())
            .json_data(turn)
    });
    (
        [(header::CACHE_CONTROL, "private, no-store")],
        Sse::new(futures::stream::iter(events)),
    )
        .into_response()
}

async fn pending<P: ChatProvider>(
    State(state): Shared<P>,
    Path(id): Path<ThreadId>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.pending_approval(id).await, StatusCode::OK)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    decision: ApprovalDecision,
}

async fn decide<P: ChatProvider>(
    State(state): Shared<P>,
    Path((id, approval)): Path<(ThreadId, ApprovalId)>,
    headers: HeaderMap,
    Json(decision): Json<Decision>,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(
        viewer.decide_tool(id, approval, decision.decision).await,
        StatusCode::OK,
    )
}

async fn resume<P: ChatProvider>(
    State(state): Shared<P>,
    Path((id, approval)): Path<(ThreadId, ApprovalId)>,
    headers: HeaderMap,
) -> Response {
    let viewer = match state.viewer(&headers).await {
        Ok(viewer) => viewer,
        Err(status) => return status.into_response(),
    };
    result(viewer.resume_tool(id, approval).await, StatusCode::OK)
}

pub(super) fn result<T: serde::Serialize>(
    value: ConversationResult<T>,
    success: StatusCode,
) -> Response {
    match value {
        Ok(value) => (success, [(header::CACHE_CONTROL, "no-store")], Json(value)).into_response(),
        Err(error) => {
            let status = match error {
                ConversationError::NotFound => StatusCode::NOT_FOUND,
                ConversationError::EmptyPrompt
                | ConversationError::InvalidScope
                | ConversationError::InvalidAttachment => StatusCode::BAD_REQUEST,
                ConversationError::AttachmentLimit => StatusCode::PAYLOAD_TOO_LARGE,
                ConversationError::Busy
                | ConversationError::ApprovalPending
                | ConversationError::StaleTurn
                | ConversationError::ApprovalAlreadyDecided
                | ConversationError::ApprovalNotReady
                | ConversationError::ToolUnavailable => StatusCode::CONFLICT,
                ConversationError::Provider(_) | ConversationError::InvalidResponse => {
                    StatusCode::BAD_GATEWAY
                }
                ConversationError::Timeout | ConversationError::ToolTimeout => {
                    StatusCode::GATEWAY_TIMEOUT
                }
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            (
                status,
                [(header::CACHE_CONTROL, "no-store")],
                error.to_string(),
            )
                .into_response()
        }
    }
}
