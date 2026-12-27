use super::{Key, PromptError, Prompts, Question, Result, Secret, Source};
use std::ops::RangeInclusive;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

fn prev(s: &str, caret: usize) -> usize {
    s[..caret]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}
fn next(s: &str, caret: usize) -> usize {
    caret + s[caret..].graphemes(true).next().map_or(0, str::len)
}
fn display_edit(buffer: &str, caret: usize, width: usize) -> String {
    let mut units = Vec::new();
    let mut used = 0;
    for g in buffer[..caret].graphemes(true).rev() {
        used += g.width().max(1);
        if used > width.saturating_sub(5) {
            break;
        }
        units.push(if g == "\n" { "↵" } else { g });
    }
    let mut result = String::from("> ");
    if units.iter().map(|s| s.len()).sum::<usize>() < caret && used > width.saturating_sub(5) {
        result.push('…');
    }
    result.extend(units.into_iter().rev());
    result.push('│');
    result.push_str(&buffer[caret..].replace('\n', "↵"));
    result
}
impl Prompts {
    pub fn text<'a>(&mut self, q: impl Into<Question<'a>>) -> Result<String> {
        self.input(q.into(), false, |_| Vec::new(), false, |_| Ok(()))
    }
    /// Enter inserts a line break. Tab or Ctrl+D submits all lines.
    pub fn textarea<'a>(&mut self, q: impl Into<Question<'a>>) -> Result<String> {
        self.input(q.into(), true, |_| Vec::new(), false, |_| Ok(()))
    }
    pub fn number<'a>(
        &mut self,
        q: impl Into<Question<'a>>,
        range: RangeInclusive<i64>,
    ) -> Result<i64> {
        if range.is_empty() {
            return Err(PromptError::Invalid("empty number range"));
        }
        let value = self.input(
            q.into(),
            false,
            |_| Vec::new(),
            false,
            |value| {
                if value.parse::<i64>().is_ok_and(|n| range.contains(&n)) {
                    Ok(())
                } else {
                    Err(format!(
                        "Enter a whole number from {} to {}.",
                        range.start(),
                        range.end()
                    ))
                }
            },
        )?;
        value
            .parse()
            .map_err(|_| PromptError::Invalid("invalid integer"))
    }
    pub fn decimal<'a>(
        &mut self,
        q: impl Into<Question<'a>>,
        range: RangeInclusive<f64>,
    ) -> Result<f64> {
        if range.is_empty() {
            return Err(PromptError::Invalid("empty decimal range"));
        }
        let value = self.input(
            q.into(),
            false,
            |_| Vec::new(),
            false,
            |value| {
                if value
                    .parse::<f64>()
                    .is_ok_and(|n| n.is_finite() && range.contains(&n))
                {
                    Ok(())
                } else {
                    Err("Enter a decimal in the allowed range.".to_owned())
                }
            },
        )?;
        value
            .parse()
            .map_err(|_| PromptError::Invalid("invalid number"))
    }
    /// Suggestions may come from a filtered data source. Users may enter any value.
    pub fn suggest<'a>(
        &mut self,
        q: impl Into<Question<'a>>,
        suggestions: impl FnMut(&str) -> Vec<String>,
    ) -> Result<String> {
        self.input(q.into(), false, suggestions, false, |_| Ok(()))
    }
    pub fn autocomplete<'a>(
        &mut self,
        q: impl Into<Question<'a>>,
        options: &[impl AsRef<str>],
    ) -> Result<String> {
        self.input(
            q.into(),
            false,
            |query| {
                let prefix = query.to_lowercase();
                options
                    .iter()
                    .map(AsRef::as_ref)
                    .filter(|v| v.to_lowercase().starts_with(&prefix))
                    .take(100)
                    .map(str::to_owned)
                    .collect()
            },
            true,
            |_| Ok(()),
        )
    }

    fn input(
        &mut self,
        q: Question<'_>,
        multiline: bool,
        mut suggestions: impl FnMut(&str) -> Vec<String>,
        complete: bool,
        check: impl Fn(&str) -> std::result::Result<(), String>,
    ) -> Result<String> {
        self.label(&q)?;
        let defaults = matches!(self.source, Source::Defaults);
        if defaults && q.default.is_none() {
            return Err(PromptError::NonInteractive);
        }
        if multiline && !defaults {
            self.line("Enter inserts a line. Tab submits.")?;
        }
        let mut buffer = String::new();
        let mut caret = 0;
        let mut choices = suggestions("");
        let mut chosen = 0;
        let width = match &self.source {
            Source::Terminal(term) => usize::from(term.size().1),
            _ => 80,
        };
        loop {
            let key = if defaults {
                Key::Enter
            } else {
                let mut line = display_edit(&buffer, caret, width);
                if let Some(option) = choices.get(chosen) {
                    line.push_str(&format!("  → {option}"));
                } else if buffer.is_empty() {
                    if let Some(hint) = q.default.as_deref().or(q.placeholder) {
                        line.push_str(hint);
                    }
                }
                self.read(&line)?
            };
            match key {
                Key::ArrowDown | Key::ArrowUp if !choices.is_empty() => {
                    chosen = if key == Key::ArrowUp {
                        (chosen + choices.len() - 1) % choices.len()
                    } else {
                        (chosen + 1) % choices.len()
                    };
                    continue;
                }
                Key::Tab if !multiline => {
                    if let Some(option) = choices.get(chosen).filter(|s| s.len() <= q.limit) {
                        buffer = option.clone();
                        caret = buffer.len();
                    }
                }
                Key::Enter if multiline && !defaults => {
                    if buffer.len() < q.limit {
                        buffer.insert(caret, '\n');
                        caret += 1;
                    }
                }
                Key::Enter | Key::Tab | Key::Char('\u{4}') => {
                    if buffer.is_empty() {
                        buffer = q.default.clone().unwrap_or_default();
                    } else if complete {
                        if let Some(option) = choices.get(chosen) {
                            buffer = option.clone();
                        }
                    }
                    if let Some(transform) = &q.transform {
                        buffer = transform(buffer);
                    }
                    match q.check(&buffer).and_then(|_| check(&buffer)) {
                        Ok(()) => {
                            if !defaults {
                                self.line(&buffer.replace('\n', " ↵ "))?;
                            }
                            return Ok(buffer);
                        }
                        Err(error) if defaults => return Err(PromptError::InvalidDefault(error)),
                        Err(error) => {
                            self.line(&error)?;
                            buffer.clear();
                            caret = 0;
                        }
                    }
                }
                Key::Char(c) if !c.is_control() && buffer.len() + c.len_utf8() <= q.limit => {
                    buffer.insert(caret, c);
                    caret += c.len_utf8();
                }
                Key::Home => {
                    caret = 0;
                    continue;
                }
                Key::End => {
                    caret = buffer.len();
                    continue;
                }
                Key::ArrowLeft => {
                    caret = prev(&buffer, caret);
                    continue;
                }
                Key::ArrowRight => {
                    caret = next(&buffer, caret);
                    continue;
                }
                Key::Del => {
                    buffer.replace_range(caret..next(&buffer, caret), "");
                }
                Key::Backspace => {
                    let start = prev(&buffer, caret);
                    buffer.replace_range(start..caret, "");
                    caret = start;
                }
                _ => continue,
            }
            choices = suggestions(&buffer);
            chosen = 0;
        }
    }

    pub fn password<'a>(&mut self, q: impl Into<Question<'a>>) -> Result<Secret> {
        let q = q.into();
        if q.default.is_some() || q.transform.is_some() {
            return Err(PromptError::Invalid(
                "passwords do not accept defaults or transforms",
            ));
        }
        self.label(&q)?;
        loop {
            let mut secret = Zeroizing::new(String::new());
            match &self.source {
                Source::Terminal(term) => {
                    *secret = term.read_secure_line()?;
                }
                Source::Script { .. } => loop {
                    match self.key()? {
                        Key::Enter => break,
                        Key::Backspace => {
                            secret.pop();
                        }
                        Key::Char(c) if !c.is_control() => secret.push(c),
                        _ => {}
                    }
                },
                _ => return Err(PromptError::NonInteractive),
            }
            if q.check(&secret).is_ok() {
                return Ok(Secret(secret));
            }
            // Never echo a validator message that might include the secret.
            self.line("Password does not meet the requirements.")?;
        }
    }
}
