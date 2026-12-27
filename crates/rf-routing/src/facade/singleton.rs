//! Routes for controller resources with one instance at a given parent path.

use super::{global_router, group::RouteGroupFacade, FacadeRouteBuilder, GlobalRouter};
use crate::{ControllerAction, HttpMethod, Route};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Invalid singleton controller route configuration")]
pub struct SingletonRouteError;

#[derive(Debug, Default)]
struct ActionMiddleware {
    append: Vec<String>,
    remove: Vec<String>,
}

/// Configure and register a singleton controller. A nested singleton takes
/// identifiers for its parents and no identifier for itself.
#[must_use = "register the configured singleton controller with a route registry"]
pub struct SingletonResource {
    name: String,
    controller: String,
    api: bool,
    creatable: bool,
    destroyable: bool,
    parent_parameters: HashMap<String, String>,
    only: Option<HashSet<ControllerAction>>,
    except: HashSet<ControllerAction>,
    middleware: Vec<String>,
    action_middleware: HashMap<ControllerAction, ActionMiddleware>,
}

impl SingletonResource {
    pub(super) fn new(name: String, controller: String, api: bool) -> Self {
        Self {
            name,
            controller,
            api,
            creatable: false,
            destroyable: false,
            parent_parameters: HashMap::new(),
            only: None,
            except: HashSet::new(),
            middleware: Vec::new(),
            action_middleware: HashMap::new(),
        }
    }

    /// Add creation, storage, and deletion routes. API singletons omit the creation form.
    pub fn creatable(mut self) -> Self {
        self.creatable = true;
        self.destroyable = true;
        self
    }

    /// Add a deletion route without adding creation routes.
    pub fn destroyable(mut self) -> Self {
        self.destroyable = true;
        self
    }

    /// Override a parent parameter name, for example `"people", "person"`.
    pub fn parent_parameter(
        mut self,
        parent: impl Into<String>,
        parameter: impl Into<String>,
    ) -> Self {
        self.parent_parameters
            .insert(parent.into(), parameter.into());
        self
    }

    pub fn only(mut self, actions: impl IntoIterator<Item = ControllerAction>) -> Self {
        self.only = Some(actions.into_iter().collect());
        self
    }

    pub fn except(mut self, actions: impl IntoIterator<Item = ControllerAction>) -> Self {
        self.except = actions.into_iter().collect();
        self
    }

    pub fn middleware(mut self, middleware: impl Into<String>) -> Self {
        self.middleware.push(middleware.into());
        self
    }

    pub fn middleware_for(
        mut self,
        action: ControllerAction,
        middleware: impl Into<String>,
    ) -> Self {
        self.action_middleware
            .entry(action)
            .or_default()
            .append
            .push(middleware.into());
        self
    }

    pub fn without_middleware_for(
        mut self,
        action: ControllerAction,
        middleware: impl Into<String>,
    ) -> Self {
        self.action_middleware
            .entry(action)
            .or_default()
            .remove
            .push(middleware.into());
        self
    }

    /// Register this singleton with the facade's global registry.
    pub fn register(self) -> Result<(), SingletonRouteError> {
        self.register_with(global_router())
    }

    /// Register with an explicit registry, such as an isolated application or test fixture.
    pub fn register_with(self, registry: &GlobalRouter) -> Result<(), SingletonRouteError> {
        for route in self.declarations(|methods, path, handler| {
            FacadeRouteBuilder::new(path, methods).metadata("handler", handler)
        })? {
            registry.register_route(route);
        }
        Ok(())
    }

    /// Inherit the active group's prefix, route names, domain and middleware.
    pub fn register_in(self, group: &RouteGroupFacade) -> Result<(), SingletonRouteError> {
        for route in
            self.declarations(|methods, path, handler| group.match_methods(methods, path, handler))?
        {
            global_router().register_route(route);
        }
        Ok(())
    }

    fn path(&self) -> Result<String, SingletonRouteError> {
        let segments: Vec<_> = self.name.split('.').collect();
        let (singleton, parents) = segments.split_last().ok_or(SingletonRouteError)?;
        let mut names = HashSet::new();
        if self.controller.trim().is_empty()
            || self.controller.contains('@')
            || segments.len() > 8
            || !segments
                .iter()
                .all(|part| valid_segment(part) && names.insert(*part))
            || !self
                .parent_parameters
                .keys()
                .all(|name| parents.contains(&name.as_str()))
        {
            return Err(SingletonRouteError);
        }
        let mut path = String::new();
        let mut parameters = HashSet::new();
        for parent in parents {
            let parameter = self
                .parent_parameters
                .get(*parent)
                .cloned()
                .unwrap_or_else(|| default_parameter(parent));
            if !valid_segment(&parameter)
                || parameter.contains('-')
                || !parameters.insert(parameter.clone())
            {
                return Err(SingletonRouteError);
            }
            path.push_str(&format!("/{parent}/{{{parameter}}}"));
        }
        path.push('/');
        path.push_str(singleton);
        Ok(path)
    }

    fn declarations(
        self,
        mut build: impl FnMut(Vec<HttpMethod>, String, String) -> FacadeRouteBuilder,
    ) -> Result<Vec<Route>, SingletonRouteError> {
        use ControllerAction::{Create, Destroy, Edit, Show, Store, Update};

        let path = self.path()?;
        let actions = [
            (
                Create,
                self.creatable && !self.api,
                vec![HttpMethod::Get],
                "/create",
            ),
            (Store, self.creatable, vec![HttpMethod::Post], ""),
            (Show, true, vec![HttpMethod::Get], ""),
            (Edit, !self.api, vec![HttpMethod::Get], "/edit"),
            (Update, true, vec![HttpMethod::Put, HttpMethod::Patch], ""),
            (Destroy, self.destroyable, vec![HttpMethod::Delete], ""),
        ];
        let mut routes = Vec::new();
        for (action, enabled, methods, suffix) in actions {
            if !enabled
                || self.except.contains(&action)
                || self
                    .only
                    .as_ref()
                    .is_some_and(|only| !only.contains(&action))
            {
                continue;
            }
            let action_name = action.as_str();
            let mut builder = build(
                methods,
                format!("{path}{suffix}"),
                format!("{}@{action_name}", self.controller),
            )
            .name(format!("{}.{action_name}", self.name));
            for middleware in &self.middleware {
                builder = builder.middleware(middleware);
            }
            if let Some(overrides) = self.action_middleware.get(&action) {
                for middleware in &overrides.append {
                    builder = builder.middleware(middleware);
                }
                for middleware in &overrides.remove {
                    builder = builder.without_middleware(middleware);
                }
            }
            routes.push(builder.into_route());
        }
        Ok(routes)
    }
}

fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 64
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn default_parameter(resource: &str) -> String {
    let name = if let Some(prefix) = resource
        .strip_suffix("ies")
        .filter(|prefix| !prefix.is_empty())
    {
        format!("{prefix}y")
    } else if !resource.ends_with("ss") && !resource.ends_with("us") {
        resource
            .strip_suffix('s')
            .filter(|name| !name.is_empty())
            .unwrap_or(resource)
            .to_owned()
    } else {
        resource.to_owned()
    };
    name.replace('-', "_")
}
