//! Escaped, accessible navigation for numbered and cursor pagination.

use crate::{CursorPaginatedResponse, PaginationError, PaginationResult, Paginator};
use std::{collections::BTreeSet, fmt::Write};
use url::Url;

/// The URL for a paginator. Filters, fragments, and parameters belonging to
/// other paginators are carried forward.
pub struct PaginationUrl {
    base: Url,
    absolute: bool,
    parameter: String,
}

impl PaginationUrl {
    /// Accept an HTTP(S) URL or a same-origin path starting with one slash.
    pub fn new(base: &str, parameter: impl Into<String>) -> PaginationResult<Self> {
        let parameter = parameter.into();
        if parameter.is_empty()
            || parameter.chars().any(char::is_control)
            || base.chars().any(|ch| ch.is_control() || ch == '\\')
            || base.trim() != base
            || base.starts_with("//")
        {
            return Err(PaginationError::InvalidUrl);
        }

        let absolute = !base.starts_with('/');
        let anchor = Url::parse("https://rustforge.invalid").expect("valid internal URL");
        let mut url = if absolute {
            Url::parse(base)
        } else {
            anchor.join(base)
        }
        .map_err(|_| PaginationError::InvalidUrl)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || (!absolute && url.path().starts_with("//"))
        {
            return Err(PaginationError::InvalidUrl);
        }

        let others: Vec<_> = url
            .query_pairs()
            .filter(|(key, _)| key != parameter.as_str())
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        if !others.is_empty() {
            url.query_pairs_mut().extend_pairs(others);
        }
        Ok(Self {
            base: url,
            absolute,
            parameter,
        })
    }

    pub fn link(&self, value: impl AsRef<str>) -> String {
        let mut url = self.base.clone();
        url.query_pairs_mut()
            .append_pair(&self.parameter, value.as_ref());
        if self.absolute {
            url.to_string()
        } else {
            // URL parser normalizes dot segments. Validation above ensures the
            // resulting path begins with exactly one slash.
            url[url::Position::BeforePath..].to_owned()
        }
    }
}

/// Styles for the generated navigation markup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaginationTheme {
    #[default]
    Tailwind,
    Bootstrap3,
    Bootstrap4,
    Bootstrap5,
}

/// Text labels and display options for pagination navigation.
#[derive(Debug, Clone)]
pub struct PaginationView<'a> {
    pub theme: PaginationTheme,
    pub label: &'a str,
    pub previous: &'a str,
    pub next: &'a str,
    /// Number of numeric links displayed beside the current page.
    pub on_each_side: u16,
}

impl Default for PaginationView<'_> {
    fn default() -> Self {
        Self {
            theme: PaginationTheme::Tailwind,
            label: "Pagination",
            previous: "Previous",
            next: "Next",
            on_each_side: 3,
        }
    }
}

impl PaginationView<'_> {
    /// Render numbered links with a bounded window and ellipses.
    pub fn numbered(&self, page: &Paginator, url: &PaginationUrl) -> String {
        if page.last_page <= 1 && !page.has_prev() {
            return String::new();
        }
        let current = page.current_page.clamp(1, page.last_page.max(1));
        let side = i64::from(self.on_each_side.min(50));
        let start = current.saturating_sub(side).max(1);
        let end = current.saturating_add(side).min(page.last_page);
        let pages: BTreeSet<_> = [1, page.last_page].into_iter().chain(start..=end).collect();

        let mut html = self.open();
        let previous = page
            .prev_page()
            .map(|number| url.link(number.min(page.last_page).to_string()));
        self.item(
            &mut html,
            self.previous,
            previous.as_deref(),
            Some("prev"),
            false,
        );
        let mut last = 0;
        for number in pages {
            if number - last > 1 {
                if number - last == 2 {
                    self.number(&mut html, last + 1, page.current_page, url);
                } else {
                    self.item(&mut html, "…", None, None, false);
                }
            }
            self.number(&mut html, number, page.current_page, url);
            last = number;
        }
        let next = page.next_page().map(|number| url.link(number.to_string()));
        self.item(&mut html, self.next, next.as_deref(), Some("next"), false);
        html.push_str("</ul></nav>");
        html
    }

    /// Render previous and next links for a simple paginator.
    pub fn simple(&self, current: i64, has_next: bool, url: &PaginationUrl) -> String {
        let previous = (current > 1).then(|| url.link((current - 1).to_string()));
        let next = has_next
            .then(|| current.checked_add(1))
            .flatten()
            .map(|page| url.link(page.to_string()));
        self.directional(previous.as_deref(), next.as_deref())
    }

    /// Render previous and next links using opaque cursor tokens.
    pub fn cursor<T>(&self, page: &CursorPaginatedResponse<T>, url: &PaginationUrl) -> String {
        let previous = page.prev_cursor.as_ref().map(|cursor| url.link(cursor));
        let next = page.next_cursor.as_ref().map(|cursor| url.link(cursor));
        self.directional(previous.as_deref(), next.as_deref())
    }

    fn directional(&self, previous: Option<&str>, next: Option<&str>) -> String {
        if previous.is_none() && next.is_none() {
            return String::new();
        }
        let mut html = self.open();
        self.item(&mut html, self.previous, previous, Some("prev"), false);
        self.item(&mut html, self.next, next, Some("next"), false);
        html.push_str("</ul></nav>");
        html
    }

    fn number(&self, html: &mut String, page: i64, current: i64, url: &PaginationUrl) {
        let number = page.to_string();
        if page == current {
            self.item(html, &number, None, None, true);
        } else {
            self.item(html, &number, Some(&url.link(&number)), None, false);
        }
    }

    fn open(&self) -> String {
        let classes = match self.theme {
            PaginationTheme::Tailwind => "inline-flex items-center gap-1",
            PaginationTheme::Bootstrap3
            | PaginationTheme::Bootstrap4
            | PaginationTheme::Bootstrap5 => "pagination",
        };
        format!(
            "<nav aria-label=\"{}\"><ul class=\"{classes}\">",
            escaped(self.label)
        )
    }

    fn item(
        &self,
        html: &mut String,
        label: &str,
        href: Option<&str>,
        rel: Option<&str>,
        current: bool,
    ) {
        let (item, content) = match (self.theme, current, href.is_some()) {
            (PaginationTheme::Tailwind, true, _) => {
                ("", "rounded px-3 py-2 font-semibold bg-gray-200")
            }
            (PaginationTheme::Tailwind, false, true) => ("", "rounded px-3 py-2 hover:bg-gray-100"),
            (PaginationTheme::Tailwind, false, false) => ("", "rounded px-3 py-2 text-gray-500"),
            (PaginationTheme::Bootstrap3, true, _) => ("active", ""),
            (PaginationTheme::Bootstrap3, false, true) => ("", ""),
            (PaginationTheme::Bootstrap3, false, false) => ("disabled", ""),
            (_, true, _) => ("page-item active", "page-link"),
            (_, false, true) => ("page-item", "page-link"),
            (_, false, false) => ("page-item disabled", "page-link"),
        };
        if item.is_empty() {
            html.push_str("<li>");
        } else {
            let _ = write!(html, "<li class=\"{item}\">");
        }
        let label = escaped(label);
        let class = if content.is_empty() {
            String::new()
        } else {
            format!(" class=\"{content}\"")
        };
        if let Some(href) = href {
            let _ = write!(html, "<a{class} href=\"{}\"", escaped(href));
            if let Some(rel) = rel {
                let _ = write!(html, " rel=\"{rel}\"");
            }
            let _ = write!(html, ">{label}</a>");
        } else {
            let state = if current {
                " aria-current=\"page\""
            } else if rel.is_some() {
                " aria-disabled=\"true\""
            } else {
                " aria-hidden=\"true\""
            };
            let _ = write!(html, "<span{class}{state}>{label}</span>");
        }
        html.push_str("</li>");
    }
}

fn escaped(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            character => output.push(character),
        }
    }
    output
}
