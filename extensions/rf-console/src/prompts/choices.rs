use super::{Key, PromptError, Prompts, Question, Result, Source};
use std::{collections::HashSet, fmt::Display, hash::Hash};
use unicode_segmentation::UnicodeSegmentation;

impl Prompts {
    pub fn select<T: Display>(
        &mut self,
        label: &str,
        items: &[T],
        default: Option<usize>,
    ) -> Result<usize> {
        let choices: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, x)| (i, x.to_string()))
            .collect();
        self.choose(label, |_| choices.clone(), false, false, default, true)?
            .pop()
            .ok_or(PromptError::Invalid("expected one selection"))
    }
    pub fn multiselect<T: Display>(
        &mut self,
        label: &str,
        items: &[T],
        defaults: &[bool],
        required: bool,
    ) -> Result<Vec<usize>> {
        if !defaults.is_empty() && defaults.len() != items.len() {
            return Err(PromptError::Invalid("choice and default counts differ"));
        }
        let choices: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, x)| (i, x.to_string()))
            .collect();
        let selected = defaults
            .iter()
            .enumerate()
            .filter_map(|(i, &b)| b.then_some(i));
        let mut ids = self.choose(label, |_| choices.clone(), false, true, selected, required)?;
        ids.sort_unstable();
        Ok(ids)
    }
    /// Fetch (stable id, display label) pairs as the user types.
    pub fn search<T: Clone + Eq + Hash>(
        &mut self,
        label: &str,
        search: impl FnMut(&str) -> Vec<(T, String)>,
    ) -> Result<T> {
        self.choose(label, search, true, false, [], true)?
            .pop()
            .ok_or(PromptError::Invalid("expected one selection"))
    }
    /// Selection survives changes to the search term. Tab toggles the current
    /// item, so a space can still be typed as part of the query.
    pub fn multisearch<T: Clone + Eq + Hash>(
        &mut self,
        label: &str,
        search: impl FnMut(&str) -> Vec<(T, String)>,
        required: bool,
    ) -> Result<Vec<T>> {
        self.choose(label, search, true, true, [], required)
    }
    fn choose<T: Clone + Eq + Hash>(
        &mut self,
        label: &str,
        mut search: impl FnMut(&str) -> Vec<(T, String)>,
        filter: bool,
        multiple: bool,
        defaults: impl IntoIterator<Item = T>,
        required: bool,
    ) -> Result<Vec<T>> {
        if matches!(self.source, Source::Detached) {
            return Err(PromptError::NonInteractive);
        }
        let mut query = String::new();
        let mut selected: Vec<T> = defaults.into_iter().collect();
        if matches!(self.source, Source::Defaults) && selected.is_empty() && required {
            return Err(PromptError::NonInteractive);
        }
        let mut options = search(&query);
        if !filter && options.is_empty() {
            return Err(PromptError::Invalid("options are empty"));
        }
        if selected
            .iter()
            .any(|id| !options.iter().any(|(k, _)| k == id))
        {
            return Err(PromptError::Invalid("default is not one of the choices"));
        }
        if matches!(self.source, Source::Defaults) {
            return Ok(selected);
        }
        let hint = match (filter, multiple) {
            (true, true) => "Type to search. Arrows move, Tab toggles, Enter submits.",
            (true, false) => "Type to search. Arrows move, Enter selects.",
            (false, true) => "Arrows move, Space toggles, Enter submits.",
            (false, false) => "Arrows move, Enter selects.",
        };
        self.label(&Question::new(label).hint(hint))?;
        let mut index = if multiple {
            0
        } else {
            options
                .iter()
                .position(|(id, _)| selected.contains(id))
                .unwrap_or(0)
        };
        let mut changed = true;
        loop {
            if changed {
                let mut seen = HashSet::new();
                if !options.iter().all(|(id, _)| seen.insert(id)) {
                    return Err(PromptError::Invalid("duplicate selection id"));
                }
                changed = false;
            }
            let current = options.get(index);
            let prompt = if let Some((id, value)) = current {
                let mark = if !multiple {
                    String::new()
                } else {
                    format!(
                        "[{}] {} selected",
                        if selected.contains(id) { "x" } else { " " },
                        selected.len()
                    )
                };
                format!("{query}  {}/{} {mark}  {value}", index + 1, options.len())
            } else {
                format!("{query}  No matches")
            };
            match self.read(&prompt)? {
                Key::ArrowDown if !options.is_empty() => index = (index + 1) % options.len(),
                Key::ArrowUp if !options.is_empty() => {
                    index = (index + options.len() - 1) % options.len()
                }
                Key::Home => index = 0,
                Key::End => index = options.len().saturating_sub(1),
                Key::PageDown => index = (index + 8).min(options.len().saturating_sub(1)),
                Key::PageUp => index = index.saturating_sub(8),
                Key::Enter if multiple => {
                    if required && selected.is_empty() {
                        self.line("Choose at least one item.")?;
                        continue;
                    }
                    self.line(&format!("{} selected", selected.len()))?;
                    return Ok(selected);
                }
                Key::Enter => {
                    if let Some((id, item)) = current {
                        self.line(item)?;
                        return Ok(vec![id.clone()]);
                    }
                }
                key if multiple && (key == Key::Tab || (!filter && key == Key::Char(' '))) => {
                    if let Some((id, _)) = current {
                        if let Some(pos) = selected.iter().position(|k| k == id) {
                            selected.remove(pos);
                        } else {
                            selected.push(id.clone());
                        }
                    }
                }
                Key::Char(c) if filter && !c.is_control() && query.len() + c.len_utf8() <= 1024 => {
                    query.push(c);
                    options = search(&query);
                    index = 0;
                    changed = true;
                }
                Key::Backspace if filter => {
                    if let Some((idx, _)) = query.grapheme_indices(true).next_back() {
                        query.truncate(idx);
                        options = search(&query);
                        index = 0;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
    }
}
