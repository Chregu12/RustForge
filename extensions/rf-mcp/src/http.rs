//! Streamable HTTP with JSON or SSE responses and optional host-provided
//! authentication layer.

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, uri::Authority, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::Value;
use std::sync::Arc;

#[cfg(feature = "diagnostics")]
mod durable;
mod sessions;
use sessions::Sessions;

use crate::{
    server::SUPPORTED_PROTOCOLS, JsonRpcRequest, JsonRpcResponse, McpAccess, McpError, McpResult,
    McpServer,
};

const BODY_LIMIT: usize = 1_048_576;
type Authorizer = Arc<dyn Fn(&HeaderMap) -> Option<McpAccess> + Send + Sync>;

#[derive(Clone)]
pub struct HttpOptions {
    authority: Authority,
    origins: Vec<String>,
    prefer_events: bool,
    sessions: Option<Sessions>,
    authorizer: Option<Authorizer>,
}

impl HttpOptions {
    /// The externally visible host and port as used in HTTP requests.
    pub fn new(authority: &str) -> McpResult<Self> {
        let authority: Authority = authority
            .parse()
            .map_err(|_| McpError::InvalidInput("invalid MCP HTTP authority".into()))?;
        if authority.host().is_empty() || authority.as_str().contains('@') {
            return Err(McpError::InvalidInput("invalid MCP HTTP authority".into()));
        }
        Ok(Self {
            authority,
            origins: Vec::new(),
            prefer_events: false,
            sessions: None,
            authorizer: None,
        })
    }

    /// Authenticate and grant a request-specific MCP catalog. Returning no
    /// access rejects the request. Resume also requires an unchanged grant.
    pub fn authorized(
        mut self,
        authorize: impl Fn(&HeaderMap) -> Option<McpAccess> + Send + Sync + 'static,
    ) -> Self {
        self.authorizer = Some(Arc::new(authorize));
        self
    }

    fn grant(&self, headers: &HeaderMap) -> Result<Option<(McpAccess, String)>, StatusCode> {
        match &self.authorizer {
            Some(authorize) => {
                let access = authorize(headers).ok_or(StatusCode::UNAUTHORIZED)?;
                let binding = access.binding().ok_or(StatusCode::UNAUTHORIZED)?;
                Ok(Some((access, binding)))
            }
            None => Ok(None),
        }
    }

    /// Prefer a server-sent event response when the client accepts it.
    pub fn prefer_events(mut self, enabled: bool) -> Self {
        self.prefer_events = enabled;
        self
    }

    /// Require application authentication and enable resumable SSE. Return a
    /// stable account-and-tenant principal for every authenticated request.
    pub fn resumable_sessions(
        mut self,
        principal: impl Fn(&HeaderMap) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.sessions = Some(Sessions::new(principal));
        self
    }

    /// Persist authenticated SSE cursors and completed responses in SQLite.
    #[cfg(feature = "diagnostics")]
    pub async fn durable_sessions(
        mut self,
        pool: sqlx::SqlitePool,
        principal: impl Fn(&HeaderMap) -> Option<String> + Send + Sync + 'static,
    ) -> McpResult<Self> {
        let store = durable::Durable(pool);
        store
            .initialize()
            .await
            .map_err(|_| McpError::Internal("could not initialize durable MCP sessions".into()))?;
        self.sessions = Some(Sessions::new(principal).with_storage(store));
        Ok(self)
    }

    /// Allow an exact browser origin. An absent `Origin` is permitted for
    /// native clients. The application supplies authentication and CORS.
    pub fn allow_origin(mut self, origin: impl Into<String>) -> McpResult<Self> {
        let origin = origin.into();
        let parsed = reqwest::Url::parse(&origin)
            .map_err(|_| McpError::InvalidInput("invalid MCP HTTP origin".into()))?;
        if !matches!(parsed.scheme(), "https" | "http")
            || parsed.origin().ascii_serialization() != origin
        {
            return Err(McpError::InvalidInput("invalid MCP HTTP origin".into()));
        }
        self.origins.push(origin);
        Ok(self)
    }
}

impl McpServer {
    /// Create an MCP endpoint at `/mcp`. Add application authentication and
    /// network policy before exposing development tools outside loopback.
    pub fn http_router(&self, options: HttpOptions) -> Router {
        Router::new()
            .route(
                "/mcp",
                post(handle).get(sessions::resume).delete(sessions::close),
            )
            .layer(DefaultBodyLimit::max(BODY_LIMIT))
            .with_state((self.clone(), options))
    }
}

async fn handle(
    State((server, options)): State<(McpServer, HttpOptions)>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(status) = validate_envelope(&options, &uri, &headers) {
        return status.into_response();
    }
    let (access, binding) = match options.grant(&headers) {
        Ok(Some((access, binding))) => (Some(access), Some(binding)),
        Ok(None) => (None, None),
        Err(status) => return status.into_response(),
    };
    let server = server.with_access(access);
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|media| media.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let mut json = false;
    let mut events = false;
    for entry in headers.get_all(header::ACCEPT) {
        let Ok(entry) = entry.to_str() else {
            continue;
        };
        for media in entry.split(',') {
            let mut parts = media.split(';');
            let Some(kind) = parts.next() else {
                continue;
            };
            let accepted = parts
                .filter_map(|part| part.trim().strip_prefix("q="))
                .all(|weight| {
                    weight
                        .parse::<f32>()
                        .is_ok_and(|weight| (0.0..=1.0).contains(&weight) && weight > 0.0)
                });
            if accepted {
                match kind.trim() {
                    "application/json" | "*/*" | "application/*" => json = true,
                    "text/event-stream" => events = true,
                    _ => (),
                }
            }
        }
    }
    if !json && !events {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(_) => return rpc_error(-32700, "Parse error"),
    };
    if message.get("id").is_some_and(Value::is_null) {
        return rpc_error(-32600, "Invalid Request");
    }
    let request: JsonRpcRequest = match serde_json::from_value(message) {
        Ok(request) => request,
        Err(_) => return rpc_error(-32600, "Invalid Request"),
    };
    if let Some(sessions) = &options.sessions {
        return sessions
            .dispatch(server, &headers, request, events, binding)
            .await;
    }
    match server.dispatch(request).await {
        Some(response) if events && (options.prefer_events || !json) => {
            match serde_json::to_string(&response) {
                Ok(frame) => (
                    [
                        (header::CACHE_CONTROL, "no-store"),
                        (header::CONTENT_TYPE, "text/event-stream"),
                    ],
                    format!("event: message\ndata: {frame}\n\n"),
                )
                    .into_response(),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
        Some(response) => ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

fn validate_envelope(
    options: &HttpOptions,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
) -> Result<(), StatusCode> {
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| uri.authority().map(Authority::as_str));
    if !host.is_some_and(|host| host.eq_ignore_ascii_case(options.authority.as_str())) {
        return Err(StatusCode::FORBIDDEN);
    }
    for origin in headers.get_all(header::ORIGIN) {
        if !origin
            .to_str()
            .is_ok_and(|origin| options.origins.iter().any(|allowed| allowed == origin))
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    if let Some(version) = headers.get("mcp-protocol-version") {
        if !version
            .to_str()
            .is_ok_and(|version| SUPPORTED_PROTOCOLS.contains(&version))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(())
}

fn rpc_error(code: i32, error: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CACHE_CONTROL, "no-store")],
        Json(JsonRpcResponse::error(None, code, error)),
    )
        .into_response()
}
