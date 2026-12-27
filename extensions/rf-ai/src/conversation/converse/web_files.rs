//! Authenticated staging for the durable WebChat queue.

use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{adapter_status, queue, review, BindingKey, ChatProvider, Converse};
use crate::{ThreadId, UserConversations};

type Shared = State<Arc<Converse>>;
type Viewer<'a> = UserConversations<'a, Arc<dyn ChatProvider>>;

pub(super) fn routes() -> Router<Arc<Converse>> {
    Router::new()
        .route("/converse/{bot}/{connection}/threads", get(threads))
        .route(
            "/converse/{bot}/{connection}/threads/{key}/attachments",
            get(list).post(upload).layer(DefaultBodyLimit::max(
                crate::conversation::attachments::MAX_ATTACHMENT_BYTES + 65_536,
            )),
        )
        .route(
            "/converse/{bot}/{connection}/threads/{key}/attachments/{id}",
            get(download).delete(remove),
        )
}

#[derive(Deserialize)]
struct ThreadQuery {
    before: Option<String>,
    limit: Option<u16>,
}

#[derive(Serialize)]
struct Thread {
    id: String,
    revision: i64,
}

async fn threads(
    State(service): Shared,
    Path((bot, connection)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<ThreadQuery>,
) -> Response {
    let route = (bot, connection);
    let Some(binding) = service.bindings.get(&route) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let principal = match binding.connection.status_principal(&headers).await {
        Ok(principal) => principal,
        Err(error) => return adapter_status(error).into_response(),
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit)
        || query.before.as_ref().is_some_and(|key| {
            key.trim().is_empty() || key.len() > 512 || key.chars().any(char::is_control)
        })
    {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let cursor = if let Some(before) = query.before {
        match sqlx::query_scalar::<_, i64>(
            "SELECT t.rowid FROM rf_converse_threads mapping
             JOIN rf_ai_threads t ON t.id=mapping.thread_id
             WHERE mapping.bot=? AND mapping.connection=? AND mapping.tenant=? AND mapping.owner=?
               AND mapping.thread_key=?",
        )
        .bind(&route.0)
        .bind(&route.1)
        .bind(&principal.tenant)
        .bind(&principal.owner)
        .bind(before)
        .fetch_optional(&service.store.pool)
        .await
        {
            Ok(Some(cursor)) => Some(cursor),
            Ok(None) => return StatusCode::NOT_FOUND.into_response(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    } else {
        None
    };
    let result = sqlx::query_as::<_, (String, i64)>(
        "SELECT mapping.thread_key,t.revision FROM rf_converse_threads mapping
         JOIN rf_ai_threads t ON t.id=mapping.thread_id
         WHERE mapping.bot=? AND mapping.connection=? AND mapping.tenant=? AND mapping.owner=?
           AND (? IS NULL OR t.rowid<?)
         ORDER BY t.rowid DESC LIMIT ?",
    )
    .bind(&route.0)
    .bind(&route.1)
    .bind(&principal.tenant)
    .bind(&principal.owner)
    .bind(cursor)
    .bind(cursor)
    .bind(i64::from(limit) + 1)
    .fetch_all(&service.store.pool)
    .await;
    let Ok(result) = result else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let has_more = result.len() > usize::from(limit);
    let threads = result
        .into_iter()
        .take(usize::from(limit))
        .map(|(id, revision)| Thread { id, revision })
        .collect::<Vec<_>>();
    let before = threads.last().filter(|_| has_more).map(|thread| &thread.id);
    (
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(serde_json::json!({
            "threads":threads, "before":before,
        })),
    )
        .into_response()
}

async fn viewer<'a>(
    service: &'a Converse,
    route: &BindingKey,
    key: &str,
    headers: &HeaderMap,
    create: bool,
) -> Result<(Viewer<'a>, ThreadId), StatusCode> {
    if key.trim().is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let binding = service.bindings.get(route).ok_or(StatusCode::NOT_FOUND)?;
    let principal = binding
        .connection
        .status_principal(headers)
        .await
        .map_err(adapter_status)?;
    let mut tx = if create {
        service.store.pool.begin_with("BEGIN IMMEDIATE").await
    } else {
        service.store.pool.begin().await
    }
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let internal = queue::thread_mapping(&mut tx, route, &principal, key, create)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    tx.commit()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let id = internal
        .parse()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let viewer = binding
        .bot
        .for_tenant(principal.tenant, principal.owner)
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    Ok((viewer, id))
}

async fn list(
    State(service): Shared,
    Path((bot, connection, key)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let (viewer, thread) = match viewer(&service, &(bot, connection), &key, &headers, false).await {
        Ok(scoped) => scoped,
        Err(status) => return status.into_response(),
    };
    review::result(viewer.list_attachments(thread).await, StatusCode::OK)
}

async fn upload(
    State(service): Shared,
    Path((bot, connection, key)): Path<(String, String, String)>,
    headers: HeaderMap,
    form: Multipart,
) -> Response {
    let route = (bot, connection);
    let (viewer, thread) = match viewer(&service, &route, &key, &headers, true).await {
        Ok(scoped) => scoped,
        Err(status) => return status.into_response(),
    };
    let (name, media_type, bytes) = match review::read_upload(form).await {
        Ok(upload) => upload,
        Err(status) => return status.into_response(),
    };
    review::result(
        viewer
            .upload_attachment(thread, &name, &media_type, &bytes)
            .await,
        StatusCode::CREATED,
    )
}

async fn download(
    State(service): Shared,
    Path((bot, connection, key, id)): Path<(String, String, String, Uuid)>,
    headers: HeaderMap,
) -> Response {
    let (viewer, thread) = match viewer(&service, &(bot, connection), &key, &headers, false).await {
        Ok(scoped) => scoped,
        Err(status) => return status.into_response(),
    };
    review::download_response(viewer.attachment(thread, id).await)
}

async fn remove(
    State(service): Shared,
    Path((bot, connection, key, id)): Path<(String, String, String, Uuid)>,
    headers: HeaderMap,
) -> Response {
    let (viewer, thread) = match viewer(&service, &(bot, connection), &key, &headers, false).await {
        Ok(scoped) => scoped,
        Err(status) => return status.into_response(),
    };
    match viewer.delete_attachment(thread, id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => review::result::<crate::Attachment>(Err(error), StatusCode::OK),
    }
}
