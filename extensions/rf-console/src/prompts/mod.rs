//! Interactive terminal input with explicit non-interactive policies.
//!
//! Use the same key processing code for scripted tests and a real terminal.
//! A detached terminal never silently confirms a choice. Secrets are neither
//! displayed nor put into the transcript.
//!
//! ```
//! use rf_console::prompts::{Key, Prompts, Question};
//! let mut form = Prompts::scripted([Key::Char('1'), Key::Char('7'), Key::Enter]);
//! let count = form.number(Question::new("Workers").required(), 1..=32)?;
//! assert_eq!(count, 17);
//! # Ok::<_, rf_console::prompts::PromptError>(())
//! ```
mod choices;
mod edit;
mod output;

pub use console::Key;
use console::Term;
use std::{
    collections::VecDeque,
    fmt,
    io::{self, IsTerminal},
};
use thiserror::Error;
use zeroize::Zeroizing;

pub type Result<T> = std::result::Result<T, PromptError>;

#[derive(Debug, Error)]
pub enum PromptError {
    #[error("interactive input requires a terminal or explicit answers")]
    NonInteractive,
    #[error("no scripted key remaining")]
    Exhausted,
    #[error("input cancelled")]
    Cancelled,
    #[error("return to the previous field")]
    Back,
    #[error("invalid prompt configuration: {0}")]
    Invalid(&'static str),
    #[error("invalid default value: {0}")]
    InvalidDefault(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Deliberately omits Display, serialization and unprotected access through Deref.
pub struct Secret(Zeroizing<String>);
impl Secret {
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}
type Validator<'a> = Box<dyn Fn(&str) -> std::result::Result<(), String> + 'a>;
type Transform<'a> = Box<dyn Fn(String) -> String + 'a>;

/// A transform runs before required checks and custom validation.
pub struct Question<'a> {
    label: &'a str,
    hint: Option<&'a str>,
    placeholder: Option<&'a str>,
    default: Option<String>,
    required: bool,
    validator: Option<Validator<'a>>,
    transform: Option<Transform<'a>>,
    limit: usize,
}
impl<'a> From<&'a str> for Question<'a> {
    fn from(label: &'a str) -> Self {
        Self::new(label)
    }
}
impl<'a> Question<'a> {
    pub fn new(label: &'a str) -> Self {
        Self {
            label,
            hint: None,
            placeholder: None,
            default: None,
            required: false,
            validator: None,
            transform: None,
            limit: 65536,
        }
    }
    pub fn hint(mut self, hint: &'a str) -> Self {
        self.hint = Some(hint);
        self
    }
    pub fn placeholder(mut self, text: &'a str) -> Self {
        self.placeholder = Some(text);
        self
    }
    pub fn default(mut self, value: impl Into<String>) -> Self {
        self.default = Some(value.into());
        self
    }
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
    pub fn max_bytes(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }
    pub fn transform(mut self, f: impl Fn(String) -> String + 'a) -> Self {
        self.transform = Some(Box::new(f));
        self
    }
    pub fn validate(mut self, f: impl Fn(&str) -> std::result::Result<(), String> + 'a) -> Self {
        self.validator = Some(Box::new(f));
        self
    }
    fn check(&self, s: &str) -> std::result::Result<(), String> {
        if s.len() > self.limit {
            return Err("Input is too long.".into());
        }
        if self.required && s.trim().is_empty() {
            return Err("A value is required.".into());
        }
        if let Some(validate) = &self.validator {
            validate(s)?;
        }
        Ok(())
    }
}
enum Source {
    Terminal(Term),
    Script { keys: VecDeque<Key>, output: String },
    Defaults,
    Detached,
}

pub struct Prompts {
    source: Source,
}
impl Default for Prompts {
    fn default() -> Self {
        Self::terminal()
    }
}

fn visible(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

impl Prompts {
    pub fn terminal() -> Self {
        let term = Term::stderr();
        let source = if io::stdin().is_terminal() && term.is_term() {
            Source::Terminal(term)
        } else {
            Source::Detached
        };
        Self { source }
    }
    /// Use declared defaults only. Missing answers and passwords are errors.
    pub fn defaults() -> Self {
        Self {
            source: Source::Defaults,
        }
    }
    pub fn scripted(keys: impl IntoIterator<Item = Key>) -> Self {
        Self {
            source: Source::Script {
                keys: keys.into_iter().collect(),
                output: String::new(),
            },
        }
    }
    pub fn transcript(&self) -> Option<&str> {
        match &self.source {
            Source::Script { output, .. } => Some(output),
            _ => None,
        }
    }
    pub fn remaining_keys(&self) -> Option<usize> {
        match &self.source {
            Source::Script { keys, .. } => Some(keys.len()),
            _ => None,
        }
    }
    fn key(&mut self) -> Result<Key> {
        let key = match &mut self.source {
            Source::Terminal(term) => term.read_key_raw()?,
            Source::Script { keys, .. } => keys.pop_front().ok_or(PromptError::Exhausted)?,
            _ => return Err(PromptError::NonInteractive),
        };
        match key {
            Key::CtrlC | Key::Char('\u{3}') => Err(PromptError::Cancelled),
            Key::BackTab | Key::Escape => Err(PromptError::Back),
            other => Ok(other),
        }
    }
    fn line(&mut self, text: &str) -> Result<()> {
        let text = visible(text);
        match &mut self.source {
            Source::Terminal(term) => term.write_line(&text)?,
            Source::Script { output, .. } => {
                output.push_str(&text);
                output.push('\n');
            }
            Source::Detached | Source::Defaults => Term::stderr().write_line(&text)?,
        }
        Ok(())
    }
    fn label(&mut self, q: &Question<'_>) -> Result<()> {
        if matches!(self.source, Source::Detached) {
            return Err(PromptError::NonInteractive);
        }
        if matches!(self.source, Source::Defaults) {
            return Ok(());
        }
        self.line(q.label)?;
        if let Some(hint) = q.hint {
            self.line(hint)?;
        }
        Ok(())
    }
    /// Redraw one line. Keep the output within the terminal width, including
    /// wide characters, to avoid erasing unrelated lines during editing.
    fn draw(&self, text: &str) -> Result<()> {
        if let Source::Terminal(term) = &self.source {
            term.clear_line()?;
            let width = usize::from(term.size().1).saturating_sub(1).max(1);
            let clean = visible(text);
            term.write_str(&console::truncate_str(&clean, width, ""))?;
            term.flush()?;
        }
        Ok(())
    }
    fn clear_line(&self) -> Result<()> {
        if let Source::Terminal(term) = &self.source {
            term.clear_line()?;
        }
        Ok(())
    }
    fn read(&mut self, display: &str) -> Result<Key> {
        self.draw(display)?;
        let key = self.key();
        self.clear_line()?;
        key
    }
    pub fn confirm(&mut self, label: &str, default: bool) -> Result<bool> {
        if matches!(self.source, Source::Defaults) {
            return Ok(default);
        }
        self.label(&Question::new(label))?;
        let mut selected = default;
        loop {
            match self.read(if selected { "[Y]es / no" } else { "yes / [N]o" })? {
                Key::Char('y' | 'Y') => {
                    selected = true;
                    break;
                }
                Key::Char('n' | 'N') => {
                    selected = false;
                    break;
                }
                Key::ArrowLeft | Key::ArrowRight | Key::Tab | Key::Char(' ') => {
                    selected = !selected
                }
                Key::Enter => break,
                _ => {}
            }
        }
        self.line(if selected { "yes" } else { "no" })?;
        Ok(selected)
    }
    pub fn pause(&mut self, label: &str) -> Result<()> {
        if matches!(self.source, Source::Defaults) {
            return Ok(());
        }
        self.label(&Question::new(label))?;
        while self.key()? != Key::Enter {}
        Ok(())
    }
    /// Build a typed, conditional form. Escape/Shift+Tab revisits the previous
    /// question and drops its value. Each step may inspect previous answers.
    pub fn form<T>(
        &mut self,
        steps: usize,
        mut ask: impl FnMut(&mut Self, usize, &[T]) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut answers = Vec::new();
        while answers.len() < steps {
            match ask(self, answers.len(), &answers) {
                Ok(value) => answers.push(value),
                Err(PromptError::Back) if !answers.is_empty() => {
                    answers.pop();
                }
                Err(e) => return Err(e),
            }
        }
        Ok(answers)
    }
}
