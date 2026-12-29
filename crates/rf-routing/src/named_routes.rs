//! Named routes for URL generation.

use std::collections::HashMap;

/// Route parameter value.
#[derive(Debug, Clone)]
pub enum ParamValue {
    String(String),
    Number(i64),
}

impl From<&str> for ParamValue {
    fn from(s: &str) -> Self {
        ParamValue::String(s.to_string())
    }
}

impl From<String> for ParamValue {
    fn from(s: String) -> Self {
        ParamValue::String(s)
    }
}

impl From<i64> for ParamValue {
    fn from(n: i64) -> Self {
        ParamValue::Number(n)
    }
}

impl From<i32> for ParamValue {
    fn from(n: i32) -> Self {
        ParamValue::Number(n as i64)
    }
}

impl ParamValue {
    /// Convert to string representation.
    pub fn as_str(&self) -> String {
        match self {
            ParamValue::String(s) => s.clone(),
            ParamValue::Number(n) => n.to_string(),
        }
    }
}

/// A named route definition.
#[derive(Debug, Clone)]
pub struct NamedRoute {
    name: String,
    pattern: String,
}

impl NamedRoute {
    /// Create a new named route.
    pub fn new(name: impl Into<String>, pattern: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            pattern: pattern.into(),
        }
    }

    /// Get the route name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Get the route pattern.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Generate a URL with raw path parameters. Values are encoded once as
    /// path segments, so reserved characters do not become query or fragment data.
    pub fn url(&self, params: &HashMap<String, ParamValue>) -> String {
        let mut url = self.pattern.clone();

        for (key, value) in params {
            let placeholder = format!("{{{}}}", key);
            let encoded = crate::url_generation::url_encode(&value.as_str());
            url = url.replace(&placeholder, &encoded);
        }

        url
    }
    pub(crate) fn resolve<'a>(
        &self,
        params: &'a HashMap<String, ParamValue>,
        defaults: &'a HashMap<String, ParamValue>,
    ) -> Option<String> {
        let pattern = self.pattern.strip_prefix('/')?;
        let mut rendered = Vec::new();
        let mut used = std::collections::HashSet::new();
        for segment in pattern.split('/') {
            if let Some(parameter) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let (parameter, wildcard) = parameter
                    .strip_prefix('*')
                    .map_or((parameter, false), |name| (name, true));
                let (parameter, optional) = parameter
                    .strip_suffix('?')
                    .map_or((parameter, false), |name| (name, true));
                if parameter.is_empty()
                    || !parameter
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    || !used.insert(parameter)
                {
                    return None;
                }
                match params.get(parameter).or_else(|| defaults.get(parameter)) {
                    None if optional => continue,
                    None => return None,
                    Some(value) => {
                        let raw = value.as_str();
                        if raw.is_empty() || matches!(raw.as_str(), "." | "..") {
                            return None;
                        }
                        let encoded = if wildcard {
                            raw.split('/')
                                .map(|part| {
                                    (!matches!(part, "" | "." | ".."))
                                        .then(|| crate::url_generation::url_encode(part))
                                })
                                .collect::<Option<Vec<_>>>()?
                                .join("/")
                        } else {
                            crate::url_generation::url_encode(&raw)
                        };
                        rendered.push(encoded);
                    }
                }
            } else {
                if segment.contains(['{', '}', '?', '#', '\\']) || matches!(segment, "." | "..") {
                    return None;
                }
                rendered.push(segment.to_owned());
            }
        }
        let mut url = format!("/{}", rendered.join("/"));
        if url.starts_with("//") {
            return None;
        }

        let mut extra: Vec<_> = params
            .iter()
            .filter(|(key, _)| !used.contains(key.as_str()))
            .collect();
        extra.sort_unstable_by_key(|(left, _)| *left);
        for (index, (key, value)) in extra.into_iter().enumerate() {
            url.push(if index == 0 { '?' } else { '&' });
            url.push_str(&crate::url_generation::url_encode(key));
            url.push('=');
            url.push_str(&crate::url_generation::url_encode(&value.as_str()));
        }
        url.parse::<http::Uri>().ok()?;
        Some(url)
    }
}

/// Route registry for managing named routes.
#[derive(Debug, Clone, Default)]
pub struct RouteRegistry {
    routes: HashMap<String, NamedRoute>,
    actions: HashMap<String, Vec<NamedRoute>>,
}

impl RouteRegistry {
    /// Create a new route registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a named route.
    pub fn register(&mut self, route: NamedRoute) {
        self.routes.insert(route.name().to_string(), route);
    }

    /// Register an invokable handler or a Controller@method path. No route
    /// name is required. Keep declaration order for route aliases.
    pub fn register_action(&mut self, handler: &str, pattern: &str) {
        if !handler.is_empty() {
            self.actions
                .entry(handler.to_owned())
                .or_default()
                .push(NamedRoute::new(handler, pattern));
        }
    }

    /// Return the first matching path whose required parameters are present.
    pub fn action(&self, handler: &str, params: &HashMap<String, String>) -> Option<String> {
        let params = params
            .iter()
            .map(|(k, v)| (k.clone(), ParamValue::String(v.clone())))
            .collect();
        self.actions
            .get(handler)?
            .iter()
            .find_map(|action| action.resolve(&params, &HashMap::new()))
    }

    /// Get a route by name.
    pub fn get(&self, name: &str) -> Option<&NamedRoute> {
        self.routes.get(name)
    }

    /// Generate URL for a named route.
    pub fn url(&self, name: &str, params: &HashMap<String, ParamValue>) -> Option<String> {
        self.routes.get(name).map(|route| route.url(params))
    }

    /// Resolve required placeholders and encode supplemental query parameters.
    pub fn resolve(&self, name: &str, params: &HashMap<String, String>) -> Option<String> {
        let converted = params
            .iter()
            .map(|(k, v)| (k.clone(), ParamValue::String(v.clone())))
            .collect();
        self.routes.get(name)?.resolve(&converted, &HashMap::new())
    }

    /// Check if a route exists.
    pub fn has(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }

    /// Get all route names.
    pub fn names(&self) -> Vec<String> {
        self.routes.keys().cloned().collect()
    }
}

/// Builder for creating route URLs.
pub struct RouteUrlBuilder {
    route: NamedRoute,
    params: HashMap<String, ParamValue>,
}

impl RouteUrlBuilder {
    /// Create a new route URL builder.
    pub fn new(route: NamedRoute) -> Self {
        Self {
            route,
            params: HashMap::new(),
        }
    }

    /// Add a parameter.
    pub fn param(mut self, key: impl Into<String>, value: impl Into<ParamValue>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }

    /// Build the URL.
    pub fn build(self) -> String {
        self.route.url(&self.params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_named_route() {
        let route = NamedRoute::new("users.show", "/users/{id}");
        assert_eq!(route.name(), "users.show");
        assert_eq!(route.pattern(), "/users/{id}");
    }

    #[test]
    fn test_route_url_generation() {
        let route = NamedRoute::new("users.show", "/users/{id}");
        let mut params = HashMap::new();
        params.insert("id".to_string(), ParamValue::Number(123));

        let url = route.url(&params);
        assert_eq!(url, "/users/123");
    }

    #[test]
    fn route_values_cannot_inject_other_placeholders_or_delimiters() {
        let user = NamedRoute::new("users.item", "/users/{id}/items/{item}");
        let params = HashMap::from([
            ("id".to_owned(), ParamValue::from("{item}/other")),
            ("item".to_owned(), ParamValue::from("a ?q=あ#%")),
        ]);
        assert_eq!(
            user.url(&params),
            "/users/%7Bitem%7D%2Fother/items/a%20%3Fq%3D%E3%81%82%23%25"
        );
    }

    #[test]
    fn test_route_registry() {
        let mut registry = RouteRegistry::new();

        let route1 = NamedRoute::new("users.index", "/users");
        let route2 = NamedRoute::new("users.show", "/users/{id}");

        registry.register(route1);
        registry.register(route2);

        assert!(registry.has("users.index"));
        assert!(registry.has("users.show"));
        assert!(!registry.has("posts.index"));

        let mut params = HashMap::new();
        params.insert("id".to_string(), ParamValue::Number(456));

        let url = registry.url("users.show", &params);
        assert_eq!(url, Some("/users/456".to_string()));
    }

    #[test]
    fn test_route_url_builder() {
        let route = NamedRoute::new("posts.show", "/posts/{id}/comments/{comment_id}");
        let url = RouteUrlBuilder::new(route)
            .param("id", 123)
            .param("comment_id", 456)
            .build();

        assert_eq!(url, "/posts/123/comments/456");
    }

    #[test]
    fn test_param_value_conversion() {
        let string_param: ParamValue = "test".into();
        assert_eq!(string_param.as_str(), "test");

        let number_param: ParamValue = 123i64.into();
        assert_eq!(number_param.as_str(), "123");

        let i32_param: ParamValue = 42i32.into();
        assert_eq!(i32_param.as_str(), "42");
    }
}
