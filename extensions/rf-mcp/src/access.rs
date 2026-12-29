//! Server-side grants for the request catalog and dispatch.

use serde::Serialize;
use std::collections::BTreeSet;

tokio::task_local! {
    static PRINCIPAL: String;
}

/// Capabilities the host grants to an authenticated account and tenant.
#[derive(Clone, Debug, Serialize)]
pub struct McpAccess {
    principal: String,
    revision: String,
    tools: BTreeSet<String>,
    resources: BTreeSet<String>,
    prompts: BTreeSet<String>,
}

impl McpAccess {
    /// Start with an empty catalog for the verified account and tenant key.
    pub fn new(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            revision: String::new(),
            tools: BTreeSet::new(),
            resources: BTreeSet::new(),
            prompts: BTreeSet::new(),
        }
    }

    /// Change the authorization revision to invalidate sessions after
    /// entitlement changes inside an otherwise unchanged capability.
    pub fn revision(mut self, revision: impl Into<String>) -> Self {
        self.revision = revision.into();
        self
    }

    pub fn allow_tool(mut self, name: impl Into<String>) -> Self {
        self.tools.insert(name.into());
        self
    }

    /// Permit an exact resource URI or one of the server's registered templates.
    /// Handlers of a permitted template must still limit object-level access.
    pub fn allow_resource(mut self, uri_or_template: impl Into<String>) -> Self {
        self.resources.insert(uri_or_template.into());
        self
    }

    pub fn allow_prompt(mut self, name: impl Into<String>) -> Self {
        self.prompts.insert(name.into());
        self
    }

    pub(crate) fn principal(&self) -> &str {
        &self.principal
    }

    pub(crate) fn lets_tool(&self, name: &str) -> bool {
        self.tools.contains(name)
    }

    pub(crate) fn lets_resource(&self, key: &str) -> bool {
        self.resources.contains(key)
    }

    pub(crate) fn lets_prompt(&self, name: &str) -> bool {
        self.prompts.contains(name)
    }

    pub(crate) fn binding(&self) -> Option<String> {
        if self.principal.is_empty()
            || self.principal.len() > 512
            || self.revision.len() > 128
            || self.principal.chars().any(char::is_control)
        {
            return None;
        }
        serde_json::to_string(self)
            .ok()
            .filter(|grant| grant.len() <= 16 * 1024)
    }
}

/// The verified identity available to a tool, prompt, or resource handler.
/// Spawned tasks must explicitly carry any identity they need.
pub fn current_principal() -> Option<String> {
    PRINCIPAL.try_with(Clone::clone).ok()
}

pub(crate) async fn as_principal<T>(
    principal: String,
    call: impl std::future::Future<Output = T>,
) -> T {
    PRINCIPAL.scope(principal, call).await
}
