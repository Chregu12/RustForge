use crate::colors::Colorize;
use crate::panel::{Panel, PanelStyle};

/// Print an info message
pub fn info(message: &str) {
    println!("{} {}", "ℹ".cyan().bold(), message);
}

/// Print a success message
pub fn success(message: &str) {
    println!("{} {}", "✓".green().bold(), message);
}

/// Print a warning message
pub fn warning(message: &str) {
    println!("{} {}", "⚠".yellow().bold(), message);
}

/// Print an error message
pub fn error(message: &str) {
    eprintln!("{} {}", "✗".red().bold(), message);
}

/// Print a debug message
pub fn debug(message: &str) {
    println!("{} {}", "⚙".bright_black().bold(), message);
}

/// Print a header/section title
pub fn header(message: &str) {
    println!("{}", render_header(message));
}

fn render_header(message: &str) -> String {
    format!(
        "\n{}\n{}",
        message.bold().underline(),
        "=".repeat(message.chars().count())
    )
}

/// Print a simple line
pub fn line(message: &str) {
    println!("{}", message);
}

/// Print a blank line
#[allow(dead_code)]
pub fn blank() {
    println!();
}

/// Print a section with a panel
#[allow(dead_code)]
pub fn section(title: &str, content: &str) {
    Panel::new(content)
        .with_title(title)
        .with_style(PanelStyle::Rounded)
        .print();
}

/// Print a comment (dimmed text)
#[allow(dead_code)]
pub fn comment(message: &str) {
    println!("{}", message.dim());
}

/// Print a question
#[allow(dead_code)]
pub fn question(message: &str) {
    println!("{} {}", "?".blue().bold(), message);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_length_counts_characters_instead_of_utf8_bytes() {
        let output = render_header("Grüße");
        assert!(output.contains("Grüße"));
        assert_eq!(output.lines().last(), Some("====="));
    }
}
