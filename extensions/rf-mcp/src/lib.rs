//! Laravel-style Model Context Protocol server and client for RustForge.
//!
//! Mount an isolated server on Axum or start it over stdio for a local editor.
//! The agent feature exposes a remote tool allowlist to the RustForge AI SDK.
//!
//! # Example
//!
//! ```no_run
//! use rf_mcp::{McpConfig, McpResult, McpServer, ToolBuilder};
//! use serde_json::json;
//!
//! # async fn serve() -> McpResult<()> {
//! let server = McpServer::isolated(McpConfig::new("inventory"));
//! server.tools().register(
//!     ToolBuilder::new("warehouse_hours", |_| {
//!         Box::pin(async { Ok(json!({"opens":"09:00","closes":"18:00"})) })
//!     })
//!     .description("Read the warehouse opening hours")
//!     .build(),
//! );
//! server.run().await
//! # }
//! ```

mod access;
#[cfg(feature = "agent")]
pub mod agent;
pub mod boost;
mod client;
mod config;
#[cfg(feature = "diagnostics")]
pub mod diagnostics;
mod errors;
mod http;
mod prompt;
mod resource;
mod server;
mod tool;
mod transport;

pub use access::{current_principal, McpAccess};
pub use client::{McpClient, RemoteTool, RemoteToolResult};
pub use config::{get_config, set_config, McpConfig};
pub use errors::{McpError, McpResult};
pub use http::HttpOptions;
pub use prompt::{Prompt, PromptBuilder, PromptMessage, PromptRegistry};
pub use resource::{Resource, ResourceBuilder, ResourceContent, ResourceRegistry};
pub use server::{McpServer, PROTOCOL_VERSION};
pub use tool::{Tool, ToolBuilder, ToolInput, ToolRegistry, ToolResult};
pub use transport::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, StdioTransport, Transport};

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// MCP facade - Laravel-style static interface
pub struct Mcp;

impl Mcp {
    /// Create a tool builder
    pub fn tool(name: &str) -> SimpleToolBuilder {
        SimpleToolBuilder::new(name)
    }

    /// Register a resource with the MCP server
    pub fn resource(uri_template: &str) -> ResourceBuilder {
        ResourceBuilder::new(uri_template)
    }

    /// Register a prompt template
    pub fn prompt(name: &str, template: &str) -> PromptBuilder {
        PromptBuilder::new(name, template)
    }

    /// Start the MCP server
    pub async fn serve() -> McpResult<()> {
        let server = McpServer::new();
        server.run().await
    }

    /// Create a new MCP server instance
    pub fn server() -> McpServer {
        McpServer::new()
    }

    /// Get the tool registry
    pub fn tools() -> Arc<ToolRegistry> {
        ToolRegistry::global()
    }

    /// Get the resource registry
    pub fn resources() -> Arc<ResourceRegistry> {
        ResourceRegistry::global()
    }

    /// Get the prompt registry
    pub fn prompts() -> Arc<PromptRegistry> {
        PromptRegistry::global()
    }
}

/// Simple tool builder for creating tools
pub struct SimpleToolBuilder {
    name: String,
    description: Option<String>,
}

impl SimpleToolBuilder {
    /// Create a new simple tool builder
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            description: None,
        }
    }

    /// Set the description
    pub fn description(mut self, description: &str) -> Self {
        self.description = Some(description.to_string());
        self
    }

    /// Set the handler and get a full tool builder
    pub fn handler<F>(self, handler: F) -> ToolBuilder
    where
        F: Fn(
                serde_json::Value,
            ) -> Pin<Box<dyn Future<Output = McpResult<serde_json::Value>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let mut builder = ToolBuilder::new(&self.name, handler);
        if let Some(desc) = self.description {
            builder = builder.description(&desc);
        }
        builder
    }
}
