//! SQLite storage for authenticated MCP sessions and response cursors.

use super::sessions::{reply_data, session_header, stream_reply};
use crate::{JsonRpcRequest, JsonRpcResponse, McpServer};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use sqlx::SqlitePool;
use std::time::Duration;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct Durable(pub(super) SqlitePool);

impl Durable {
    pub(super) async fn initialize(&self) -> Result<(), sqlx::Error> {
        sqlx::query("CREATE TABLE IF NOT EXISTS rf_mcp_sse_sessions (id TEXT PRIMARY KEY, principal TEXT NOT NULL, version TEXT NOT NULL, expires INTEGER NOT NULL)").execute(&self.0).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS rf_mcp_sse_replies (session TEXT NOT NULL, stream TEXT NOT NULL, request TEXT NOT NULL, deadline INTEGER NOT NULL, response TEXT, PRIMARY KEY (session,stream), UNIQUE(session,request))").execute(&self.0).await?;
        Ok(())
    }

    async fn authorize(
        &self,
        headers: &HeaderMap,
        principal: &str,
    ) -> Result<(String, String), StatusCode> {
        let id = session_header(headers)?;
        let version = sqlx::query_scalar::<_,String>("UPDATE rf_mcp_sse_sessions SET expires=unixepoch()+900 WHERE id=? AND principal=? AND expires>unixepoch() RETURNING version")
            .bind(id).bind(principal).fetch_optional(&self.0).await.map_err(unavailable)?.ok_or(StatusCode::NOT_FOUND)?;
        if headers
            .get("mcp-protocol-version")
            .is_some_and(|header| header.to_str().ok() != Some(&version))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok((id.to_owned(), version))
    }

    pub(super) async fn dispatch(
        &self,
        server: McpServer,
        headers: &HeaderMap,
        principal: String,
        request: JsonRpcRequest,
        events: bool,
    ) -> Result<Response, StatusCode> {
        if request.method == "initialize" && !headers.contains_key("mcp-session-id") {
            let reply = server
                .dispatch(request)
                .await
                .ok_or(StatusCode::BAD_REQUEST)?;
            let Some(version) = reply
                .result
                .as_ref()
                .and_then(|response| response["protocolVersion"].as_str())
            else {
                return Ok(Json(reply).into_response());
            };
            let mut tx = self
                .0
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(unavailable)?;
            sqlx::query("DELETE FROM rf_mcp_sse_sessions WHERE expires<=unixepoch()")
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
            sqlx::query("DELETE FROM rf_mcp_sse_replies WHERE NOT EXISTS (SELECT 1 FROM rf_mcp_sse_sessions s WHERE s.id=session)").execute(&mut *tx).await.map_err(unavailable)?;
            let id = Uuid::new_v4().to_string();
            let result=sqlx::query("INSERT INTO rf_mcp_sse_sessions SELECT ?,?,?,unixepoch()+900 WHERE (SELECT count(*) FROM rf_mcp_sse_sessions)<32")
                .bind(&id).bind(principal).bind(version).execute(&mut *tx).await.map_err(unavailable)?;
            tx.commit().await.map_err(unavailable)?;
            if result.rows_affected() == 0 {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            return Ok((
                [(header::CACHE_CONTROL, "private, no-store")],
                [("mcp-session-id", id)],
                Json(reply),
            )
                .into_response());
        }
        let (session, version) = self.authorize(headers, &principal).await?;
        if request.method == "initialize" {
            return Err(StatusCode::BAD_REQUEST);
        }
        let Some(id) = request.id.as_ref() else {
            return Ok(StatusCode::ACCEPTED.into_response());
        };
        if !events {
            return Err(StatusCode::NOT_ACCEPTABLE);
        }
        if !id.is_i64() && !id.is_u64() && id.as_str().is_none_or(|key| key.len() > 256) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let id = id.to_string();
        let stream = Uuid::new_v4();
        let mut tx = self
            .0
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(unavailable)?;
        let present = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM rf_mcp_sse_replies WHERE session=? AND request=?)",
        )
        .bind(&session)
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if present != 0 {
            return Err(StatusCode::CONFLICT);
        }
        sqlx::query("DELETE FROM rf_mcp_sse_replies WHERE session=? AND stream IN (SELECT stream FROM rf_mcp_sse_replies WHERE session=? AND (response IS NOT NULL OR deadline<=unixepoch()) ORDER BY deadline LIMIT max((SELECT count(*) FROM rf_mcp_sse_replies WHERE session=?)-7,0))")
            .bind(&session).bind(&session).bind(&session).execute(&mut *tx).await.map_err(unavailable)?;
        let inserted=sqlx::query("INSERT INTO rf_mcp_sse_replies SELECT ?,?,?,unixepoch()+?,NULL WHERE (SELECT count(*) FROM rf_mcp_sse_replies WHERE session=?)<8 AND EXISTS(SELECT 1 FROM rf_mcp_sse_sessions WHERE id=?)")
            .bind(&session).bind(stream.to_string()).bind(&id).bind(i64::try_from(server.timeout_seconds().saturating_add(5)).unwrap_or(i64::MAX/2)).bind(&session).bind(&session)
            .execute(&mut *tx).await.map_err(unavailable)?;
        if inserted.rows_affected() == 0 {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        tx.commit().await.map_err(unavailable)?;
        let db = self.clone();
        let sid = session.clone();
        tokio::spawn(async move {
            let data = reply_data(server, request).await;
            let _=sqlx::query("UPDATE rf_mcp_sse_replies SET response=? WHERE session=? AND stream=? AND deadline>unixepoch()")
                .bind(data).bind(sid).bind(stream.to_string()).execute(&db.0).await;
        });
        Ok(self.events(session, stream, version.as_str() >= "2025-11-25"))
    }

    fn events(&self, session: String, stream: Uuid, prime: bool) -> Response {
        let db = self.clone();
        stream_reply(
            stream,
            async move {
                loop {
                    let row=sqlx::query_as::<_,(String,Option<String>,bool)>("SELECT request,response,deadline<=unixepoch() FROM rf_mcp_sse_replies WHERE session=? AND stream=?")
                    .bind(&session).bind(stream.to_string()).fetch_optional(&db.0).await.ok()??;
                    if let Some(data) = row.1 {
                        return Some(data);
                    }
                    if row.2 {
                        return serde_json::to_string(&JsonRpcResponse::error(
                            serde_json::from_str(&row.0).ok(),
                            -32000,
                            "Tool outcome unavailable; request was not replayed",
                        ))
                        .ok();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            prime,
        )
    }

    pub(super) async fn resume(
        &self,
        headers: &HeaderMap,
        principal: &str,
    ) -> Result<Response, StatusCode> {
        let (session, _) = self.authorize(headers, principal).await?;
        let cursor = headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .ok_or(StatusCode::METHOD_NOT_ALLOWED)?;
        let (stream, position) = cursor.split_once(':').ok_or(StatusCode::BAD_REQUEST)?;
        let stream = Uuid::parse_str(stream).map_err(|_| StatusCode::BAD_REQUEST)?;
        let ready=sqlx::query_scalar::<_,bool>("SELECT response IS NOT NULL OR deadline<=unixepoch() FROM rf_mcp_sse_replies WHERE session=? AND stream=?")
            .bind(&session).bind(stream.to_string()).fetch_optional(&self.0).await.map_err(unavailable)?.ok_or(StatusCode::NOT_FOUND)?;
        match position {
            "0" => Ok(self.events(session, stream, false)),
            "1" if ready => Ok((
                [
                    (header::CONTENT_TYPE, "text/event-stream"),
                    (header::CACHE_CONTROL, "private, no-store"),
                ],
                "",
            )
                .into_response()),
            _ => Err(StatusCode::BAD_REQUEST),
        }
    }

    pub(super) async fn close(
        &self,
        headers: &HeaderMap,
        principal: &str,
    ) -> Result<Response, StatusCode> {
        let (session, _) = self.authorize(headers, principal).await?;
        let mut tx = self.0.begin().await.map_err(unavailable)?;
        sqlx::query("DELETE FROM rf_mcp_sse_sessions WHERE id=?")
            .bind(&session)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        sqlx::query("DELETE FROM rf_mcp_sse_replies WHERE session=?")
            .bind(&session)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(StatusCode::NO_CONTENT.into_response())
    }
}

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}
