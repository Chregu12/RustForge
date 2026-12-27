//! Authenticated, bounded in-process Streamable HTTP session and replay state.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode, Uri},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures::{stream, StreamExt};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use super::{validate_envelope, HttpOptions};
use crate::{JsonRpcRequest, JsonRpcResponse, McpServer};

const MAX_SESSIONS: usize = 32;
const MAX_STREAMS: usize = 8;
const SESSION_IDLE: Duration = Duration::from_secs(900);
const MAX_REPLY_BYTES: usize = 524_288;

type Auth = dyn Fn(&HeaderMap) -> Option<String> + Send + Sync;

#[derive(Clone)]
pub(super) struct Sessions {
    authenticate: Arc<Auth>,
    active: Arc<Mutex<HashMap<String, Session>>>,
    #[cfg(feature = "diagnostics")]
    durable: Option<super::durable::Durable>,
}

struct Session {
    principal: String,
    version: String,
    touched: Instant,
    streams: HashMap<Uuid, Reply>,
}

struct Reply {
    request: Value,
    started: Instant,
    receiver: watch::Receiver<Option<Arc<str>>>,
}

impl Sessions {
    pub(super) fn new(
        principal: impl Fn(&HeaderMap) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            authenticate: Arc::new(principal),
            active: Arc::default(),
            #[cfg(feature = "diagnostics")]
            durable: None,
        }
    }

    #[cfg(feature = "diagnostics")]
    pub(super) fn with_storage(mut self, store: super::durable::Durable) -> Self {
        self.durable = Some(store);
        self
    }

    fn principal(
        &self,
        headers: &HeaderMap,
        binding: Option<String>,
    ) -> Result<String, StatusCode> {
        let identity = (self.authenticate)(headers)
            .filter(|identity| {
                !identity.is_empty()
                    && identity.len() <= 512
                    && !identity.chars().any(char::is_control)
            })
            .ok_or(StatusCode::UNAUTHORIZED)?;
        match binding {
            Some(grant) => serde_json::to_string(&(identity, grant))
                .map(|binding| format!("\0mcp-access:{binding}"))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR),
            None => Ok(identity),
        }
    }

    fn find<'a>(
        active: &'a mut HashMap<String, Session>,
        headers: &HeaderMap,
        principal: &str,
    ) -> Result<&'a mut Session, StatusCode> {
        active.retain(|_, session| session.touched.elapsed() < SESSION_IDLE);
        let id = session_header(headers)?;
        let session = active
            .get_mut(id)
            .filter(|session| session.principal == principal)
            .ok_or(StatusCode::NOT_FOUND)?;
        if headers
            .get("mcp-protocol-version")
            .is_some_and(|value| value.to_str().ok() != Some(session.version.as_str()))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        session.touched = Instant::now();
        Ok(session)
    }

    pub(super) async fn dispatch(
        &self,
        server: McpServer,
        headers: &HeaderMap,
        request: JsonRpcRequest,
        events: bool,
        binding: Option<String>,
    ) -> Response {
        let principal = match self.principal(headers, binding) {
            Ok(value) => value,
            Err(status) => return status.into_response(),
        };
        #[cfg(feature = "diagnostics")]
        if let Some(store) = &self.durable {
            return store
                .dispatch(server, headers, principal, request, events)
                .await
                .unwrap_or_else(IntoResponse::into_response);
        }
        if request.method == "initialize" && !headers.contains_key("mcp-session-id") {
            let Some(reply) = server.dispatch(request).await else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let Some(version) = reply
                .result
                .as_ref()
                .and_then(|value| value["protocolVersion"].as_str())
            else {
                return ([(header::CACHE_CONTROL, "private, no-store")], Json(reply))
                    .into_response();
            };
            let mut active = self.active.lock().unwrap();
            active.retain(|_, session| session.touched.elapsed() < SESSION_IDLE);
            if active.len() >= MAX_SESSIONS {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            let id = Uuid::new_v4().to_string();
            active.insert(
                id.clone(),
                Session {
                    principal,
                    version: version.into(),
                    touched: Instant::now(),
                    streams: HashMap::new(),
                },
            );
            return (
                [(header::CACHE_CONTROL, "private, no-store")],
                [("mcp-session-id", id)],
                Json(reply),
            )
                .into_response();
        }

        let (stream_id, sender, receiver, prime) = {
            let mut active = self.active.lock().unwrap();
            let session = match Self::find(&mut active, headers, &principal) {
                Ok(session) => session,
                Err(status) => return status.into_response(),
            };
            if request.method == "initialize" {
                return StatusCode::BAD_REQUEST.into_response();
            }
            let Some(id) = &request.id else {
                return StatusCode::ACCEPTED.into_response();
            };
            if !events {
                return StatusCode::NOT_ACCEPTABLE.into_response();
            }
            if session.streams.values().any(|reply| &reply.request == id) {
                return StatusCode::CONFLICT.into_response();
            }
            if session.streams.len() >= MAX_STREAMS {
                let oldest = session
                    .streams
                    .iter()
                    .filter(|(_, reply)| reply.receiver.borrow().is_some())
                    .min_by_key(|(_, reply)| reply.started)
                    .map(|(id, _)| *id);
                let Some(oldest) = oldest else {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                };
                session.streams.remove(&oldest);
            }
            let stream_id = Uuid::new_v4();
            let (sender, receiver) = watch::channel(None);
            session.streams.insert(
                stream_id,
                Reply {
                    request: id.clone(),
                    started: Instant::now(),
                    receiver: receiver.clone(),
                },
            );
            (
                stream_id,
                sender,
                receiver,
                session.version.as_str() >= "2025-11-25",
            )
        };
        tokio::spawn(async move {
            let data = reply_data(server, request).await;
            sender.send_replace(Some(Arc::from(data)));
        });
        stream_reply(stream_id, receive(receiver), prime)
    }
}

pub(super) fn session_header(headers: &HeaderMap) -> Result<&str, StatusCode> {
    headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .ok_or(StatusCode::BAD_REQUEST)
}

async fn receive(mut receiver: watch::Receiver<Option<Arc<str>>>) -> Option<String> {
    receiver
        .wait_for(Option::is_some)
        .await
        .ok()?
        .as_deref()
        .map(str::to_owned)
}

pub(super) async fn reply_data(server: McpServer, request: JsonRpcRequest) -> String {
    let id = request.id.clone();
    let reply = server.dispatch(request).await;
    reply
        .and_then(|reply| serde_json::to_string(&reply).ok())
        .filter(|frame| frame.len() <= MAX_REPLY_BYTES)
        .unwrap_or_else(|| {
            serde_json::to_string(&JsonRpcResponse::error(id, -32603, "Response unavailable"))
                .unwrap_or_default()
        })
}

pub(super) fn stream_reply(
    id: Uuid,
    response: impl std::future::Future<Output = Option<String>> + Send + 'static,
    initial: bool,
) -> Response {
    let priming =
        initial.then(|| Ok::<_, Infallible>(Event::default().id(format!("{id}:0")).data("")));
    let terminal = stream::once(async move {
        Some(Ok(Event::default()
            .id(format!("{id}:1"))
            .data(response.await?)))
    })
    .filter_map(std::future::ready);
    let events = stream::iter(priming).chain(terminal);
    (
        [(header::CACHE_CONTROL, "private, no-store")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

pub(super) async fn resume(
    State((_, options)): State<(McpServer, HttpOptions)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = validate_envelope(&options, &uri, &headers) {
        return status.into_response();
    }
    let Some(sessions) = &options.sessions else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let binding = match options.grant(&headers) {
        Ok(grant) => grant.map(|(_, binding)| binding),
        Err(status) => return status.into_response(),
    };
    let principal = match sessions.principal(&headers, binding) {
        Ok(value) => value,
        Err(status) => return status.into_response(),
    };
    #[cfg(feature = "diagnostics")]
    if let Some(store) = &sessions.durable {
        return store
            .resume(&headers, &principal)
            .await
            .unwrap_or_else(IntoResponse::into_response);
    }
    let mut active = sessions.active.lock().unwrap();
    let session = match Sessions::find(&mut active, &headers, &principal) {
        Ok(session) => session,
        Err(status) => return status.into_response(),
    };
    let Some(cursor) = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
    else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let Some((id, position)) = cursor.split_once(':') else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(id) = Uuid::parse_str(id) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(reply) = session.streams.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match position {
        "0" => stream_reply(id, receive(reply.receiver.clone()), false),
        "1" if reply.receiver.borrow().is_some() => {
            Sse::new(stream::empty::<Result<Event, Infallible>>()).into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub(super) async fn close(
    State((_, options)): State<(McpServer, HttpOptions)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = validate_envelope(&options, &uri, &headers) {
        return status.into_response();
    }
    let Some(sessions) = &options.sessions else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let binding = match options.grant(&headers) {
        Ok(grant) => grant.map(|(_, binding)| binding),
        Err(status) => return status.into_response(),
    };
    let principal = match sessions.principal(&headers, binding) {
        Ok(value) => value,
        Err(status) => return status.into_response(),
    };
    #[cfg(feature = "diagnostics")]
    if let Some(store) = &sessions.durable {
        return store
            .close(&headers, &principal)
            .await
            .unwrap_or_else(IntoResponse::into_response);
    }
    let mut active = sessions.active.lock().unwrap();
    if let Err(status) = Sessions::find(&mut active, &headers, &principal) {
        return status.into_response();
    }
    if let Ok(id) = session_header(&headers) {
        active.remove(id);
    }
    StatusCode::NO_CONTENT.into_response()
}
