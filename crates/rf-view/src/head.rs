//! Request-local document metadata for Tera layouts and other HTML renderers.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::Value;
use thiserror::Error;

/// Invalid metadata supplied by application code.
#[derive(Debug, Error)]
pub enum HeadError {
    #[error(
        "metadata names must use ASCII letters, digits, colons, periods, hyphens or underscores"
    )]
    InvalidName,
    #[error(
        "metadata URL must be an absolute HTTP or HTTPS URL without credentials or a fragment"
    )]
    InvalidUrl,
    #[error("link targets must be absolute HTTP(S) URLs or paths within the current origin")]
    InvalidLink,
    #[error("link attribute is unsupported; use as, crossorigin, hreflang, media, sizes, title, type or color")]
    InvalidLinkAttribute,
    #[error("JSON-LD must be an object or array")]
    InvalidJsonLd,
}

#[derive(Debug, Clone)]
enum Setting<T> {
    Set(T),
    Remove,
}

/// One validated document link, such as an icon or a font preload.
#[derive(Debug, Clone)]
pub struct HeadLink {
    rel: String,
    href: String,
    attributes: BTreeMap<String, String>,
}

impl HeadLink {
    pub fn new(rel: &str, href: impl Into<String>) -> Result<Self, HeadError> {
        let rel = normalize_name(rel)?;
        let href = href.into();
        let valid_local = href.starts_with('/')
            && !href.starts_with("//")
            && !href.contains(['\\', '#'])
            && href.parse::<http::uri::PathAndQuery>().is_ok()
            && !href.chars().any(|ch| ch.is_whitespace() || ch.is_control());
        if !valid_local && validate_url(&href).is_err() {
            return Err(HeadError::InvalidLink);
        }
        Ok(Self {
            rel,
            href,
            attributes: BTreeMap::new(),
        })
    }

    /// Add a link attribute. Attribute values are always escaped.
    pub fn attribute(mut self, name: &str, value: impl Into<String>) -> Result<Self, HeadError> {
        let name = normalize_name(name)?;
        match name.as_str() {
            "as" | "crossorigin" | "hreflang" | "media" | "sizes" | "title" | "type" | "color" => {
                self.attributes.insert(name, value.into());
                Ok(self)
            }
            _ => Err(HeadError::InvalidLinkAttribute),
        }
    }

    fn render(&self, html: &mut String) {
        let _ = write!(
            html,
            r#"<link rel="{}" href="{}""#,
            self.rel,
            tera::escape_html(&self.href)
        );
        for (name, value) in &self.attributes {
            let _ = write!(html, r#" {name}="{}""#, tera::escape_html(value));
        }
        html.push_str(">\n");
    }
}

/// A page's HTML metadata or a layer of overrides, with no global mutable state.
///
/// Apply each higher-priority layer with [`Head::overlay`]. A layer overrides
/// only the fields or keys it defines. Removal methods also override defaults.
#[derive(Debug, Default, Clone)]
pub struct Head {
    title: Option<Setting<String>>,
    canonical: Option<Setting<String>>,
    meta: BTreeMap<String, Setting<String>>,
    open_graph: BTreeMap<String, Setting<String>>,
    json_ld: BTreeMap<String, Setting<Value>>,
    links: BTreeMap<String, Setting<HeadLink>>,
    theme_colors: BTreeMap<Option<String>, Setting<String>>,
    twitter_defaults: Option<bool>,
}

impl Head {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn title(mut self, value: impl Into<String>) -> Self {
        self.title = Some(Setting::Set(value.into()));
        self
    }

    pub fn clear_title(mut self) -> Self {
        self.title = Some(Setting::Remove);
        self
    }

    pub fn description(mut self, value: impl Into<String>) -> Self {
        self.meta
            .insert("description".into(), Setting::Set(value.into()));
        self
    }

    pub fn robots(mut self, value: impl Into<String>) -> Self {
        self.meta
            .insert("robots".into(), Setting::Set(value.into()));
        self
    }

    pub fn canonical(mut self, url: impl Into<String>) -> Result<Self, HeadError> {
        let url = url.into();
        validate_url(&url)?;
        self.canonical = Some(Setting::Set(url));
        Ok(self)
    }

    pub fn clear_canonical(mut self) -> Self {
        self.canonical = Some(Setting::Remove);
        self
    }

    /// Add a `<meta name="…">` tag. Names are matched case-insensitively.
    pub fn meta(mut self, name: &str, value: impl Into<String>) -> Result<Self, HeadError> {
        self.meta
            .insert(normalize_name(name)?, Setting::Set(value.into()));
        Ok(self)
    }

    pub fn remove_meta(mut self, name: &str) -> Result<Self, HeadError> {
        self.meta.insert(normalize_name(name)?, Setting::Remove);
        Ok(self)
    }

    /// Set an Open Graph property such as `title` or `og:image`.
    pub fn open_graph(mut self, name: &str, value: impl Into<String>) -> Result<Self, HeadError> {
        let name = normalize_og_name(name)?;
        let value = value.into();
        if matches!(
            name.as_str(),
            "url"
                | "image"
                | "image:url"
                | "image:secure_url"
                | "audio"
                | "audio:url"
                | "audio:secure_url"
                | "video"
                | "video:url"
                | "video:secure_url"
        ) {
            validate_url(&value)?;
        }
        self.open_graph.insert(name, Setting::Set(value));
        Ok(self)
    }

    pub fn remove_open_graph(mut self, name: &str) -> Result<Self, HeadError> {
        self.open_graph
            .insert(normalize_og_name(name)?, Setting::Remove);
        Ok(self)
    }

    /// Add JSON-LD under a key used solely for merging. An overlay with the
    /// same key replaces the whole document. The key never appears in HTML.
    pub fn json_ld(mut self, key: &str, value: Value) -> Result<Self, HeadError> {
        if !value.is_object() && !value.is_array() {
            return Err(HeadError::InvalidJsonLd);
        }
        self.json_ld
            .insert(normalize_name(key)?, Setting::Set(value));
        Ok(self)
    }

    pub fn remove_json_ld(mut self, key: &str) -> Result<Self, HeadError> {
        self.json_ld.insert(normalize_name(key)?, Setting::Remove);
        Ok(self)
    }

    /// Add a document link under a stable identifier used when overlaying metadata.
    pub fn link(mut self, key: &str, link: HeadLink) -> Result<Self, HeadError> {
        self.links.insert(normalize_name(key)?, Setting::Set(link));
        Ok(self)
    }

    pub fn remove_link(mut self, key: &str) -> Result<Self, HeadError> {
        self.links.insert(normalize_name(key)?, Setting::Remove);
        Ok(self)
    }

    pub fn theme_color(mut self, color: impl Into<String>, media: Option<&str>) -> Self {
        self.theme_colors
            .insert(media.map(str::to_owned), Setting::Set(color.into()));
        self
    }

    pub fn remove_theme_color(mut self, media: Option<&str>) -> Self {
        self.theme_colors
            .insert(media.map(str::to_owned), Setting::Remove);
        self
    }

    /// Fill unspecified Twitter card fields from the final Open Graph metadata.
    pub fn twitter_from_open_graph(mut self, enabled: bool) -> Self {
        self.twitter_defaults = Some(enabled);
        self
    }

    pub fn twitter(mut self, name: &str, content: impl Into<String>) -> Result<Self, HeadError> {
        let name = normalize_name(name)?;
        let name = normalize_name(name.strip_prefix("twitter:").unwrap_or(&name))?;
        let content = content.into();
        if matches!(name.as_str(), "image" | "player" | "player:stream") {
            validate_url(&content)?;
        }
        self.meta
            .insert(format!("twitter:{name}"), Setting::Set(content));
        Ok(self)
    }

    /// Add schema.org breadcrumbs using absolute page URLs.
    pub fn breadcrumbs(
        self,
        key: &str,
        items: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Result<Self, HeadError> {
        let list = items
            .into_iter()
            .enumerate()
            .map(|(index, (name, href))| {
                let href = href.into();
                validate_url(&href)?;
                Ok(serde_json::json!({
                    "@type": "ListItem",
                    "position": index + 1,
                    "name": name.into(),
                    "item": href,
                }))
            })
            .collect::<Result<Vec<_>, HeadError>>()?;
        self.json_ld(
            key,
            serde_json::json!({
                "@context": "https://schema.org",
                "@type": "BreadcrumbList",
                "itemListElement": list,
            }),
        )
    }

    /// Apply higher-priority fields without changing any other fields.
    pub fn overlay(mut self, higher: Self) -> Self {
        self.title = higher.title.or(self.title);
        self.canonical = higher.canonical.or(self.canonical);
        self.meta.extend(higher.meta);
        self.open_graph.extend(higher.open_graph);
        self.json_ld.extend(higher.json_ld);
        self.links.extend(higher.links);
        self.theme_colors.extend(higher.theme_colors);
        self.twitter_defaults = higher.twitter_defaults.or(self.twitter_defaults);
        self
    }

    /// Render a fragment for a layout's `<head>`. The renderer escapes all
    /// attribute values and prevents JSON-LD from terminating its script tag.
    pub fn render(&self) -> String {
        let mut html = String::new();
        if let Some(Setting::Set(title)) = &self.title {
            let _ = writeln!(html, "<title>{}</title>", tera::escape_html(title));
        }
        if let Some(Setting::Set(url)) = &self.canonical {
            let _ = writeln!(
                html,
                "<link rel=\"canonical\" href=\"{}\">",
                tera::escape_html(url)
            );
        }
        for (name, setting) in &self.meta {
            if let Setting::Set(content) = setting {
                let _ = writeln!(
                    html,
                    "<meta name=\"{name}\" content=\"{}\">",
                    tera::escape_html(content)
                );
            }
        }
        for (name, setting) in &self.open_graph {
            if let Setting::Set(content) = setting {
                let _ = writeln!(
                    html,
                    "<meta property=\"og:{name}\" content=\"{}\">",
                    tera::escape_html(content)
                );
            }
        }
        if self.twitter_defaults == Some(true) {
            let title = match self.title.as_ref() {
                Some(Setting::Set(title)) => Some(title.as_str()),
                _ => None,
            };
            for (name, fallback) in [
                ("title", title),
                ("description", metadata_value(&self.meta, "description")),
                ("image", None),
                ("image:alt", None),
            ] {
                let twitter = format!("twitter:{name}");
                if !self.meta.contains_key(&twitter) {
                    if let Some(value) = metadata_value(&self.open_graph, name).or(fallback) {
                        let _ = writeln!(
                            html,
                            r#"<meta name="{twitter}" content="{}">"#,
                            tera::escape_html(value)
                        );
                    }
                }
            }
            if !self.meta.contains_key("twitter:card") {
                let _ = writeln!(html, r#"<meta name="twitter:card" content="summary">"#);
            }
        }
        for (media, setting) in self
            .theme_colors
            .iter()
            .filter(|(media, _)| media.is_some())
            .chain(self.theme_colors.get_key_value(&None))
        {
            if let Setting::Set(color) = setting {
                let _ = write!(
                    html,
                    r#"<meta name="theme-color" content="{}""#,
                    tera::escape_html(color)
                );
                if let Some(media) = media {
                    let _ = write!(html, r#" media="{}""#, tera::escape_html(media));
                }
                html.push_str(">\n");
            }
        }
        for setting in self.links.values() {
            if let Setting::Set(link) = setting {
                link.render(&mut html);
            }
        }
        for setting in self.json_ld.values() {
            if let Setting::Set(value) = setting {
                let json = value
                    .to_string()
                    .replace('<', "\\u003c")
                    .replace('>', "\\u003e")
                    .replace('&', "\\u0026")
                    .replace('\u{2028}', "\\u2028")
                    .replace('\u{2029}', "\\u2029");
                let _ = writeln!(html, "<script type=\"application/ld+json\">{json}</script>");
            }
        }
        html
    }
}

fn metadata_value<'a>(
    entries: &'a BTreeMap<String, Setting<String>>,
    name: &str,
) -> Option<&'a str> {
    match entries.get(name) {
        Some(Setting::Set(value)) => Some(value),
        _ => None,
    }
}

fn normalize_name(name: &str) -> Result<String, HeadError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":.-_".contains(&byte))
    {
        return Err(HeadError::InvalidName);
    }
    Ok(name.to_ascii_lowercase())
}

fn normalize_og_name(name: &str) -> Result<String, HeadError> {
    let name = normalize_name(name)?;
    normalize_name(name.strip_prefix("og:").unwrap_or(&name))
}

fn validate_url(value: &str) -> Result<(), HeadError> {
    let uri = value
        .parse::<http::Uri>()
        .map_err(|_| HeadError::InvalidUrl)?;
    let valid = matches!(uri.scheme_str(), Some("http" | "https"))
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
        && uri.host().is_some_and(|host| !host.is_empty())
        && !value.contains(['\\', '#'])
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control());
    if valid {
        Ok(())
    } else {
        Err(HeadError::InvalidUrl)
    }
}
