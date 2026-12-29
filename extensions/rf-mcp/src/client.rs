//! Remote MCP tools over Streamable HTTP.

use std::{collections::HashSet, time::Duration};

use reqwest::{header, Response, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{server::SUPPORTED_PROTOCOLS, JsonRpcResponse, McpError, McpResult, PROTOCOL_VERSION};

const MAX_RESPONSE: usize = 1_048_576;
const MAX_PAGES: usize = 100;
const MAX_TOOLS: usize = 512;

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteTool {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteToolResult {
    pub content: Vec<Value>,
    pub structured_content: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

impl RemoteToolResult {
    /// Prefer textual blocks. Return a JSON representation when no text was returned.
    pub fn text(&self) -> String {
        let text = self
            .content
            .iter()
            .filter_map(|block| {
                (block["type"] == "text")
                    .then(|| block["text"].as_str())
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return self
                .structured_content
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_else(|| json!(self.content).to_string());
        }
        text
    }
}

#[derive(Clone)]
pub struct McpClient {
    client: reqwest::Client,
    url: Url,
    token: Option<header::HeaderValue>,
    version: String,
    session: Option<header::HeaderValue>,
}

impl McpClient {
    /// Initialize a remote MCP endpoint configured by the application.
    /// Endpoint credentials are supplied separately and redirects are disabled.
    pub async fn connect(url: &str, bearer_token: Option<&str>) -> McpResult<Self> {
        let url =
            Url::parse(url).map_err(|_| McpError::InvalidInput("invalid MCP endpoint".into()))?;
        let loopback = url.host_str().is_some_and(|host| {
            host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
        if url.host().is_none()
            || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(McpError::InvalidInput(
                "MCP endpoint must use HTTPS or a loopback URL".into(),
            ));
        }
        let mut client = Self {
            client: rf_tls::http_client_builder_for(&url)
                .map_err(|_| {
                    McpError::TransportError("could not initialize MCP TLS policy".into())
                })?
                .timeout(Duration::from_secs(25))
                .build()
                .map_err(transport_error)?,
            url,
            token: bearer_token
                .map(|token| {
                    header::HeaderValue::from_str(&format!("Bearer {token}"))
                        .map(|mut value| {
                            value.set_sensitive(true);
                            value
                        })
                        .map_err(|_| McpError::InvalidInput("invalid MCP bearer token".into()))
                })
                .transpose()?,
            version: PROTOCOL_VERSION.into(),
            session: None,
        };
        let (result, session) = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "rustforge", "version": env!("CARGO_PKG_VERSION") },
                }),
            )
            .await?;
        let version = result["protocolVersion"]
            .as_str()
            .filter(|version| SUPPORTED_PROTOCOLS.contains(version))
            .ok_or_else(|| McpError::ProtocolError("unsupported MCP protocol version".into()))?;
        client.version = version.into();
        client.session = session;
        let response = client
            .post(
                &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                true,
            )
            .await?;
        if response.status() != reqwest::StatusCode::ACCEPTED
            && response.status() != reqwest::StatusCode::NO_CONTENT
        {
            return Err(McpError::ProtocolError(
                "MCP initialization notification failed".into(),
            ));
        }
        Ok(client)
    }

    pub async fn list_tools(&self) -> McpResult<Vec<RemoteTool>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ToolPage {
            tools: Vec<RemoteTool>,
            next_cursor: Option<String>,
        }
        let mut tools = Vec::new();
        let mut cursors = HashSet::new();
        let mut names = HashSet::new();
        let mut params = json!({});
        for _ in 0..MAX_PAGES {
            let (page, _) = self.request("tools/list", params).await?;
            let page: ToolPage = serde_json::from_value(page)?;
            for tool in page.tools {
                if tools.len() >= MAX_TOOLS {
                    return Err(McpError::ProtocolError(
                        "MCP catalog exceeds tool count limit".into(),
                    ));
                }
                if tool.name.is_empty() || tool.name.len() > 128 || !names.insert(tool.name.clone())
                {
                    return Err(McpError::ProtocolError(
                        "duplicate or empty MCP tool name".into(),
                    ));
                }
                tools.push(tool);
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(tools);
            };
            if !cursors.insert(cursor.clone()) {
                return Err(McpError::ProtocolError(
                    "MCP tool pagination repeated a cursor".into(),
                ));
            }
            params = json!({"cursor":cursor});
        }
        Err(McpError::ProtocolError(
            "MCP tool catalog exceeded pagination limit".into(),
        ))
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> McpResult<RemoteToolResult> {
        if name.is_empty() || !arguments.is_object() {
            return Err(McpError::InvalidInput(
                "tool name and object arguments are required".into(),
            ));
        }
        let (result, _) = self
            .request("tools/call", json!({"name":name,"arguments":arguments}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Best-effort session termination. A stateless connection needs no request.
    pub async fn close(self) -> McpResult<()> {
        let Some(session) = self.session else {
            return Ok(());
        };
        let mut request = self
            .client
            .delete(self.url)
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", self.version);
        if let Some(token) = self.token {
            request = request.header(header::AUTHORIZATION, token);
        }
        let response = request.send().await.map_err(transport_error)?;
        if !response.status().is_success()
            && response.status() != reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            return Err(McpError::TransportError(format!(
                "MCP close returned {}",
                response.status()
            )));
        }
        Ok(())
    }

    async fn post(&self, body: &Value, negotiated: bool) -> McpResult<Response> {
        let mut request = self
            .client
            .post(self.url.clone())
            .header(header::ACCEPT, "application/json, text/event-stream")
            .json(body);
        if negotiated {
            request = request.header("mcp-protocol-version", &self.version);
        }
        if let Some(token) = &self.token {
            request = request.header(header::AUTHORIZATION, token.clone());
        }
        if let Some(session) = &self.session {
            request = request.header("mcp-session-id", session.clone());
        }
        let response = request.send().await.map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(McpError::TransportError(format!(
                "MCP endpoint returned {}",
                response.status()
            )));
        }
        Ok(response)
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
    ) -> McpResult<(Value, Option<header::HeaderValue>)> {
        let id = json!(Uuid::new_v4().to_string());
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut response = self.post(&frame, method != "initialize").await?;
        let session = response.headers().get("mcp-session-id").map(|value| {
            let mut value = value.clone();
            value.set_sensitive(true);
            value
        });
        let mut cursor = None;
        let mut streamed = 0usize;
        for attempt in 0..=2 {
            let is_stream = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("text/event-stream"));
            let mut buffer = Vec::new();
            let failure = loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        streamed = streamed.saturating_add(chunk.len());
                        if streamed > MAX_RESPONSE {
                            return Err(McpError::ProtocolError(
                                "MCP response exceeds size limit".into(),
                            ));
                        }
                        buffer.extend_from_slice(&chunk);
                        if is_stream {
                            while let Some((end, delimiter_len)) = event_delimiter(&buffer) {
                                let event = &buffer[..end];
                                if let Some(id) = event_id(event) {
                                    cursor = Some(id);
                                }
                                if let Some(frame) = decode_event(event)? {
                                    if frame["id"] == id {
                                        return decode_response(frame, &id)
                                            .map(|result| (result, session));
                                    }
                                }
                                buffer.drain(..end + delimiter_len);
                            }
                        }
                    }
                    Ok(None) if !is_stream && attempt == 0 => {
                        let frame = serde_json::from_slice(&buffer)?;
                        return decode_response(frame, &id).map(|result| (result, session));
                    }
                    Ok(None) => {
                        break McpError::ProtocolError(
                            "MCP event stream ended without a matching response".into(),
                        )
                    }
                    Err(error) => break transport_error(error),
                }
            };
            let (Some(cursor), Some(session_id)) =
                (cursor.as_ref(), self.session.as_ref().or(session.as_ref()))
            else {
                return Err(failure);
            };
            if attempt == 2 {
                return Err(failure);
            }
            let mut resume = self
                .client
                .get(self.url.clone())
                .header(header::ACCEPT, "text/event-stream")
                .header("mcp-session-id", session_id)
                .header("mcp-protocol-version", &self.version)
                .header("last-event-id", cursor);
            if let Some(token) = &self.token {
                resume = resume.header(header::AUTHORIZATION, token);
            }
            response = resume.send().await.map_err(transport_error)?;
            if !response.status().is_success() {
                return Err(McpError::TransportError(format!(
                    "MCP resume returned {}",
                    response.status()
                )));
            }
        }
        Err(McpError::ProtocolError(
            "MCP stream resume limit reached".into(),
        ))
    }
}

fn transport_error(error: reqwest::Error) -> McpError {
    McpError::TransportError(error.without_url().to_string())
}

fn decode_response(response: Value, id: &Value) -> McpResult<Value> {
    let response: JsonRpcResponse = serde_json::from_value(response)?;
    if response.jsonrpc != "2.0" || response.id.as_ref() != Some(id) {
        return Err(McpError::ProtocolError(
            "MCP response ID or version did not match".into(),
        ));
    }
    match (response.result, response.error) {
        (Some(result), None) => Ok(result),
        (None, Some(error)) => Err(McpError::ExecutionError(format!(
            "MCP error {}: {}",
            error.code, error.message
        ))),
        _ => Err(McpError::ProtocolError(
            "MCP response is missing a result".into(),
        )),
    }
}

fn event_delimiter(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map(|index| (index, 2));
    let crlf = buffer
        .windows(4)
        .position(|pair| pair == b"\r\n\r\n")
        .map(|index| (index, 4));
    lf.into_iter().chain(crlf).min()
}

fn event_id(bytes: &[u8]) -> Option<header::HeaderValue> {
    let event = std::str::from_utf8(bytes).ok()?;
    let id = event
        .lines()
        .filter_map(|line| line.strip_prefix("id:"))
        .next_back()?
        .trim_start();
    if id.is_empty() || id.len() > 512 {
        return None;
    }
    let mut value = header::HeaderValue::from_str(id).ok()?;
    value.set_sensitive(true);
    Some(value)
}

fn decode_event(bytes: &[u8]) -> McpResult<Option<Value>> {
    let event = std::str::from_utf8(bytes)
        .map_err(|_| McpError::ProtocolError("MCP event is not UTF-8".into()))?;
    let data = event
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| data.strip_prefix(' ').unwrap_or(data))
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&data)?))
}
