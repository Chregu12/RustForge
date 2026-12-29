use std::{sync::Arc, time::Duration};

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rf_ai::converse::{WebChat, WebhookAdapter};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::configure::read_only_pool;

pub fn router(live: bool) -> Router {
    let script = if live {
        include_str!("live.js")
    } else {
        include_str!("chat.js")
    };
    script_router(script)
}

pub fn review_router() -> Router {
    script_router(include_str!("review.js"))
}

fn script_router(script: &'static str) -> Router {
    Router::new()
        .route("/", get(|| async {
            (
                [
                    (header::CONTENT_SECURITY_POLICY, "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                Html(include_str!("chat.html")),
            )
        }))
        .route("/chat-common.js", get(|| async {
            (
                [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
                include_str!("chat-common.js"),
            )
        }))
        .route("/chat.js", get(move || async move {
            (
                [(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")],
                script,
            )
        }))
}

struct History {
    auth: WebChat,
    pool: SqlitePool,
}

#[derive(Deserialize)]
struct HistoryQuery {
    before: Option<i64>,
}

#[derive(Serialize)]
struct QueuedTurn {
    sequence: i64,
    prompt: String,
    reply: String,
}

pub fn history_router(auth: WebChat) -> Router {
    Router::new()
        .route("/web/threads/{key}/turns", get(history))
        .with_state(Arc::new(History {
            auth,
            pool: read_only_pool(),
        }))
}

async fn history(
    State(history): State<Arc<History>>,
    Path(key): Path<String>,
    Query(query): Query<HistoryQuery>,
    headers: HeaderMap,
) -> Response {
    let Ok(principal) = history.auth.status_principal(&headers).await else {
        return no_store(StatusCode::UNAUTHORIZED.into_response());
    };
    if key.trim().is_empty()
        || key.len() > 128
        || key.chars().any(char::is_control)
        || query.before.is_some_and(|before| before <= 0)
    {
        return no_store(StatusCode::BAD_REQUEST.into_response());
    }
    let rows = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_as::<_, (i64, String, String)>(
            "SELECT turns.revision,turns.prompt,turns.response
         FROM rf_converse_threads AS mapping
         JOIN rf_ai_threads AS threads ON threads.id=mapping.thread_id
            AND threads.namespace='converse/assistant/web'
            AND threads.tenant=mapping.tenant AND threads.owner=mapping.owner
         JOIN rf_ai_turns AS turns ON turns.thread_id=threads.id
         WHERE mapping.bot='assistant' AND mapping.connection='web'
           AND mapping.tenant=? AND mapping.owner=? AND mapping.thread_key=?
           AND turns.revision < ?
         ORDER BY turns.revision DESC LIMIT 101",
        )
        .bind(principal.tenant)
        .bind(principal.owner)
        .bind(key)
        .bind(query.before.unwrap_or(i64::MAX))
        .fetch_all(&history.pool),
    )
    .await;
    let Ok(Ok(mut rows)) = rows else {
        return no_store(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let has_more = rows.len() > 100;
    rows.truncate(100);
    let turns: serde_json::Result<Vec<_>> = rows
        .into_iter()
        .rev()
        .map(|(sequence, prompt, response)| {
            let response = serde_json::from_str::<rf_ai::ChatResponse>(&response)?;
            Ok(QueuedTurn {
                sequence,
                prompt,
                reply: response.text(),
            })
        })
        .collect();
    let Ok(turns) = turns else {
        return no_store(StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    no_store(
        Json(serde_json::json!({
            "turns":turns,
            "has_older":has_more
        }))
        .into_response(),
    )
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    response
}
