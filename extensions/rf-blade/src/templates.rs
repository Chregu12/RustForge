//! Precompiled Blade templates and anonymous components.

use std::collections::HashMap;

use crate::{
    ast::AstNode, compiler_new::Compiler, parser_new::Parser, BladeError, BladeResult,
    RenderContext,
};
use serde_json::Value;

const MAX_TEMPLATE_DEPTH: usize = 32;

/// An in-memory catalog of trusted templates. Names are looked up in the
/// catalog and never resolved as paths, even when a component is chosen using
/// request data. Store layouts and includes by name, and anonymous components
/// as `components.<name>` (for example, `components.forms.input`).
#[derive(Debug, Default)]
pub struct BladeTemplates {
    templates: HashMap<String, Vec<AstNode>>,
}

impl BladeTemplates {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a trusted template and register it under an application-defined
    /// name. A parse error leaves any previously registered template intact.
    pub fn insert(&mut self, name: impl Into<String>, source: &str) -> BladeResult<()> {
        let name = name.into();
        let ast = Parser::parse(source)
            .map_err(|error| BladeError::ParseError(format!("{name}: {error}")))?;
        self.templates.insert(name, ast);
        Ok(())
    }

    /// Render a template with fresh request-local data and no authorization
    /// state by default. Use [`Self::render_with_context`] when the application
    /// needs to supply authentication state or registered Rust components.
    pub fn render(&self, name: &str, data: Value) -> BladeResult<String> {
        self.render_with_context(name, &mut RenderContext::new(data))
    }

    pub fn render_with_context(
        &self,
        name: &str,
        context: &mut RenderContext,
    ) -> BladeResult<String> {
        Compiler::new()
            .render_named(self, name, context)
            .map_err(|error| BladeError::RenderError(error.to_string()))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&[AstNode]> {
        self.templates.get(name).map(Vec::as_slice)
    }

    pub(crate) fn within_depth(depth: usize) -> bool {
        depth < MAX_TEMPLATE_DEPTH
    }
}
