//! Development mode error display
//!
//! Provides rich, colorful error output with stack traces, code snippets,
//! and helpful context for development environments.

use crate::error::RustForgeError;
use crate::friendly::FriendlyError;
use colored::*;
use owo_colors::OwoColorize;
use std::{
    backtrace::Backtrace,
    fmt,
    io::Read,
    path::{Path, PathBuf},
};

/// Development error display
pub struct DevErrorDisplay<'a> {
    error: &'a RustForgeError,
    show_backtrace: bool,
    source_root: Option<PathBuf>,
}

impl<'a> DevErrorDisplay<'a> {
    /// Create a new development error display
    pub fn new(error: &'a RustForgeError) -> Self {
        Self {
            error,
            show_backtrace: false,
            source_root: None,
        }
    }

    /// Disable backtrace display
    pub fn without_backtrace(mut self) -> Self {
        self.show_backtrace = false;
        self
    }

    /// Disable code snippet display
    pub fn without_code_snippet(mut self) -> Self {
        self.source_root = None;
        self
    }

    /// Capture a real backtrace of the local reporting call.
    pub fn with_backtrace(mut self) -> Self {
        self.show_backtrace = true;
        self
    }

    /// Permit local diagnostics to read Rust source within this trusted root.
    pub fn with_source_root(mut self, root: impl AsRef<Path>) -> Self {
        self.source_root = root.as_ref().canonicalize().ok().filter(|p| p.is_dir());
        self
    }

    /// Format error for terminal output
    pub fn format_terminal(&self) -> String {
        let mut output = String::new();

        // Header box
        output.push_str(&self.format_header());
        output.push('\n');

        // Error details
        output.push_str(&self.format_details());
        output.push('\n');

        // Code snippet if available
        if let Some(snippet) = self.format_code_snippet() {
            output.push_str(&snippet);
            output.push('\n');
        }

        // Friendly error information
        output.push_str(&self.format_friendly_info());
        output.push('\n');

        // Backtrace if enabled
        if self.show_backtrace {
            if let Some(backtrace) = self.format_backtrace() {
                output.push_str(&backtrace);
                output.push('\n');
            }
        }

        output
    }

    /// Format the error header box
    fn format_header(&self) -> String {
        let code = self.error.code();
        let title = code.title();

        let mut output = String::new();
        let box_width = 60;

        // Top border
        output.push_str(&format!("{}\n", "┌─".repeat(box_width / 2).bright_red()));

        // Title with error code
        let header = format!("│ RustForge Error ({})  ", code);
        output.push_str(&format!("{}\n", header.bright_red().bold()));

        // Separator
        output.push_str(&format!("{}\n", "├─".repeat(box_width / 2).bright_red()));

        // Error title
        output.push_str(&format!("│ {}  \n", title.bright_white().bold()));

        output
    }

    /// Format error details
    fn format_details(&self) -> String {
        let mut output = String::new();

        // Friendly message
        let message = self.error.friendly_message();
        output.push_str(&format!("│ {}  \n", message.white()));
        output.push_str("│  \n");

        // Location if available
        if let Some(ctx) = self.error.context() {
            if let Some(ref loc) = ctx.location {
                output.push_str(&format!(
                    "│ {}: {}  \n",
                    "Location".bright_cyan(),
                    loc.to_string().yellow()
                ));
            }

            // Error ID
            output.push_str(&format!(
                "│ {}: {}  \n",
                "Error ID".bright_cyan(),
                ctx.error_id.bright_yellow()
            ));

            // Request info if available
            if let Some(ref path) = ctx.path {
                output.push_str(&format!(
                    "│ {}: {} {}  \n",
                    "Request".bright_cyan(),
                    ctx.method.as_ref().unwrap_or(&"GET".to_string()).green(),
                    path.white()
                ));
            }
        }

        output
    }

    /// Format code snippet showing error location
    fn format_code_snippet(&self) -> Option<String> {
        let ctx = self.error.context()?;
        let loc = ctx.location.as_ref()?;

        let root = self.source_root.as_ref()?;
        let file = root.join(&loc.file).canonicalize().ok()?;
        if !file.starts_with(root) || file.extension()?.to_str()? != "rs" || !file.is_file() {
            return None;
        }
        let mut source = String::new();
        std::fs::File::open(file)
            .ok()?
            .take(256 * 1024)
            .read_to_string(&mut source)
            .ok()?;
        let line = usize::try_from(loc.line).ok()?.checked_sub(1)?;
        let lines: Vec<_> = source.lines().collect();
        lines.get(line)?;
        let mut output = String::from("Code:\n");
        for (index, text) in lines
            .iter()
            .enumerate()
            .skip(line.saturating_sub(2))
            .take(5)
        {
            let marker = if index == line { '>' } else { ' ' };
            let clean: String = text
                .chars()
                .take(240)
                .filter(|ch| !ch.is_control())
                .collect();
            output.push_str(&format!("{marker} {:>4} │ {clean}\n", index + 1));
        }
        Some(output)
    }

    /// Format friendly error information
    fn format_friendly_info(&self) -> String {
        let mut output = String::new();

        // Possible causes
        let causes = self.error.possible_causes();
        if !causes.is_empty() {
            output.push_str("│  \n");
            output.push_str(&format!("│ {}  \n", "Caused by:".bright_cyan().bold()));
            for cause in causes.iter().take(3) {
                // Limit to top 3
                output.push_str(&format!("│   • {}  \n", cause.white()));
            }
        }

        // Suggested fixes
        let fixes = self.error.suggested_fixes();
        if !fixes.is_empty() {
            output.push_str("│  \n");
            output.push_str(&format!("│ {}  \n", "How to fix:".bright_green().bold()));
            for (i, fix) in fixes.iter().enumerate().take(3) {
                // Limit to top 3
                output.push_str(&format!("│   {}. {}  \n", i + 1, fix.white()));
            }
        }

        // Current configuration
        if let Some(config) = self.error.current_config() {
            output.push_str("│  \n");
            output.push_str(&format!("│ {}  \n", "Configuration:".bright_cyan().bold()));
            for (key, value) in config {
                output.push_str(&format!(
                    "│   • {}: {}  \n",
                    key.bright_white(),
                    value.yellow()
                ));
            }
        }

        // Documentation link
        if let Some(url) = self.error.docs_url() {
            output.push_str("│  \n");
            output.push_str(&format!(
                "│ {}: {}  \n",
                "Documentation".bright_cyan().bold(),
                url.blue().underline()
            ));
        }

        // Bottom border
        output.push_str(&format!("{}\n", "└─".repeat(30).bright_red()));

        output
    }

    /// Format backtrace (if available)
    fn format_backtrace(&self) -> Option<String> {
        self.show_backtrace.then(|| {
            format!(
                "Stack Trace (reporting call):\n{}",
                Backtrace::force_capture()
            )
        })
    }
}

impl<'a> fmt::Display for DevErrorDisplay<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.format_terminal())
    }
}

/// Format error for development console
pub fn format_dev_error(error: &RustForgeError) -> String {
    DevErrorDisplay::new(error).format_terminal()
}

/// Format error with full backtrace
pub fn format_dev_error_verbose(error: &RustForgeError) -> String {
    DevErrorDisplay::new(error)
        .with_backtrace()
        .format_terminal()
}

/// Format error without code snippet (for logs)
pub fn format_dev_error_compact(error: &RustForgeError) -> String {
    DevErrorDisplay::new(error)
        .without_code_snippet()
        .format_terminal()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::error::DatabaseError;

    #[test]
    fn test_dev_display_creation() {
        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        let display = DevErrorDisplay::new(&err);
        assert!(!display.show_backtrace);
        assert!(display.source_root.is_none());
    }

    #[test]
    fn test_dev_display_without_backtrace() {
        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        let display = DevErrorDisplay::new(&err).without_backtrace();
        assert!(!display.show_backtrace);
    }

    #[test]
    fn test_format_terminal() {
        let db_err = DatabaseError::connection("localhost:5432", "rustforge_dev", "postgres");
        let err = RustForgeError::Database(db_err);

        let output = DevErrorDisplay::new(&err).format_terminal();

        // Should contain key elements (without color codes in test)
        assert!(!output.is_empty());
    }

    #[test]
    fn test_format_dev_error() {
        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        let formatted = format_dev_error(&err);
        assert!(!formatted.is_empty());
    }

    #[test]
    fn test_format_compact() {
        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        let formatted = format_dev_error_compact(&err);
        assert!(!formatted.is_empty());
    }

    #[test]
    fn real_source_and_trace_are_explicit_local_options() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("fixture.rs");
        std::fs::write(&source, "first line\nreal fixture source\nlast line").unwrap();
        let context =
            crate::ErrorContext::new().with_location(crate::ErrorLocation::new("fixture.rs", 2, 1));
        let error = RustForgeError::Database(
            DatabaseError::connection("local", "db", "user").with_context(context),
        );
        let default = DevErrorDisplay::new(&error).format_terminal();
        assert!(!default.contains("real fixture source"));
        assert!(!default.contains("Stack Trace"));
        let local = DevErrorDisplay::new(&error)
            .with_source_root(root.path())
            .with_backtrace()
            .format_terminal();
        assert!(local.contains("real fixture source"));
        assert!(local.contains("Stack Trace (reporting call)"));
    }
}
