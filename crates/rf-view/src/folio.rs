//! Filesystem page routing for Axum, Tera and optional Blade.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, Metadata};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{FromRequestParts, OriginalUri, RawPathParams, Request};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use http::{Extensions, HeaderMap, Method, StatusCode, Uri};
use tera::{Context, Tera};
use thiserror::Error;

use crate::Head;

#[derive(Debug, Error)]
pub enum FolioError {
    #[error("failed to read {path}: {error}")]
    Io {
        path: PathBuf,
        #[source]
        error: io::Error,
    },
    #[error("symbolic links and reparse points are not allowed within a page root: {0}")]
    LinkedPath(PathBuf),
    #[error("page template path must be valid UTF-8: {0}")]
    NonUtf8Path(PathBuf),
    #[error("invalid page template {template:?}: {reason}")]
    InvalidPage {
        template: String,
        reason: &'static str,
    },
    #[error("page templates {first:?} and {second:?} define conflicting routes")]
    ConflictingPages { first: String, second: String },
    #[error("no routable page template named {0:?}")]
    UnknownPage(String),
    #[error("Folio route name {0:?} is invalid or already in use")]
    InvalidRouteName(String),
    #[error("unknown Folio route {0:?}")]
    UnknownRoute(String),
    #[error("invalid Folio router mount prefix")]
    InvalidMountPath,
    #[error("Folio route {route:?} received missing, duplicate, invalid or unknown parameters")]
    InvalidRouteParameters { route: String },
    #[error("page template error: {0}")]
    Template(#[from] tera::Error),
    #[cfg(feature = "blade")]
    #[error("Blade page template error: {0}")]
    Blade(#[from] rf_blade::BladeError),
}

/// Request information supplied to a page's asynchronous handler.
pub struct PageRequest {
    pub uri: Uri,
    pub method: Method,
    pub headers: HeaderMap,
    pub extensions: Extensions,
    /// URL-decoded Axum path parameters. Catch-all values include slashes.
    pub params: BTreeMap<String, String>,
}

/// Per-request context and metadata. The router inserts its own `params` and
/// `head_html` values in the context immediately before rendering.
#[derive(Debug, Default)]
pub struct PageData {
    pub context: Context,
    pub head: Head,
}

type PageFuture = Pin<Box<dyn Future<Output = Result<PageData, Response>> + Send>>;
type PageHandler = Arc<dyn Fn(PageRequest, PageData) -> PageFuture + Send + Sync>;
type MiddlewareFuture = Pin<Box<dyn Future<Output = Response> + Send>>;
type PageMiddleware = Arc<dyn Fn(Request, Next) -> MiddlewareFuture + Send + Sync>;

type ModelFuture = Pin<Box<dyn Future<Output = Result<serde_json::Value, Response>> + Send>>;
type ModelResolver = Arc<dyn Fn(String, Extensions) -> ModelFuture + Send + Sync>;

struct ModelBinding {
    parameter: String,
    resolver: ModelResolver,
}

struct Page {
    route: String,
    template: String,
    head: Head,
    handler: Option<PageHandler>,
    models: Vec<ModelBinding>,
    middleware: Vec<PageMiddleware>,
}

impl Page {
    fn captures(&self, parameter: &str) -> bool {
        self.route.split('/').any(|part| {
            part.strip_prefix('{')
                .and_then(|part| part.strip_suffix('}'))
                .is_some_and(|name| name.trim_start_matches('*') == parameter)
        })
    }

    fn has_binding(&self, parameter: &str) -> bool {
        self.models.iter().any(|model| model.parameter == parameter)
    }
}

/// A page root compiled into immutable routes and templates at startup.
///
/// A file `about.tera` maps to `/about`, `docs/index.html` maps to `/docs`,
/// `posts/[slug].tera` maps to `/posts/{slug}`, and `files/[...tail].tera`
/// matches one or more segments after `/files/`. Templates under a name
/// starting with an underscore are available to Tera for layouts and includes.
pub struct Folio {
    templates: PageTemplates,
    pages: Vec<Page>,
    defaults: Head,
    names: FolioRoutes,
}

/// A snapshot of named page routes, suitable for use in handlers after mounting Folio.
#[derive(Clone, Default)]
pub struct FolioRoutes {
    names: BTreeMap<String, String>,
    mount: String,
}

impl FolioRoutes {
    /// Use the same static prefix passed to `Router::nest` in the application.
    pub fn with_mount(mut self, mount: &str) -> Result<Self, FolioError> {
        let no_query = mount
            .parse::<http::uri::PathAndQuery>()
            .is_ok_and(|uri| uri.query().is_none());
        if !no_query || !valid_request_path(mount) || mount.contains(['{', '}', '#']) {
            return Err(FolioError::InvalidMountPath);
        }
        self.mount = mount.trim_end_matches('/').to_owned();
        Ok(self)
    }

    /// Generate an origin-relative path for a named page.
    /// Each required parameter must appear once. Catch-alls may span segments.
    pub fn path(&self, name: &str, parameters: &[(&str, &str)]) -> Result<String, FolioError> {
        let pattern = self
            .names
            .get(name)
            .ok_or_else(|| FolioError::UnknownRoute(name.into()))?;
        let invalid = || FolioError::InvalidRouteParameters { route: name.into() };
        let mut values = parameters.iter().copied().collect::<BTreeMap<_, _>>();
        if values.len() != parameters.len() {
            return Err(invalid());
        }
        let mut path = String::new();
        for segment in pattern.split('/').skip(1) {
            path.push('/');
            let Some(capture) = segment
                .strip_prefix('{')
                .and_then(|segment| segment.strip_suffix('}'))
            else {
                path.push_str(segment);
                continue;
            };
            let name = capture.trim_start_matches('*');
            let value = values.remove(name).ok_or_else(&invalid)?;
            if !capture.starts_with('*') && value.contains('/') {
                return Err(invalid());
            }
            for (index, part) in value.split('/').enumerate() {
                if index != 0 {
                    path.push('/');
                }
                if matches!(part, "" | "." | "..")
                    || part
                        .bytes()
                        .any(|byte| byte.is_ascii_control() || byte == b'\\')
                {
                    return Err(invalid());
                }
                for byte in part.bytes() {
                    if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                        path.push(char::from(byte));
                    } else {
                        let _ = write!(path, "%{byte:02X}");
                    }
                }
            }
        }
        if !values.is_empty() {
            return Err(invalid());
        }
        if self.mount.is_empty() {
            return Ok(path);
        }
        if path == "/" {
            return Ok(self.mount.clone());
        }
        Ok(format!("{}{path}", self.mount))
    }
}

struct PageTemplates {
    tera: Tera,
    #[cfg(feature = "blade")]
    blade: rf_blade::BladeTemplates,
}

impl PageTemplates {
    fn compile(templates: BTreeMap<String, String>) -> Result<Self, FolioError> {
        let mut tera = crate::template_engine();
        tera.autoescape_on(vec![".html", ".tera"]);
        #[cfg(feature = "blade")]
        let mut blade = rf_blade::BladeTemplates::new();
        let mut tera_templates = Vec::new();

        #[cfg(feature = "blade")]
        let mut blade_names = BTreeSet::new();

        for (name, source) in templates {
            #[cfg(feature = "blade")]
            if let Some(key) = blade_name(&name) {
                if !blade_names.insert(key.clone()) {
                    return Err(FolioError::InvalidPage {
                        template: name,
                        reason: "this Blade name is already used by another file",
                    });
                }
                blade.insert(key, &source)?;
                continue;
            }
            tera_templates.push((name, source));
        }
        tera.add_raw_templates(tera_templates)?;
        Ok(Self {
            tera,
            #[cfg(feature = "blade")]
            blade,
        })
    }

    fn render(&self, template: &str, data: Context) -> Result<String, FolioError> {
        #[cfg(feature = "blade")]
        if let Some(name) = blade_name(template) {
            return Ok(self.blade.render(&name, data.into_json())?);
        }
        Ok(self.tera.render(template, &data)?)
    }
}

fn blade_stem(name: &str) -> Option<&str> {
    name.strip_suffix(".blade.html")
        .or_else(|| name.strip_suffix(".blade.php"))
}

#[cfg(feature = "blade")]
fn blade_name(name: &str) -> Option<String> {
    let stem = blade_stem(name)?;
    Some(stem.strip_prefix("_components/").map_or_else(
        || stem.replace('/', "."),
        |name| format!("components.{}", name.replace('/', ".")),
    ))
}

impl Folio {
    /// Read a page directory and validate route conflicts and template syntax.
    /// File names passed to Tera use forward slashes on every platform.
    pub fn load(root: impl AsRef<Path>) -> Result<Self, FolioError> {
        let root = root.as_ref();
        let root = fs::canonicalize(root).map_err(|error| io_error(root, error))?;
        let mut templates = BTreeMap::new();
        discover(&root, "", &mut templates)?;

        let mut pages = Vec::new();
        let mut shapes = BTreeMap::new();
        let mut dynamic = BTreeMap::new();
        for template in templates.keys() {
            if template.split('/').any(|part| part.starts_with('_'))
                || (blade_stem(template).is_some()
                    && (template.starts_with("components/") || template.starts_with("layouts/")))
            {
                continue;
            }
            let route = compile_route(template, &mut shapes, &mut dynamic)?;
            pages.push(Page {
                route,
                template: template.clone(),
                head: Head::new(),
                handler: None,
                models: Vec::new(),
                middleware: Vec::new(),
            });
        }

        Ok(Self {
            templates: PageTemplates::compile(templates)?,
            pages,
            defaults: Head::new(),
            names: FolioRoutes::default(),
        })
    }

    /// Set the lowest-priority document metadata for this page root.
    pub fn with_defaults(mut self, defaults: Head) -> Self {
        self.defaults = defaults;
        self
    }

    /// List the Axum route pattern and normalized template name of each page.
    pub fn routes(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pages
            .iter()
            .map(|page| (page.route.as_str(), page.template.as_str()))
    }

    /// Register an application route name for a page.
    pub fn name_page(&mut self, template: &str, name: &str) -> Result<(), FolioError> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
            || self.names.names.contains_key(name)
        {
            return Err(FolioError::InvalidRouteName(name.into()));
        }
        let route = self.page_mut(template)?.route.clone();
        self.names.names.insert(name.into(), route);
        Ok(())
    }

    pub fn named_routes(&self) -> FolioRoutes {
        self.names.clone()
    }

    /// Add middleware to pages selected by normalized template name. The first
    /// registered middleware runs first, before model binding and page handlers.
    pub fn layer_pages<F, Fut>(&mut self, include: impl Fn(&str) -> bool, layer: F) -> usize
    where
        F: Fn(Request, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        let layer: PageMiddleware = Arc::new(move |request, next| Box::pin(layer(request, next)));
        let mut count = 0;
        for page in &mut self.pages {
            if include(&page.template) {
                page.middleware.push(layer.clone());
                count += 1;
            }
        }
        count
    }

    /// Set metadata for one template, overriding matching defaults.
    pub fn set_page_head(&mut self, template: &str, head: Head) -> Result<(), FolioError> {
        self.page_mut(template)?.head = head;
        Ok(())
    }

    /// Supply additional context and runtime metadata for one page. A handler
    /// may return an Axum error, redirect or other response in place of the page.
    /// Return metadata in `PageData::head` to override static page metadata.
    pub fn set_page_handler<F, Fut>(&mut self, template: &str, handler: F) -> Result<(), FolioError>
    where
        F: Fn(PageRequest, PageData) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<PageData, Response>> + Send + 'static,
    {
        self.page_mut(template)?.handler = Some(Arc::new(move |request, data| {
            Box::pin(handler(request, data))
        }));
        Ok(())
    }

    /// Bind a decoded route parameter to a typed model lookup. Missing records
    /// and malformed keys produce 404. The resolved model is serialized into
    /// the page context under the parameter name. The original route value
    /// remains available under `params`.
    pub fn bind_model<K, M, F, Fut>(
        &mut self,
        template: &str,
        parameter: &str,
        resolver: F,
    ) -> Result<(), FolioError>
    where
        K: FromStr + Send + 'static,
        M: serde::Serialize + Send + 'static,
        F: Fn(K, Extensions) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<M>, Response>> + Send + 'static,
    {
        let page = self.page_mut(template)?;
        if matches!(parameter, "params" | "head_html")
            || !page.captures(parameter)
            || page.has_binding(parameter)
        {
            return Err(FolioError::InvalidPage {
                template: template.to_owned(),
                reason: "invalid or duplicate model binding parameter",
            });
        }
        let resolver = Arc::new(move |raw: String, extensions: Extensions| -> ModelFuture {
            let Ok(key) = raw.parse::<K>() else {
                return Box::pin(async { Err(StatusCode::NOT_FOUND.into_response()) });
            };
            let lookup = resolver(key, extensions);
            Box::pin(async move {
                let model = lookup
                    .await?
                    .ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
                serde_json::to_value(model)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
            })
        });
        page.models.push(ModelBinding {
            parameter: parameter.to_owned(),
            resolver,
        });
        Ok(())
    }

    /// Register one resolver for every page file with the named parameter,
    /// such as `[Post].blade.php`. Returns the number of bound pages.
    pub fn bind_models<K, M, F, Fut>(
        &mut self,
        parameter: &str,
        resolver: F,
    ) -> Result<usize, FolioError>
    where
        K: FromStr + Send + 'static,
        M: serde::Serialize + Send + 'static,
        F: Fn(K, Extensions) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<M>, Response>> + Send + 'static,
    {
        let mut templates = Vec::new();
        for page in self.pages.iter().filter(|page| page.captures(parameter)) {
            if matches!(parameter, "params" | "head_html") || page.has_binding(parameter) {
                return Err(FolioError::InvalidPage {
                    template: page.template.clone(),
                    reason: "invalid or duplicate model binding parameter",
                });
            }
            templates.push(page.template.clone());
        }
        let resolver = Arc::new(resolver);
        for template in &templates {
            let resolver = resolver.clone();
            self.bind_model(template, parameter, move |key, extensions| {
                resolver(key, extensions)
            })?;
        }
        Ok(templates.len())
    }

    fn page_mut(&mut self, template: &str) -> Result<&mut Page, FolioError> {
        self.pages
            .iter_mut()
            .find(|page| page.template == template)
            .ok_or_else(|| FolioError::UnknownPage(template.into()))
    }

    /// Build GET and HEAD page routes. The router can be nested, merged, or
    /// layered with ordinary Axum routers. Axum checks conflicts with the host
    /// application's independently registered routes.
    pub fn into_router<S>(self) -> Router<S>
    where
        S: Send + Sync + Clone + 'static,
    {
        let templates = Arc::new(self.templates);
        let mut router = Router::new();
        for page in self.pages {
            let templates = templates.clone();
            let route = page.route.clone();
            let head = self.defaults.clone().overlay(page.head);
            let template = page.template;
            let handler = page.handler;
            let models = Arc::new(page.models);
            let mut method = get(move |request: Request| async move {
                render_page(request, templates, template, head, handler, models).await
            });
            for layer in page.middleware.into_iter().rev() {
                method = method.layer(middleware::from_fn(move |request: Request, next: Next| {
                    layer(request, next)
                }));
            }
            router = router.route(&route, method);
        }
        router
    }
}

fn io_error(path: &Path, error: io::Error) -> FolioError {
    FolioError::Io {
        path: path.to_path_buf(),
        error,
    }
}

fn discover(
    path: &Path,
    prefix: &str,
    templates: &mut BTreeMap<String, String>,
) -> Result<(), FolioError> {
    let entries = fs::read_dir(path)
        .map_err(|error| io_error(path, error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io_error(path, error))?;
    let mut entries = entries;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name
            .to_str()
            .ok_or_else(|| FolioError::NonUtf8Path(path.clone()))?;
        if name.starts_with('.') {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
        if is_link(&metadata) {
            return Err(FolioError::LinkedPath(path));
        }
        if name.contains('\\') {
            return Err(FolioError::InvalidPage {
                template: format!("{prefix}{name}"),
                reason: "backslashes cannot be used in template names",
            });
        }
        if metadata.is_dir() {
            discover(&path, &format!("{prefix}{name}/"), templates)?;
        } else if metadata.is_file() && supported_template(name) {
            let content = fs::read_to_string(&path).map_err(|error| io_error(&path, error))?;
            templates.insert(format!("{prefix}{name}"), content);
        }
    }
    Ok(())
}

fn supported_template(name: &str) -> bool {
    if blade_stem(name).is_some() {
        cfg!(feature = "blade")
    } else {
        name.ends_with(".html") || name.ends_with(".tera")
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes directory junctions.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn compile_route<'a>(
    template: &'a str,
    shapes: &mut BTreeMap<String, &'a str>,
    dynamic: &mut BTreeMap<String, (bool, &'a str)>,
) -> Result<String, FolioError> {
    let invalid = |reason| FolioError::InvalidPage {
        template: template.into(),
        reason,
    };
    let conflict = |first: &str| FolioError::ConflictingPages {
        first: first.into(),
        second: template.into(),
    };
    let stem = blade_stem(template).unwrap_or_else(|| {
        template
            .rsplit_once('.')
            .expect("template extension filtered by discovery")
            .0
    });
    let stem = if stem == "index" {
        ""
    } else {
        stem.strip_suffix("/index").unwrap_or(stem)
    };
    let mut route = String::new();
    let mut shape = String::new();
    let mut parameters = BTreeSet::new();

    if !stem.is_empty() {
        let mut parts = stem.split('/').peekable();
        while let Some(part) = parts.next() {
            route.push('/');
            if let Some(parameter) = part
                .strip_prefix('[')
                .and_then(|part| part.strip_suffix(']'))
            {
                let (name, wildcard) = match parameter.strip_prefix("...") {
                    Some(name) => (name, true),
                    None => (parameter, false),
                };
                if !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                {
                    return Err(invalid("invalid parameter name"));
                }
                if !parameters.insert(name) {
                    return Err(invalid("duplicate parameter name"));
                }
                if wildcard && parts.peek().is_some() {
                    return Err(invalid("a catch-all parameter must be the last segment"));
                }
                if !wildcard && parameters.len() > 25 {
                    return Err(invalid("a route can have at most 25 named parameters"));
                }
                if let Some(&(previous_wildcard, previous_template)) = dynamic.get(&shape) {
                    if wildcard != previous_wildcard {
                        return Err(conflict(previous_template));
                    }
                } else {
                    dynamic.insert(shape.clone(), (wildcard, template));
                }
                shape.push_str(if wildcard { "/{*}" } else { "/{}" });
                route.push('{');
                if wildcard {
                    route.push('*');
                }
                route.push_str(name);
                route.push('}');
            } else {
                if matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                {
                    return Err(invalid("invalid literal path segment"));
                }
                shape.push('/');
                shape.push_str(part);
                route.push_str(part);
            }
        }
    }

    if route.is_empty() {
        shape.push('/');
        route.push('/');
    }
    if let Some(previous) = shapes.insert(shape, template) {
        return Err(conflict(previous));
    }
    Ok(route)
}

async fn render_page(
    request: Request,
    templates: Arc<PageTemplates>,
    template: String,
    head: Head,
    handler: Option<PageHandler>,
    models: Arc<Vec<ModelBinding>>,
) -> Response {
    let (mut parts, _) = request.into_parts();
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map_or_else(|| parts.uri.clone(), |uri| uri.0.clone());
    if !valid_request_path(uri.path()) {
        return (StatusCode::BAD_REQUEST, "Invalid page path").into_response();
    }
    let params = match RawPathParams::from_request_parts(&mut parts, &()).await {
        Ok(params) => params
            .iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect::<BTreeMap<_, _>>(),
        Err(rejection) => return rejection.into_response(),
    };
    let mut data = PageData::default();
    for model in models.iter() {
        let Some(value) = params.get(&model.parameter) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        match (model.resolver)(value.clone(), parts.extensions.clone()).await {
            Ok(data_value) => data.context.insert(&model.parameter, &data_value),
            Err(response) => return response,
        }
    }
    if let Some(handler) = handler {
        let page_request = PageRequest {
            uri,
            method: parts.method,
            headers: parts.headers,
            extensions: parts.extensions,
            params: params.clone(),
        };
        data = match handler(page_request, data).await {
            Ok(data) => data,
            Err(response) => return response,
        };
    }
    data.context.insert("params", &params);
    data.context
        .insert("head_html", &head.overlay(data.head).render());

    match templates.render(&template, data.context) {
        Ok(html) => Html(html).into_response(),
        Err(error) => {
            tracing::error!(%template, %error, "Folio page rendering failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "Page rendering failed").into_response()
        }
    }
}

fn valid_request_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    let Some(path) = path.strip_prefix('/') else {
        return false;
    };
    path.split('/').all(|part| {
        let mut decoded = Vec::with_capacity(part.len());
        let mut bytes = part.bytes();
        while let Some(byte) = bytes.next() {
            let byte = if byte == b'%' {
                let pair = bytes.next().zip(bytes.next()).and_then(|(high, low)| {
                    Some((high as char).to_digit(16)? * 16 + (low as char).to_digit(16)?)
                });
                match pair {
                    Some(decoded) => decoded as u8,
                    None => return false,
                }
            } else {
                byte
            };
            if byte.is_ascii_control() || matches!(byte, b'/' | b'\\') {
                return false;
            }
            decoded.push(byte);
        }
        !matches!(decoded.as_slice(), b"" | b"." | b"..") && std::str::from_utf8(&decoded).is_ok()
    })
}
