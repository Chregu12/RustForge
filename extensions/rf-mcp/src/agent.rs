//! Explicitly expose selected remote MCP tools to an AI agent.

use rf_ai::{Agent, AiError, AiResult, ChatProvider, Conversations, Tool};
use std::collections::HashSet;

use crate::{McpClient, McpError, McpResult, RemoteTool};

/// A fixed allowlist of discovered remote tools. The application opts in by
/// name before any tool is put into a prompt.
pub struct AgentTools {
    client: McpClient,
    definitions: Vec<(String, RemoteTool)>,
}

impl AgentTools {
    pub async fn discover(client: McpClient, prefix: &str, allowed: &[&str]) -> McpResult<Self> {
        let mut definitions = Vec::new();
        let mut seen = HashSet::new();
        let catalog = client.list_tools().await?;
        for name in allowed {
            let alias = format!("{prefix}{name}");
            if alias.is_empty()
                || alias.len() > 64
                || !seen.insert(alias.clone())
                || !alias
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            {
                return Err(McpError::InvalidInput(
                    "invalid or duplicate AI tool alias".into(),
                ));
            }
            let tool = catalog
                .iter()
                .find(|tool| tool.name == *name)
                .ok_or_else(|| McpError::ToolNotFound((*name).to_string()))?;
            if tool.input_schema["type"] != "object" {
                return Err(McpError::InvalidInput(
                    "MCP tool input schema must describe an object".into(),
                ));
            }
            definitions.push((alias, tool.clone()));
        }
        Ok(Self {
            client,
            definitions,
        })
    }

    /// Register autonomous tools. Use this for read operations or operations
    /// that are already authorized for unattended execution by this agent.
    pub fn attach<P: ChatProvider>(self, mut agent: Agent<P>) -> Agent<P> {
        for (alias, tool) in self.definitions {
            let client = self.client.clone();
            let name = tool.name.clone();
            agent = agent.async_tool(definition(alias, tool), move |arguments| {
                let client = client.clone();
                let name = name.clone();
                async move { invoke(&client, &name, arguments).await }
            });
        }
        agent
    }

    /// Register tools behind the conversation's human approval. Change the
    /// version when a different MCP endpoint or account should invalidate
    /// approvals created by an earlier deployment.
    pub fn attach_with_approval<P: ChatProvider>(
        self,
        mut conversations: Conversations<P>,
        version: &str,
    ) -> rf_ai::ConversationResult<Conversations<P>> {
        for (alias, tool) in self.definitions {
            let client = self.client.clone();
            let name = tool.name.clone();
            conversations =
                conversations.approval_tool(definition(alias, tool), version, move |call| {
                    let client = client.clone();
                    let name = name.clone();
                    async move { invoke(&client, &name, call.arguments).await }
                })?;
        }
        Ok(conversations)
    }
}

fn definition(alias: String, tool: RemoteTool) -> Tool {
    Tool::new(
        alias,
        tool.description.unwrap_or_default(),
        tool.input_schema,
    )
}

async fn invoke(client: &McpClient, name: &str, arguments: serde_json::Value) -> AiResult<String> {
    let result = client
        .call_tool(name, arguments)
        .await
        .map_err(|_| AiError::Http("remote MCP tool call failed".into()))?;
    let output = result.text();
    if output.len() > 32_768 {
        return Err(AiError::Serialization(
            "remote MCP tool returned too much data".into(),
        ));
    }
    if result.is_error {
        return Err(AiError::Serialization(output));
    }
    Ok(output)
}
