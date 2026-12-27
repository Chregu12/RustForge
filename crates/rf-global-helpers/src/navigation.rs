//! Application-scoped URL generation. A public origin comes only from explicit
//! application configuration. Request headers never select a redirect host.
use axum::{
    extract::{OriginalUri, Request, State},
    http::{header, Method},
    middleware::Next,
    response::Response,
};
use rf_routing::{facade::global_router, RouteRegistry};
pub use rf_routing::{ParamValue, UrlGenerator};
use rf_web::{in_session_scope, SessionFacade};
use std::{collections::HashMap, sync::Arc};
use url::Url;

const PREVIOUS: &str = "_rf.navigation.previous";

#[derive(Default, Clone)]
pub struct Navigation {
    routes: Option<Arc<RouteRegistry>>,
    origin: Option<Arc<str>>,
}

impl Navigation {
    pub fn routes(mut self, routes: RouteRegistry) -> Self {
        self.routes = Some(Arc::new(routes));
        self
    }
    pub fn public_origin(mut self, origin: &str) -> Result<Self, &'static str> {
        let parsed = Url::parse(origin).map_err(|_| "invalid application origin")?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("expected a public HTTP(S) origin with no path, query or credentials");
        }
        self.origin = Some(Arc::from(parsed.origin().ascii_serialization()));
        Ok(self)
    }
}

struct Location {
    config: Navigation,
    path: String,
    query: Option<String>,
}
tokio::task_local! {static CURRENT: Location;}

pub(crate) fn local(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
}

/// Place this layer inside the session middleware. Only successful HTML
/// navigations become back links. Never persist the query or Referer header.
pub async fn capture(State(config): State<Navigation>, req: Request, next: Next) -> Response {
    let uri = req
        .extensions()
        .get::<OriginalUri>()
        .map_or(req.uri(), |original| &original.0);
    let path = uri.path().to_string();
    let save =
        req.method() == Method::GET && in_session_scope() && local(&path) && path.len() <= 2048;
    let location = Location {
        config,
        path: path.clone(),
        query: uri.query().map(str::to_owned),
    };
    let response = CURRENT
        .scope(location, crate::memo::scope(next.run(req)))
        .await;
    if save
        && response.status().is_success()
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("text/html"))
            })
    {
        SessionFacade::put(PREVIOUS, path.into());
    }
    response
}

pub fn path() -> String {
    CURRENT
        .try_with(|value| value.path.clone())
        .unwrap_or_else(|_| "/".into())
}
pub fn origin() -> Option<String> {
    CURRENT
        .try_with(|value| value.config.origin.as_deref().map(str::to_owned))
        .ok()
        .flatten()
}
pub fn current() -> String {
    format!("{}{}", origin().unwrap_or_default(), path())
}
pub fn full() -> String {
    let mut url = current();
    let _ = CURRENT.try_with(|location| {
        if let Some(query) = &location.query {
            url.push('?');
            url.push_str(query)
        }
    });
    url
}
pub fn previous(default: &str) -> String {
    if in_session_scope() {
        if let Some(value) = SessionFacade::get(PREVIOUS) {
            if let Some(s) = value.as_str().filter(|path| local(path)) {
                return s.to_owned();
            }
        }
    }
    if local(default) {
        default.to_string()
    } else {
        "/".to_string()
    }
}
pub fn has_route(name: &str) -> bool {
    let routes = CURRENT
        .try_with(|value| value.config.routes.clone())
        .ok()
        .flatten();
    match routes {
        Some(routes) => routes.has(name),
        None => global_router().get_route(name).is_some(),
    }
}

pub fn route(name: &str, params: &HashMap<String, String>) -> Option<String> {
    let routes = CURRENT
        .try_with(|value| value.config.routes.clone())
        .ok()
        .flatten();
    match routes {
        Some(routes) => routes.resolve(name, params),
        None => global_router().url(name, params),
    }
    .filter(|path| local(path))
}

/// Resolve the action only against the current application's route snapshot.
pub fn action(handler: &str, params: &HashMap<String, String>) -> Option<String> {
    let routes = CURRENT
        .try_with(|value| value.config.routes.clone())
        .ok()
        .flatten();
    match routes {
        Some(routes) => routes.action(handler, params),
        None => global_router().action(handler, params),
    }
    .filter(|path| local(path))
}
