//! Resolve the string-based facade against explicitly bound Axum handlers.

use super::registry::{method_not_allowed_fallback, not_found_fallback, GlobalRouter};
use super::{
    middleware::MiddlewareBindings,
    options::{compile_pattern, constraints, route_patterns},
};
use crate::{DomainParams, HttpMethod, Route};
use axum::{
    extract::{RawPathParams, Request},
    handler::Handler,
    http::{header, uri::Authority, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{any, on, MethodFilter, MethodRouter, Route as AxumRoute},
    Router,
};
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    fmt,
    future::Future,
    sync::Arc,
};
use tower::{Layer as TowerLayer, Service, ServiceExt};

pub(super) type Layer = Arc<dyn Fn(MethodRouter) -> MethodRouter + Send + Sync>;

#[derive(Default, Clone)]
pub(crate) struct Bindings {
    handlers: HashMap<String, MethodRouter>,
    views: HashMap<String, MethodRouter>,
    parameter_patterns: HashMap<String, regex::Regex>,
    pub(super) middleware: MiddlewareBindings,
}

impl fmt::Debug for Bindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bindings")
            .field("handlers", &self.handlers.keys())
            .field("views", &self.views.keys())
            .field("middleware", &self.middleware.layers.keys())
            .finish()
    }
}

/// An invalid route definition or unbound dependency found during application startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteBuildError(pub(super) String);

impl fmt::Display for RouteBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RouteBuildError {}

impl Bindings {
    fn resolve(&self, route: &Route) -> Result<MethodRouter, RouteBuildError> {
        let error = |reason: &str| RouteBuildError(format!("{}: {reason}", route.uri));
        let mut service = match (
            route.metadata("handler"),
            route.metadata("view"),
            route.metadata("redirect"),
        ) {
            (Some(name), None, None) => self
                .handlers
                .get(name)
                .cloned()
                .ok_or_else(|| error(&format!("unbound handler {name:?}")))?,
            (None, Some(name), None) => self
                .views
                .get(name)
                .cloned()
                .ok_or_else(|| error(&format!("unbound view {name:?}")))?,
            (None, None, Some(target)) => {
                let location = HeaderValue::from_str(target)
                    .map_err(|_| error("invalid redirect location"))?;
                let status = match route.metadata("status").map(String::as_str) {
                    None | Some("302") => StatusCode::FOUND,
                    Some("301") => StatusCode::MOVED_PERMANENTLY,
                    Some("303") => StatusCode::SEE_OTHER,
                    Some("307") => StatusCode::TEMPORARY_REDIRECT,
                    Some("308") => StatusCode::PERMANENT_REDIRECT,
                    _ => return Err(error("invalid redirect status")),
                };
                any(move || {
                    let target = location.clone();
                    async move { (status, [(header::LOCATION, target)]) }
                })
            }
            _ => return Err(error("expected exactly one handler, view or redirect")),
        };
        for apply in self.middleware.resolve(route)?.into_iter().rev() {
            service = apply(service);
        }
        Ok(apply_constraints(
            service,
            constraints(&route.uri, &route.metadata, &self.parameter_patterns)?,
        ))
    }
}

fn apply_constraints(
    mut service: MethodRouter,
    patterns: Vec<(String, regex::Regex)>,
) -> MethodRouter {
    if !patterns.is_empty() {
        let patterns = Arc::new(patterns);
        service = service.layer(middleware::from_fn(
            move |params: RawPathParams, request: Request, next: Next| {
                let patterns = patterns.clone();
                async move {
                    for (key, value) in params.iter() {
                        if patterns
                            .iter()
                            .any(|(name, regex)| name == key && !regex.is_match(value))
                        {
                            return not_found_fallback().await;
                        }
                    }
                    next.run(request).await
                }
            },
        ));
    }
    service
}

#[derive(Default)]
struct Hosts {
    domains: HashMap<String, MethodRouter>,
    subdomains: HashMap<String, (String, MethodRouter)>,
    fallback: Option<MethodRouter>,
    direct: bool,
}

impl Hosts {
    fn pick(&self, request: &mut Request) -> Option<MethodRouter> {
        let authority = request.uri().authority().cloned().or_else(|| {
            let mut values = request.headers().get_all(header::HOST).iter();
            let host = values.next()?.to_str().ok()?.parse::<Authority>().ok()?;
            values.next().is_none().then_some(host)
        });
        if let Some(authority) = authority {
            let host = authority.host().to_ascii_lowercase();
            if let Some(service) = self.domains.get(&host) {
                return Some(service.clone());
            }
            if let Some((label, base)) = host.split_once('.') {
                if let Some((parameter, service)) =
                    self.subdomains.get(base).filter(|_| valid_dns_label(label))
                {
                    request
                        .extensions_mut()
                        .insert(DomainParams::new(parameter.clone(), label.to_owned()));
                    return Some(service.clone());
                }
            }
        }
        self.fallback.clone()
    }
}

fn valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn insert_domain(
    hosts: &mut Hosts,
    domain: &str,
    service: MethodRouter,
) -> Result<Option<MethodRouter>, RouteBuildError> {
    if let Some((parameter, suffix)) = domain
        .strip_prefix('{')
        .and_then(|domain| domain.split_once("}."))
    {
        if !parameter
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            || !parameter
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !suffix.split('.').all(valid_dns_label)
        {
            return Err(RouteBuildError(format!(
                "invalid subdomain pattern {domain:?}"
            )));
        }
        return Ok(hosts
            .subdomains
            .insert(suffix.to_ascii_lowercase(), (parameter.to_owned(), service))
            .map(|(_, previous)| previous));
    }
    let host = domain
        .parse::<Authority>()
        .map_err(|_| RouteBuildError(format!("invalid domain {domain:?}")))?;
    if host.host() != domain || domain.is_empty() || domain.contains(['@', '{', '}']) {
        return Err(RouteBuildError(format!(
            "expected a hostname without a port: {domain:?}"
        )));
    }
    Ok(hosts.domains.insert(domain.to_ascii_lowercase(), service))
}

fn method_filter(method: HttpMethod) -> MethodFilter {
    match method {
        HttpMethod::Get => MethodFilter::GET,
        HttpMethod::Post => MethodFilter::POST,
        HttpMethod::Put => MethodFilter::PUT,
        HttpMethod::Delete => MethodFilter::DELETE,
        HttpMethod::Patch => MethodFilter::PATCH,
        HttpMethod::Head => MethodFilter::HEAD,
        HttpMethod::Options => MethodFilter::OPTIONS,
    }
}

impl GlobalRouter {
    /// Associate a controller action with a typed Axum handler. Extractors such
    /// as `Path`, `Json` and `Extension` work as in a regular Axum router.
    pub fn bind<H, T>(&self, name: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.bind_with_state(name, handler, ());
    }

    /// Bind a typed controller action with an application-owned state value.
    /// Other route bindings can use independent state types and instances.
    pub fn bind_with_state<H, T, S>(&self, name: impl Into<String>, handler: H, state: S)
    where
        H: Handler<T, S>,
        T: 'static,
        S: Clone + Send + Sync + 'static,
    {
        let handler = any(handler).with_state(state);
        let previous = self.bindings.write().handlers.insert(name.into(), handler);
        drop(previous);
    }

    /// Bind a previously constructed facade handler.
    pub fn bind_handler(&self, name: impl Into<String>, handler: impl super::handler::Handler) {
        self.bind(name, move |req: Request| handler.call(req));
    }

    /// Bind a handler that renders a named view.
    pub fn bind_view<H, T>(&self, name: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        let name = name.into();
        let handler = any(handler);
        let previous = self.bindings.write().views.insert(name, handler);
        drop(previous);
    }

    /// Register middleware in Axum's `async fn(Request, Next)` form.
    pub fn bind_middleware<F, Fut, R>(&self, name: impl Into<String>, middleware: F)
    where
        F: Fn(Request, Next) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        self.bind_middleware_layer(name, middleware::from_fn(middleware));
    }

    /// Bind an Axum layer to a middleware name used by facade routes.
    ///
    /// Layers created with `middleware::from_fn` may use typed request extractors.
    pub fn bind_middleware_layer<L>(&self, name: impl Into<String>, layer: L)
    where
        L: TowerLayer<AxumRoute> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        let previous = self.bindings.write().middleware.layers.insert(
            name.into(),
            Arc::new(move |router| router.layer(layer.clone())),
        );
        drop(previous);
    }

    /// Set a registry-wide decoded path parameter constraint. A per-route
    /// constraint for the same parameter takes precedence.
    pub fn set_parameter_pattern(&self, name: &str, pattern: &str) -> Result<(), RouteBuildError> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(RouteBuildError(format!(
                "invalid route parameter name {name:?}"
            )));
        }
        let pattern = compile_pattern(pattern).map_err(|error| {
            RouteBuildError(format!(
                "invalid route parameter pattern for {name:?}: {error}"
            ))
        })?;
        self.bindings
            .write()
            .parameter_patterns
            .insert(name.to_owned(), pattern);
        Ok(())
    }

    /// Resolve an immutable route snapshot at startup. A missing binding,
    /// conflicting path, duplicate method or duplicate name fails validation.
    /// Exact host routes take precedence over unconstrained routes.
    pub fn try_build_router(&self) -> Result<Router, RouteBuildError> {
        // Capture one coherent snapshot, including concurrent clears. Never
        // invoke middleware factories while holding the registry locks.
        let (routes, bindings, direct) = {
            let declarations = self.routes.read();
            let bindings = self.bindings.read();
            let handlers = self.handlers.read();
            let routes: Vec<_> = declarations
                .iter()
                .map(|info| (info.route.clone(), info.registered))
                .collect();
            (routes, bindings.clone(), handlers.clone())
        };
        let mut names = HashSet::new();
        let mut paths = HashSet::new();
        let mut matcher = matchit::Router::new();
        let mut endpoints: HashMap<(String, HttpMethod), Hosts> = HashMap::new();
        let mut register_path = |path: &str| -> Result<(), RouteBuildError> {
            if !path.starts_with('/')
                || path.contains(['?', '#'])
                || path
                    .split('/')
                    .any(|segment| segment.starts_with([':', '*']))
            {
                return Err(RouteBuildError(format!("invalid route {path:?}")));
            }
            if paths.insert(path.to_owned()) {
                matcher
                    .insert(path, ())
                    .map_err(|e| RouteBuildError(format!("{path}: {e}")))?;
            }
            Ok(())
        };
        for (path, methods) in &direct {
            register_path(path)?;
            for (method, handler) in methods {
                let key = match *method {
                    http::Method::GET => HttpMethod::Get,
                    http::Method::POST => HttpMethod::Post,
                    http::Method::PUT => HttpMethod::Put,
                    http::Method::PATCH => HttpMethod::Patch,
                    http::Method::DELETE => HttpMethod::Delete,
                    http::Method::OPTIONS => HttpMethod::Options,
                    http::Method::HEAD => HttpMethod::Head,
                    _ => return Err(RouteBuildError(format!("unsupported method {method}"))),
                };
                let entry = endpoints.entry((path.clone(), key)).or_default();
                entry.direct = true;
                entry.fallback = Some(apply_constraints(
                    handler.build(),
                    constraints(path, std::iter::empty(), &bindings.parameter_patterns)?,
                ));
            }
        }

        for (route, registered) in &routes {
            let path = route.uri.as_str();
            let patterns = route_patterns(path)?;
            if route.methods.is_empty() {
                return Err(RouteBuildError(format!("missing HTTP method for {path}")));
            }
            if let Some(name) = route.name.as_deref() {
                if !names.insert(name) {
                    return Err(RouteBuildError(format!("duplicate route name {name:?}")));
                }
            }
            // An Axum handler already owns this endpoint. Its name is still
            // checked alongside the declarative routes above.
            if *registered {
                continue;
            }
            let service = bindings.resolve(route)?;
            for pattern in patterns {
                register_path(&pattern)?;
                for method in &route.methods {
                    let hosts = endpoints.entry((pattern.clone(), *method)).or_default();
                    let previous = if let Some(domain) = route.metadata("domain") {
                        insert_domain(hosts, domain, service.clone())?
                    } else {
                        hosts.fallback.replace(service.clone())
                    };
                    if previous.is_some() {
                        return Err(RouteBuildError(format!(
                            "duplicate route {method} {pattern}"
                        )));
                    }
                }
            }
        }

        let mut by_path: HashMap<String, MethodRouter> = HashMap::new();
        for ((path, method), mut hosts) in endpoints {
            let methods = by_path.entry(path).or_default();
            let route = if hosts.domains.is_empty() && hosts.subdomains.is_empty() && hosts.direct {
                // Keep the direct functions on the original Axum fast path.
                hosts
                    .fallback
                    .take()
                    .expect("direct handler was registered")
            } else {
                let hosts = Arc::new(hosts);
                on(method_filter(method), move |mut req: Request| {
                    let service = hosts.pick(&mut req);
                    async move {
                        match service {
                            Some(service) => service
                                .oneshot(req)
                                .await
                                .unwrap_or_else(|never| match never {}),
                            None => not_found_fallback().await,
                        }
                    }
                })
            };
            *methods = std::mem::take(methods).merge(route);
        }
        let mut router = Router::new();
        for (path, methods) in by_path {
            router = router.route(
                &path,
                methods
                    .fallback(method_not_allowed_fallback)
                    .route_layer(middleware::from_fn(rf_request::capture_path_params)),
            );
        }
        Ok(router.fallback(not_found_fallback))
    }
}
