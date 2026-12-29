use super::{visible, PromptError, Prompts, Result, Source};
use indicatif::{ProgressBar, ProgressStyle};
use std::{fmt::Display, io::Write, time::Duration};

impl Prompts {
    pub fn message(&mut self, message: &str) -> Result<()> {
        for line in message.lines() {
            self.line(line)?;
        }
        Ok(())
    }
    pub fn callout(&mut self, level: &str, title: &str, message: &str) -> Result<()> {
        self.line(&format!("[{level}] {title}"))?;
        for line in message.lines() {
            self.line(&format!("  {line}"))?;
        }
        Ok(())
    }
    pub fn info(&mut self, text: &str) -> Result<()> {
        self.line(&format!("[info] {text}"))
    }
    pub fn warning(&mut self, text: &str) -> Result<()> {
        self.line(&format!("[warning] {text}"))
    }
    pub fn error(&mut self, text: &str) -> Result<()> {
        self.line(&format!("[error] {text}"))
    }
    pub fn note(&mut self, text: &str) -> Result<()> {
        self.line(&format!("[note] {text}"))
    }
    pub fn alert(&mut self, text: &str) -> Result<()> {
        self.line(&format!("[alert] {text}"))
    }
    pub fn table<S: AsRef<str>>(&mut self, headers: &[S], rows: &[Vec<S>]) -> Result<()> {
        if headers.is_empty() || rows.iter().any(|r| r.len() != headers.len()) {
            return Err(PromptError::Invalid("table rows must match headers"));
        }
        let clean = |row: &[S]| {
            row.iter()
                .map(|s| visible(s.as_ref()))
                .collect::<Vec<String>>()
        };
        let mut table = crate::Table::new().with_headers(clean(headers));
        for row in rows {
            table.add_row_strings(clean(row));
        }
        self.message(&console::strip_ansi_codes(&table.render()))
    }
    pub fn title(&self, title: &str) {
        if let Source::Terminal(term) = &self.source {
            term.set_title(visible(title));
        }
    }
    pub fn clear(&self) -> Result<()> {
        if let Source::Terminal(term) = &self.source {
            term.clear_screen()?;
        }
        Ok(())
    }
    pub fn spin<T>(&mut self, label: &str, work: impl FnOnce() -> T) -> Result<T> {
        if !matches!(self.source, Source::Terminal(_)) {
            self.line(label)?;
            return Ok(work());
        }
        let progress = ProgressBar::new_spinner().with_message(visible(label));
        progress.enable_steady_tick(Duration::from_millis(90));
        let result = work();
        progress.finish_and_clear();
        Ok(result)
    }
    pub fn task<T, E>(
        &mut self,
        label: &str,
        work: impl FnOnce() -> std::result::Result<T, E>,
    ) -> Result<std::result::Result<T, E>> {
        let result = self.spin(label, work)?;
        self.line(&format!(
            "[{}] {label}",
            if result.is_ok() { "done" } else { "failed" }
        ))?;
        Ok(result)
    }
    pub fn progress<I: IntoIterator, R>(
        &mut self,
        label: &str,
        items: I,
        mut work: impl FnMut(I::Item) -> R,
    ) -> Result<Vec<R>>
    where
        I::IntoIter: ExactSizeIterator,
    {
        let iter = items.into_iter();
        let len = iter.len();
        let progress = if matches!(self.source, Source::Terminal(_)) {
            let style = ProgressStyle::with_template("{msg} {wide_bar} {pos}/{len}")
                .expect("static progress format");
            ProgressBar::new(len as u64)
                .with_message(visible(label))
                .with_style(style)
        } else {
            ProgressBar::hidden()
        };
        let mut output = Vec::new();
        for item in iter {
            output.push(work(item));
            progress.inc(1);
        }
        progress.finish_and_clear();
        self.line(&format!("{label} {len}/{len}"))?;
        Ok(output)
    }
    /// Flush fragments as they arrive. Preserve newlines, discarding terminal
    /// controls in the stream. Scripted runs retain a transcript instead.
    pub fn stream(&mut self, parts: impl IntoIterator<Item = impl Display>) -> Result<()> {
        for item in parts {
            let clean: String = item
                .to_string()
                .chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .collect();
            match &mut self.source {
                Source::Script { output, .. } => output.push_str(&clean),
                Source::Terminal(term) => {
                    term.write_str(&clean)?;
                    term.flush()?;
                }
                _ => {
                    let mut stderr = std::io::stderr().lock();
                    stderr.write_all(clean.as_bytes())?;
                    stderr.flush()?;
                }
            }
        }
        Ok(())
    }
}
