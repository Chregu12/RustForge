//! Request-local document metadata. Use [`Head`] from a handler and render
//! the resolved tags inside the document's `<head>` before leaving the request.
//!
//! ```
//! use rf::prelude::*;
//! # tokio::runtime::Runtime::new().unwrap().block_on(Head::scope(async {
//! Head::title("Rust & Web").description("A short introduction.");
//! assert!(Head::render().starts_with("<title>Rust &amp; Web</title>"));
//! # }));
//! ```

use axum::{extract::Request, http::Uri, middleware::Next, response::Response, Extension};
use serde::Serialize;
use serde_json::{json, Value};
use std::{cell::RefCell, collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

tokio::task_local! {
    static PAGE: RefCell<Page>;
}

#[derive(Default)]
struct Page {
    uri: Uri,
    defaults: Option<Defaults>,
    routes: Vec<Defaults>,
    runtime: Vec<Setting>,
    status: Option<u16>,
}

/// Scope one request. [`crate::app`] already installs this middleware.
/// A custom Axum router can use `.layer(axum::middleware::from_fn(capture_head))`.
pub async fn capture_head(req: Request, next: Next) -> Response {
    let page = Page {
        uri: req.uri().clone(),
        defaults: req.extensions().get::<Defaults>().cloned(),
        ..Page::default()
    };
    page.run(next.run(req)).await
}

/// Immutable application defaults, shared by requests to one router.
#[derive(Clone)]
pub struct Defaults(Arc<[Setting]>);

enum Setting {
    Title(String, bool),
    Prefix(String),
    Suffix(String),
    Meta(String, String),
    Link(Link),
    Current(String),
    Image(Image),
    Schema(Value),
    Error(Option<u16>, Defaults),
}

/// Request-scoped facade. Setters run synchronously and panic on misuse
/// outside a request or [`Head::scope`]. Reading an absent scope yields no tags.
pub struct Head;

/// Fluent metadata builder. Each runtime call takes effect immediately.
pub struct HeadBuilder {
    // Some during configuration, None when writing to the current request.
    definition: Option<Vec<Setting>>,
}

fn update(f: impl FnOnce(&mut Page)) {
    PAGE.try_with(|page| f(&mut page.borrow_mut()))
        .expect("Head requires rf::app(), capture_head middleware or Head::scope");
}

fn define(build: impl FnOnce(HeadBuilder) -> HeadBuilder) -> Defaults {
    let builder = build(HeadBuilder {
        definition: Some(Vec::new()),
    });
    Defaults(
        builder
            .definition
            .expect("return the supplied head builder")
            .into(),
    )
}

#[rf_macros::script_facade]
impl Head {
    /// Apply application defaults with `rf::app().layer(Head::defaults(|h| h.title("Site")))`.
    pub fn defaults(build: impl FnOnce(HeadBuilder) -> HeadBuilder) -> Extension<Defaults> {
        Extension(define(build))
    }

    /// Route middleware. Multiple layers apply in declaration order, before runtime values.
    pub fn route(
        build: impl FnOnce(HeadBuilder) -> HeadBuilder,
    ) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send>> + Clone {
        let metadata = define(build);
        move |req, next| {
            update(|page| page.routes.push(metadata.clone()));
            Box::pin(next.run(req))
        }
    }

    /// Select error metadata before rendering a custom error response.
    pub fn status(code: u16) {
        update(|page| page.status = Some(code));
    }

    /// Set common web app metadata. The application serves the manifest.
    pub fn pwa(name: impl Into<String>, manifest: impl Into<String>) -> HeadBuilder {
        HeadBuilder { definition: None }.pwa(name, manifest)
    }

    /// Run an isolated operation without an HTTP request, e.g. in tests.
    pub async fn scope<F: Future>(future: F) -> F::Output {
        Page::default().run(future).await
    }

    /// Resolve metadata without consuming it. Values are still unescaped.
    pub fn to_array() -> ResolvedHead {
        PAGE.try_with(|page| page.borrow().resolve())
            .unwrap_or_default()
    }

    /// Render HTML for insertion inside `<head>`.
    pub fn render() -> String {
        Self::to_array().render()
    }

    /// After initializing `rf::web::views::ViewEngine`, enable `{{ head() | safe }}`.
    #[cfg(feature = "views")]
    pub fn register_tera() -> rf_view::ViewResult<()> {
        rf_view::ViewEngine::register_function("head", |_| Ok(Value::String(Self::render())))
    }
}

impl HeadBuilder {
    fn add(mut self, setting: Setting) -> Self {
        match &mut self.definition {
            Some(settings) => settings.push(setting),
            None => update(|page| page.runtime.push(setting)),
        }
        self
    }

    /// Apply a conditional chain.
    pub fn when(self, condition: bool, build: impl FnOnce(Self) -> Self) -> Self {
        if condition {
            build(self)
        } else {
            self
        }
    }

    /// Apply a chain when the condition is false.
    pub fn unless(self, condition: bool, build: impl FnOnce(Self) -> Self) -> Self {
        self.when(!condition, build)
    }

    /// Metadata for every 4xx or 5xx response selected with [`Head::status`].
    pub fn error_defaults(self, build: impl FnOnce(Self) -> Self) -> Self {
        self.add(Setting::Error(None, define(build)))
    }

    /// Metadata for a single error status, with highest priority.
    pub fn on_error(self, code: u16, build: impl FnOnce(Self) -> Self) -> Self {
        self.add(Setting::Error(Some(code), define(build)))
    }

    /// Set common web app metadata. The application serves the manifest.
    pub fn pwa(self, name: impl Into<String>, manifest: impl Into<String>) -> Self {
        let name = name.into();
        self.application_name(&name)
            .manifest(manifest)
            .meta("apple-mobile-web-app-title", name)
            .meta("apple-mobile-web-app-capable", "yes")
    }
}

// A setter can both start a facade call and continue a fluent chain.
macro_rules! setters {
    ($( $(#[$doc:meta])* $name:ident($($arg:ident : $ty:ty),*) => $setting:expr; )*) => {
        impl Head {
            $(
                $(#[$doc])*
                pub fn $name($($arg: $ty),*) -> HeadBuilder {
                    HeadBuilder { definition: None }.$name($($arg),*)
                }
            )*
        }
        impl HeadBuilder {
            $(
                $(#[$doc])*
                pub fn $name(self, $($arg: $ty),*) -> Self {
                    self.add($setting)
                }
            )*
        }
    };
}

setters! {
    title(value: impl Into<String>) => Setting::Title(value.into(), false);
    /// Ignore the inherited prefix and suffix.
    exact_title(value: impl Into<String>) => Setting::Title(value.into(), true);
    prefix(value: impl Into<String>) => Setting::Prefix(value.into());
    suffix(value: impl Into<String>) => Setting::Suffix(value.into());
    description(value: impl Into<String>) => Setting::Meta("description".into(), value.into());
    robots(value: impl Into<String>) => Setting::Meta("robots".into(), value.into());
    hidden_from_robots() => Setting::Meta("robots".into(), "none".into());
    searchable_by_robots() => Setting::Meta("robots".into(), "all".into());
    meta(name: impl Into<String>, value: impl Into<String>) => Setting::Meta(name.into(), value.into());
    theme_color(value: impl Into<String>) => Setting::Meta("theme-color".into(), value.into());
    application_name(value: impl Into<String>) => Setting::Meta("application-name".into(), value.into());
    viewport(value: impl Into<String>) => Setting::Meta("viewport".into(), value.into());
    color_scheme(value: impl Into<String>) => Setting::Meta("color-scheme".into(), value.into());
    referrer(value: impl Into<String>) => Setting::Meta("referrer".into(), value.into());
    canonical(url: impl Into<String>) => Setting::Link(Link::new("canonical", url));
    /// Append the current request path to a trusted HTTP(S) origin. Excludes the query string.
    canonical_current(origin: impl Into<String>) => Setting::Current(origin.into());
    link(rel: impl Into<String>, href: impl Into<String>) => Setting::Link(Link::new(rel, href));
    preload(url: impl Into<String>, kind: impl Into<String>) => Setting::Link(Link::preload(url, kind));
    preconnect(url: impl Into<String>) => Setting::Link(Link::new("preconnect", url));
    prefetch(url: impl Into<String>) => Setting::Link(Link::new("prefetch", url));
    dns_prefetch(url: impl Into<String>) => Setting::Link(Link::new("dns-prefetch", url));
    alternate(language: impl Into<String>, url: impl Into<String>) =>
        Setting::Link(Link::new("alternate", url).attr("hreflang", language));
    feed(url: impl Into<String>, title: impl Into<String>) =>
        Setting::Link(Link::new("alternate", url).attr("type", "application/rss+xml").attr("title", title));
    icon(url: impl Into<String>) => Setting::Link(Link::new("icon", url));
    favicon(url: impl Into<String>) => Setting::Link(Link::new("icon", url));
    apple_touch_icon(url: impl Into<String>) => Setting::Link(Link::new("apple-touch-icon", url));
    manifest(url: impl Into<String>) => Setting::Link(Link::new("manifest", url));
    /// Set the Open Graph type. Use `meta("og:site_name", "...")` for other properties.
    og(kind: impl Into<String>) => Setting::Meta("og:type".into(), kind.into());
    og_image(image: impl Into<Image>) => Setting::Image(image.into());
    twitter(card: impl Into<String>) => Setting::Meta("twitter:card".into(), card.into());
    twitter_image(url: impl Into<String>) => Setting::Meta("twitter:image".into(), url.into());
    /// Append a JSON-LD object or array. Scalar values are ignored.
    schema(data: Value) => Setting::Schema(data);
}

/// Open Graph image with optional descriptive text and dimensions.
#[derive(Clone, Debug, Serialize)]
pub struct Image {
    pub url: String,
    pub alt: Option<String>,
    pub size: Option<(u32, u32)>,
}

impl<T: Into<String>> From<T> for Image {
    fn from(url: T) -> Self {
        Self {
            url: url.into(),
            alt: None,
            size: None,
        }
    }
}

impl Image {
    pub fn alt(mut self, text: impl Into<String>) -> Self {
        self.alt = Some(text.into());
        self
    }

    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.size = Some((width, height));
        self
    }
}

/// A link with an application-defined relation and fixed attribute names.
#[derive(Clone, Debug, Serialize)]
pub struct Link {
    pub rel: String,
    pub href: String,
    attributes: BTreeMap<&'static str, String>,
}

impl Link {
    fn new(rel: impl Into<String>, href: impl Into<String>) -> Self {
        Self {
            rel: rel.into(),
            href: href.into(),
            attributes: BTreeMap::new(),
        }
    }

    fn attr(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.attributes.insert(key, value.into());
        self
    }

    fn preload(url: impl Into<String>, kind: impl Into<String>) -> Self {
        let mut link = Self::new("preload", url).attr("as", kind);
        if link.attributes["as"] == "font" {
            link = link.attr("crossorigin", "anonymous");
        }
        link
    }

    fn same_key(&self, other: &Self) -> bool {
        self.rel == other.rel
            && match self.rel.as_str() {
                "canonical" | "manifest" | "next" | "prev" => true,
                "alternate"
                    if self.attributes.contains_key("hreflang")
                        || other.attributes.contains_key("hreflang") =>
                {
                    self.attributes.get("hreflang") == other.attributes.get("hreflang")
                }
                _ => self.href == other.href,
            }
    }
}

/// Structured metadata suitable for `json(Head::to_array())`.
#[derive(Default, Debug, Serialize)]
pub struct ResolvedHead {
    pub title: Option<String>,
    pub meta: BTreeMap<String, String>,
    pub links: Vec<Link>,
    pub images: Vec<Image>,
    pub schemas: Vec<Value>,
}

impl Page {
    async fn run<F: Future>(self, future: F) -> F::Output {
        let render = rf_response::view::with_head_renderer(Head::render, future);
        PAGE.scope(RefCell::new(self), render).await
    }

    fn resolve(&self) -> ResolvedHead {
        let mut head = ResolvedHead::default();
        let (mut prefix, mut suffix) = ("", "");
        let mut decorate = false;
        let mut fallback_images = false;
        let mut errors = Vec::new();
        let layers = self
            .defaults
            .iter()
            .map(|d| (true, &*d.0))
            .chain(self.routes.iter().map(|d| (false, &*d.0)))
            .chain([(false, self.runtime.as_slice())]);
        let mut layers: Vec<_> = layers.collect();
        if let Some(code @ 400..=599) = self.status {
            for target in [None, Some(code)] {
                for (_, layer) in &layers {
                    for setting in *layer {
                        if let Setting::Error(status, data) = setting {
                            if *status == target {
                                errors.push((false, &*data.0));
                            }
                        }
                    }
                }
            }
        }
        layers.extend(errors);
        for (default, layer) in layers {
            for setting in layer {
                match setting {
                    Setting::Title(title, exact) => {
                        head.title = Some(title.clone());
                        decorate = !default && !exact;
                    }
                    Setting::Prefix(text) => prefix = text,
                    Setting::Suffix(text) => suffix = text,
                    Setting::Meta(name, value) => {
                        head.meta.insert(name.clone(), value.clone());
                    }
                    Setting::Link(link) if valid_url(&link.href) => head.link(link.clone()),
                    Setting::Current(origin) if valid_origin(origin) => {
                        let url = format!("{}{}", origin.trim_end_matches('/'), self.uri.path());
                        if valid_url(&url) {
                            head.link(Link::new("canonical", url));
                        }
                    }
                    Setting::Image(image) if valid_url(&image.url) => {
                        if fallback_images && !default {
                            head.images.clear();
                        }
                        fallback_images = default;
                        upsert(&mut head.images, image.clone(), |i| i.url == image.url);
                    }
                    Setting::Schema(data)
                        if (data.is_object() || data.is_array())
                            && !head.schemas.contains(data) =>
                    {
                        head.schemas.push(data.clone());
                    }
                    _ => {}
                }
            }
        }
        if decorate {
            head.title = head.title.map(|title| format!("{prefix}{title}{suffix}"));
        }
        head.social_defaults();
        head
    }
}

fn upsert<T>(items: &mut Vec<T>, item: T, matches: impl Fn(&T) -> bool) {
    if let Some(existing) = items.iter_mut().find(|existing| matches(existing)) {
        *existing = item;
    } else {
        items.push(item);
    }
}

fn valid_origin(url: &str) -> bool {
    url.parse::<Uri>().is_ok_and(|uri| {
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
            && uri.path() == "/"
            && uri.query().is_none()
            && !url.contains('#')
    })
}

fn valid_url(url: &str) -> bool {
    if url.is_empty()
        || url.trim() != url
        || url.starts_with("//")
        || url.chars().any(|c| c.is_control() || c == '\\')
    {
        return false;
    }
    let first = url.split(['/', '?', '#']).next().unwrap_or_default();
    !first.contains(':') || url.starts_with("https://") || url.starts_with("http://")
}

impl ResolvedHead {
    fn link(&mut self, link: Link) {
        if let Some(existing) = self.links.iter_mut().find(|l| l.same_key(&link)) {
            *existing = link;
        } else {
            self.links.push(link);
        }
    }

    fn social_defaults(&mut self) {
        let og = !self.images.is_empty() || self.meta.keys().any(|key| key.starts_with("og:"));
        let twitter = self.meta.keys().any(|key| key.starts_with("twitter:"));
        if og {
            if let Some(link) = self.links.iter().find(|l| l.rel == "canonical") {
                self.meta
                    .entry("og:url".into())
                    .or_insert_with(|| link.href.clone());
            }
        }
        for (prefix, enabled) in [("og", og), ("twitter", twitter)] {
            if enabled {
                if let Some(title) = self.meta.get("og:title").or(self.title.as_ref()).cloned() {
                    self.meta.entry(format!("{prefix}:title")).or_insert(title);
                }
                if let Some(text) = self
                    .meta
                    .get("og:description")
                    .or_else(|| self.meta.get("description"))
                    .cloned()
                {
                    self.meta
                        .entry(format!("{prefix}:description"))
                        .or_insert(text);
                }
            }
        }
        if twitter && !self.meta.contains_key("twitter:image") {
            if let Some(image) = self.images.first() {
                self.meta.insert("twitter:image".into(), image.url.clone());
                if let Some(alt) = &image.alt {
                    self.meta
                        .entry("twitter:image:alt".into())
                        .or_insert_with(|| alt.clone());
                }
            }
        }
    }

    fn render(&self) -> String {
        let mut tags = Vec::new();
        if let Some(title) = &self.title {
            tags.push(format!("<title>{}</title>", escape(title)));
        }
        for (name, content) in &self.meta {
            tags.push(meta(name, content));
        }
        for image in &self.images {
            tags.push(meta("og:image", &image.url));
            if let Some((width, height)) = image.size {
                tags.push(meta("og:image:width", &width.to_string()));
                tags.push(meta("og:image:height", &height.to_string()));
            }
            if let Some(alt) = &image.alt {
                tags.push(meta("og:image:alt", alt));
            }
        }
        for link in &self.links {
            let mut tag = format!(
                "<link rel=\"{}\" href=\"{}\"",
                escape(&link.rel),
                escape(&link.href)
            );
            for (name, value) in &link.attributes {
                tag.push_str(&format!(" {name}=\"{}\"", escape(value)));
            }
            tag.push('>');
            tags.push(tag);
        }
        for schema in &self.schemas {
            // Script elements use raw text. HTML entities would change the JSON.
            let json = schema
                .to_string()
                .replace('&', "\\u0026")
                .replace('<', "\\u003c")
                .replace('>', "\\u003e");
            tags.push(format!(
                "<script type=\"application/ld+json\">{json}</script>"
            ));
        }
        tags.join("\n")
    }
}

fn meta(key: &str, value: &str) -> String {
    let attribute = if [
        "og:", "article:", "product:", "music:", "video:", "profile:", "book:", "fb:",
    ]
    .iter()
    .any(|p| key.starts_with(p))
    {
        "property"
    } else {
        "name"
    };
    format!(
        "<meta {attribute}=\"{}\" content=\"{}\">",
        escape(key),
        escape(value)
    )
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Schema.org helpers. Pass the resulting JSON to [`Head::schema`].
pub struct Schema;

impl Schema {
    /// Breadcrumb labels and URLs in display order, with one-based positions.
    pub fn breadcrumbs(
        items: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Value {
        let items: Vec<_> = items.into_iter().enumerate().map(|(i, (label, url))| {
            json!({"@type":"ListItem", "position": i + 1, "name":label.into(), "item":url.into()})
        }).collect();
        json!({"@context":"https://schema.org","@type":"BreadcrumbList","itemListElement":items})
    }

    /// Build a FAQ page from question and answer pairs.
    pub fn faq(items: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Value {
        let items: Vec<_> = items.into_iter().map(|(question, answer)| {
            json!({"@type":"Question", "name":question.into(), "acceptedAnswer":{"@type":"Answer","text":answer.into()}})
        }).collect();
        json!({"@context":"https://schema.org","@type":"FAQPage","mainEntity":items})
    }
}
