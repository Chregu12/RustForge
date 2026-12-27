//! MCP Server implementation

use crate::access::{as_principal, McpAccess};
use crate::config::{get_config, McpConfig, TransportType};
use crate::errors::{McpError, McpResult};
use crate::prompt::PromptRegistry;
use crate::resource::ResourceRegistry;
use crate::tool::ToolRegistry;
use crate::transport::{JsonRpcRequest, JsonRpcResponse, StdioTransport, Transport};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

pub const PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOLS: &[&str] =
    &[PROTOCOL_VERSION, "2025-06-18", "2025-03-26", "2024-11-05"];

/// MCP Server
#[derive(Clone)]
pub struct McpServer {
    tools: Arc<ToolRegistry>,
    resources: Arc<ResourceRegistry>,
    prompts: Arc<PromptRegistry>,
    config: McpConfig,
    concurrent: Arc<Semaphore>,
    access: Option<McpAccess>,
}

/// Server info for initialization
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// Server capabilities
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptsCapability>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsCapability {
    #[serde(default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcesCapability {
    #[serde(default)]
    pub subscribe: bool,
    #[serde(default)]
    pub list_changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptsCapability {
    #[serde(default)]
    pub list_changed: bool,
}

impl McpServer {
    /// Serve the application-wide registries from the MCP facade.
    pub fn new() -> Self {
        Self::from_registries(
            get_config().clone(),
            ToolRegistry::global(),
            ResourceRegistry::global(),
            PromptRegistry::global(),
        )
    }

    /// Create an isolated server with its own tools, prompts and resources.
    pub fn isolated(config: McpConfig) -> Self {
        Self::from_registries(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ResourceRegistry::new()),
            Arc::new(PromptRegistry::new()),
        )
    }

    fn from_registries(
        config: McpConfig,
        tools: Arc<ToolRegistry>,
        resources: Arc<ResourceRegistry>,
        prompts: Arc<PromptRegistry>,
    ) -> Self {
        let concurrent = Arc::new(Semaphore::new(config.max_concurrent.max(1)));
        Self {
            tools,
            resources,
            prompts,
            config,
            concurrent,
            access: None,
        }
    }

    pub(crate) fn with_access(mut self, access: Option<McpAccess>) -> Self {
        self.access = access;
        self
    }

    fn can_tool(&self, name: &str) -> bool {
        self.access
            .as_ref()
            .is_none_or(|grant| grant.lets_tool(name))
    }

    fn can_prompt(&self, name: &str) -> bool {
        self.access
            .as_ref()
            .is_none_or(|grant| grant.lets_prompt(name))
    }

    fn can_resource(&self, uri: &str, template: &str) -> bool {
        self.access
            .as_ref()
            .is_none_or(|grant| grant.lets_resource(uri) || grant.lets_resource(template))
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }
    pub fn resources(&self) -> &ResourceRegistry {
        &self.resources
    }
    pub fn prompts(&self) -> &PromptRegistry {
        &self.prompts
    }

    /// Start the configured transport. For HTTP, use loopback and mount the
    /// route with application authentication when serving external clients.
    pub async fn run(&self) -> McpResult<()> {
        match &self.config.transport {
            TransportType::Stdio => self.run_stdio().await,
            TransportType::Http { host, port } => {
                let address = host.parse::<std::net::IpAddr>().map_err(|_| {
                    McpError::InvalidInput("standalone HTTP MCP requires a loopback address".into())
                })?;
                if !address.is_loopback() {
                    return Err(McpError::InvalidInput(
                        "standalone HTTP MCP requires a loopback address".into(),
                    ));
                }
                let listener = tokio::net::TcpListener::bind((address, *port)).await?;
                let local = listener.local_addr()?;
                let options = crate::HttpOptions::new(&local.to_string())?;
                axum::serve(listener, self.http_router(options)).await?;
                Ok(())
            }
            TransportType::WebSocket { .. } => Err(McpError::TransportError(
                "WebSocket is unavailable for MCP; configure stdio or Streamable HTTP".into(),
            )),
        }
    }

    async fn run_stdio(&self) -> McpResult<()> {
        let mut transport = StdioTransport::new();
        loop {
            match transport.read().await {
                Ok(Some(request)) => {
                    if let Some(response) = self.dispatch(request).await {
                        transport.write(response).await?;
                    }
                }
                Ok(None) => break,
                Err(McpError::ProtocolError(_)) => {
                    transport
                        .write(JsonRpcResponse::error(None, -32700, "Parse error"))
                        .await?;
                }
                Err(error) => return Err(error),
            }
        }
        transport.close().await
    }

    #[cfg(feature = "diagnostics")]
    pub(crate) fn timeout_seconds(&self) -> u64 {
        self.config.timeout_secs.max(1)
    }

    /// Dispatch one JSON-RPC request. Notifications do not invoke request handlers.
    pub async fn dispatch(&self, request: JsonRpcRequest) -> Option<JsonRpcResponse> {
        let id = request.id;
        if request.jsonrpc != "2.0"
            || request.method.is_empty()
            || id
                .as_ref()
                .is_some_and(|value| !value.is_string() && !value.is_i64() && !value.is_u64())
        {
            return Some(JsonRpcResponse::error(None, -32600, "Invalid Request"));
        }
        let id = id?;
        if request
            .params
            .as_ref()
            .is_some_and(|value| !value.is_object())
        {
            return Some(JsonRpcResponse::error(Some(id), -32602, "Invalid params"));
        }
        let Ok(_permit) = self.concurrent.try_acquire() else {
            return Some(JsonRpcResponse::error(Some(id), -32000, "Server busy"));
        };
        let handle = self.handle_request(&request.method, request.params);
        let duration = Duration::from_secs(self.config.timeout_secs.max(1));
        let response = if let Some(access) = &self.access {
            tokio::time::timeout(
                duration,
                as_principal(access.principal().to_owned(), handle),
            )
            .await
        } else {
            tokio::time::timeout(duration, handle).await
        };
        let response = match response {
            Ok(Ok(value)) => JsonRpcResponse::success(Some(id), value),
            Ok(Err(McpError::ProtocolError(_))) => {
                JsonRpcResponse::error(Some(id), -32601, "Method not found")
            }
            Ok(Err(
                McpError::InvalidInput(message)
                | McpError::ToolNotFound(message)
                | McpError::PromptNotFound(message),
            )) => JsonRpcResponse::error(Some(id), -32602, &message),
            Ok(Err(McpError::PermissionDenied)) => {
                JsonRpcResponse::error(Some(id), -32001, "Permission denied")
            }
            Ok(Err(McpError::ResourceNotFound(_))) => {
                JsonRpcResponse::error(Some(id), -32002, "Resource not found")
            }
            Ok(Err(_)) => JsonRpcResponse::error(Some(id), -32603, "Internal error"),
            Err(_) => JsonRpcResponse::error(Some(id), -32000, "Request timed out"),
        };
        Some(response)
    }

    /// Handle a JSON-RPC request
    async fn handle_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> McpResult<serde_json::Value> {
        match method {
            "initialize" => self.handle_initialize(params).await,
            "initialized" => Ok(json!({})),
            "tools/list" => self.handle_tools_list().await,
            "tools/call" => self.handle_tool_call(params).await,
            "resources/list" => self.handle_resources_list().await,
            "resources/templates/list" => self.handle_resource_templates().await,
            "resources/read" => self.handle_resource_read(params).await,
            "prompts/list" => self.handle_prompts_list().await,
            "prompts/get" => self.handle_prompt_get(params).await,
            "ping" => Ok(json!({})),
            _ => Err(McpError::ProtocolError(format!(
                "Unknown method: {}",
                method
            ))),
        }
    }

    /// Handle initialize request
    async fn handle_initialize(
        &self,
        params: Option<serde_json::Value>,
    ) -> McpResult<serde_json::Value> {
        let config = &self.config;
        let version = params
            .as_ref()
            .and_then(|value| value["protocolVersion"].as_str());
        let version = version
            .filter(|version| SUPPORTED_PROTOCOLS.contains(version))
            .unwrap_or(PROTOCOL_VERSION);

        let capabilities = ServerCapabilities {
            tools: if self
                .tools
                .list()
                .iter()
                .any(|entry| self.can_tool(&entry.name))
            {
                Some(ToolsCapability {
                    list_changed: false,
                })
            } else {
                None
            },
            resources: if self
                .resources
                .list()
                .iter()
                .any(|entry| self.can_resource(&entry.uri_template, &entry.uri_template))
            {
                Some(ResourcesCapability {
                    subscribe: false,
                    list_changed: false,
                })
            } else {
                None
            },
            prompts: if self
                .prompts
                .list()
                .iter()
                .any(|entry| self.can_prompt(&entry.name))
            {
                Some(PromptsCapability {
                    list_changed: false,
                })
            } else {
                None
            },
        };

        Ok(json!({
            "protocolVersion": version,
            "capabilities": capabilities,
            "serverInfo": {
                "name": config.name,
                "version": config.version
            }
        }))
    }

    /// Handle tools/list request
    async fn handle_tools_list(&self) -> McpResult<serde_json::Value> {
        let mut entries = self.tools.list();
        entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let tools: Vec<serde_json::Value> = entries
            .into_iter()
            .filter(|entry| self.can_tool(&entry.name))
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema
                })
            })
            .collect();

        Ok(json!({ "tools": tools }))
    }

    /// Handle tools/call request
    async fn handle_tool_call(
        &self,
        params: Option<serde_json::Value>,
    ) -> McpResult<serde_json::Value> {
        let params = params.ok_or_else(|| McpError::InvalidInput("Missing params".to_string()))?;

        let name = params["name"]
            .as_str()
            .ok_or_else(|| McpError::InvalidInput("Missing tool name".to_string()))?;

        if !self.can_tool(name) {
            return Err(McpError::PermissionDenied);
        }
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

        let tool = self
            .tools
            .get(name)
            .ok_or_else(|| McpError::ToolNotFound(name.to_owned()))?;
        match tool.execute(arguments).await {
            Ok(result) => {
                if serde_json::to_vec(&result)?.len() > 256 * 1024 {
                    return Ok(
                        json!({"content":[{"type":"text","text":"Tool response exceeded size limit"}],"isError":true}),
                    );
                }
                let text = result
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| result.to_string());
                let mut response =
                    json!({"content":[{"type":"text", "text":text}], "isError":false});
                if result.is_object() {
                    response["structuredContent"] = result;
                }
                Ok(response)
            }
            Err(McpError::InvalidInput(message)) => Ok(json!({
                "content":[{"type":"text", "text":message.chars().take(1024).collect::<String>()}], "isError":true
            })),
            Err(_) => Ok(json!({
                "content":[{"type":"text", "text":"Tool execution failed"}], "isError":true
            })),
        }
    }

    /// Handle resources/list request
    async fn handle_resources_list(&self) -> McpResult<serde_json::Value> {
        let mut entries = self.resources.list();
        entries.sort_unstable_by(|left, right| left.uri_template.cmp(&right.uri_template));
        let resources = entries
            .into_iter()
            .filter(|entry| {
                !entry.uri_template.contains('{')
                    && self.can_resource(&entry.uri_template, &entry.uri_template)
            })
            .map(|resource| {
                json!({
                    "uri":resource.uri_template, "name":resource.name,
                    "description":resource.description, "mimeType":resource.mime_type,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({ "resources": resources }))
    }

    async fn handle_resource_templates(&self) -> McpResult<serde_json::Value> {
        let mut entries = self.resources.list();
        entries.sort_unstable_by(|left, right| left.uri_template.cmp(&right.uri_template));
        let resources = entries
            .into_iter()
            .filter(|entry| {
                entry.uri_template.contains('{')
                    && self.can_resource(&entry.uri_template, &entry.uri_template)
            })
            .map(|resource| {
                json!({
                    "uriTemplate":resource.uri_template, "name":resource.name,
                    "description":resource.description, "mimeType":resource.mime_type,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({ "resourceTemplates": resources }))
    }

    /// Handle resources/read request
    async fn handle_resource_read(
        &self,
        params: Option<serde_json::Value>,
    ) -> McpResult<serde_json::Value> {
        let params = params.ok_or_else(|| McpError::InvalidInput("Missing params".to_string()))?;

        let uri = params["uri"]
            .as_str()
            .ok_or_else(|| McpError::InvalidInput("Missing resource URI".to_string()))?;

        let resource = self
            .resources
            .find(uri)
            .filter(|resource| self.can_resource(uri, &resource.uri_template))
            .ok_or_else(|| McpError::ResourceNotFound(uri.to_owned()))?;
        let content = resource.fetch(uri).await?;

        Ok(json!({
            "contents": [content]
        }))
    }

    /// Handle prompts/list request
    async fn handle_prompts_list(&self) -> McpResult<serde_json::Value> {
        let mut entries = self.prompts.list();
        entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let prompts: Vec<serde_json::Value> = entries
            .into_iter()
            .filter(|entry| self.can_prompt(&entry.name))
            .map(|prompt| {
                json!({
                    "name": prompt.name,
                    "description": prompt.description,
                    "arguments": prompt.arguments
                })
            })
            .collect();

        Ok(json!({ "prompts": prompts }))
    }

    /// Handle prompts/get request
    async fn handle_prompt_get(
        &self,
        params: Option<serde_json::Value>,
    ) -> McpResult<serde_json::Value> {
        let params = params.ok_or_else(|| McpError::InvalidInput("Missing params".to_string()))?;

        let name = params["name"]
            .as_str()
            .ok_or_else(|| McpError::InvalidInput("Missing prompt name".to_string()))?;

        if !self.can_prompt(name) {
            return Err(McpError::PermissionDenied);
        }
        let arguments: std::collections::HashMap<String, String> = params
            .get("arguments")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| McpError::InvalidInput("prompt arguments must be strings".into()))?
            .unwrap_or_default();

        let mut messages = self.prompts.render(name, &arguments)?;
        for message in &mut messages {
            if matches!(message.role, crate::prompt::PromptRole::System) {
                message.role = crate::prompt::PromptRole::User;
            }
        }
        Ok(json!({ "messages": messages }))
    }
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}
