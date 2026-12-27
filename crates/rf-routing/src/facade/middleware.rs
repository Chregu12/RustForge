use super::{
    dispatch::{Layer, RouteBuildError},
    options::EXCLUDE,
};
use crate::{GlobalRouter, Route};
use axum::{
    extract::{RawPathParams, Request},
    http::{Extensions, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
};

type ParameterizedLayer = Arc<dyn Fn(Arc<[String]>) -> Layer + Send + Sync>;
const MAX_GROUP_DEPTH: usize = 32;

#[derive(Clone, Default)]
pub(super) struct MiddlewareBindings {
    pub(super) layers: HashMap<String, Layer>,
    parameterized: HashMap<String, ParameterizedLayer>,
    groups: HashMap<String, Vec<String>>,
}

impl MiddlewareBindings {
    pub(super) fn resolve(&self, route: &Route) -> Result<Vec<Layer>, RouteBuildError> {
        let mut plan = MiddlewarePlan {
            bindings: self,
            route,
            active: Vec::new(),
            seen: HashSet::new(),
            layers: Vec::new(),
        };
        for name in &route.middleware {
            plan.resolve(name)?;
        }
        Ok(plan.layers)
    }
}

struct MiddlewarePlan<'a> {
    bindings: &'a MiddlewareBindings,
    route: &'a Route,
    active: Vec<&'a str>,
    seen: HashSet<&'a str>,
    layers: Vec<Layer>,
}

impl<'a> MiddlewarePlan<'a> {
    fn resolve(&mut self, name: &'a str) -> Result<(), RouteBuildError> {
        let (alias, arguments) = name
            .split_once(':')
            .map_or((name, None), |(alias, arguments)| (alias, Some(arguments)));
        let excluded = |key| self.route.metadata.contains_key(&format!("{EXCLUDE}{key}"));
        if excluded(name) || (alias != name && excluded(alias)) {
            return Ok(());
        }
        if self.active.contains(&name) || self.active.len() >= MAX_GROUP_DEPTH {
            return Err(self.error(format!(
                "cyclic or too deeply nested middleware group {name:?}"
            )));
        }
        if !self.seen.insert(name) {
            return Ok(());
        }
        let group = self.bindings.groups.get(name);
        let layer = self.bindings.layers.get(name);
        match (layer, group) {
            (Some(_), Some(_)) => {
                return Err(self.error(format!("middleware {name:?} is both a layer and a group")))
            }
            (Some(layer), None) => self.layers.push(layer.clone()),
            (None, Some(group)) => {
                self.active.push(name);
                for entry in group {
                    self.resolve(entry)?;
                }
                self.active.pop();
            }
            (None, None) => {
                let Some(factory) = self.bindings.parameterized.get(alias) else {
                    return Err(self.error(format!("unbound middleware {name:?}")));
                };
                let arguments: Vec<_> = arguments.map_or_else(Vec::new, |arguments| {
                    arguments.split(',').map(str::to_owned).collect()
                });
                if arguments.iter().any(String::is_empty) {
                    return Err(self.error(format!("invalid arguments for middleware {name:?}")));
                }
                self.layers.push(factory(arguments.into()));
            }
        }
        Ok(())
    }

    fn error(&self, reason: String) -> RouteBuildError {
        RouteBuildError(format!("{}: {reason}", self.route.uri))
    }
}

impl GlobalRouter {
    /// Define a named, ordered set of middleware. Entries may reference other
    /// groups and aliases. Group expansion is validated when the router builds.
    pub fn bind_middleware_group(
        &self,
        name: impl Into<String>,
        middleware: impl IntoIterator<Item = impl Into<String>>,
    ) {
        let members = middleware.into_iter().map(Into::into).collect();
        self.bindings
            .write()
            .middleware
            .groups
            .insert(name.into(), members);
    }

    /// Bind middleware that receives configured arguments from descriptors such
    /// as `permission:edit,post`. The arguments come from route declarations.
    pub fn bind_middleware_parameters<F, Fut, R>(&self, name: impl Into<String>, handler: F)
    where
        F: Fn(Arc<[String]>, Request, Next) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoResponse + 'static,
    {
        let previous = self.bindings.write().middleware.parameterized.insert(
            name.into(),
            Arc::new(move |arguments| {
                let handler = handler.clone();
                let layer = middleware::from_fn(move |request, next| {
                    handler(arguments.clone(), request, next)
                });
                Arc::new(move |router| router.layer(layer.clone()))
            }),
        );
        drop(previous);
    }

    /// Bind an asynchronous route model resolver as named middleware. It
    /// receives all decoded path parameters and request extensions so it can
    /// scope a child lookup to a parent and the authenticated caller. Apply
    /// authorization before this middleware. The controller receives the
    /// resolved model through `axum::Extension<T>` and missing models yield 404.
    pub fn bind_scoped_model<T, F, Fut, E>(&self, name: impl Into<String>, resolver: F)
    where
        T: Clone + Send + Sync + 'static,
        F: Fn(HashMap<String, String>, Extensions) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<T>, E>> + Send + 'static,
        E: IntoResponse + Send + 'static,
    {
        self.bind_middleware_layer(
            name,
            middleware::from_fn(
                move |params: RawPathParams, mut request: Request, next: Next| {
                    let args = params
                        .iter()
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                        .collect();
                    let result = resolver(args, request.extensions().clone());
                    async move {
                        let response: Response = match result.await {
                            Ok(Some(model)) => {
                                request.extensions_mut().insert(model);
                                return next.run(request).await;
                            }
                            Ok(None) => StatusCode::NOT_FOUND.into_response(),
                            Err(error) => error.into_response(),
                        };
                        response
                    }
                },
            ),
        );
    }
}
