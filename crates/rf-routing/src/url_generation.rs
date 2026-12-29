//! URL generation helpers.

use crate::named_routes::{NamedRoute, ParamValue, RouteRegistry};
use crate::signed_urls::{parse_signature, query_key, SignedUrl, SignedUrlBuilder};
use http::{
    header::HOST,
    uri::{Authority, Scheme},
    HeaderMap, Uri,
};
use std::collections::HashMap;

pub(crate) fn url_encode(s: &str) -> String {
    let mut encoded = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    encoded
}

/// URL generator for creating URLs from routes.
pub struct UrlGenerator {
    registry: RouteRegistry,
    base_url: String,
    origin: Option<ApplicationOrigin>,
    secret: String,
    defaults: HashMap<String, ParamValue>,
    previous_keys: Vec<String>,
}

impl UrlGenerator {
    /// Create a new URL generator.
    pub fn new(base_url: impl Into<String>, secret: impl Into<String>) -> Self {
        Self::from_registry(base_url, secret, RouteRegistry::new())
    }

    pub(crate) fn from_registry(
        base_url: impl Into<String>,
        secret: impl Into<String>,
        registry: RouteRegistry,
    ) -> Self {
        let base_url = base_url.into();
        let origin = ApplicationOrigin::parse(&base_url);
        Self {
            registry,
            base_url,
            origin,
            secret: secret.into(),
            defaults: HashMap::new(),
            previous_keys: Vec::new(),
        }
    }

    /// Register a named route.
    pub fn register(&mut self, route: NamedRoute) {
        self.registry.register(route);
    }

    /// Generate a URL for a named route.
    pub fn route(&self, name: &str, params: HashMap<String, ParamValue>) -> Option<String> {
        self.registry.url(name, &params)
    }

    /// Set a default for a named path placeholder. Explicit parameters win.
    /// Use generator instances with application or request-specific lifetimes
    /// rather than changing defaults on a shared live instance.
    pub fn default_parameter(&mut self, name: impl Into<String>, value: impl Into<ParamValue>) {
        self.defaults.insert(name.into(), value.into());
    }

    /// Accept a previous HMAC key during a key rotation. New links use only
    /// the key supplied to [`Self::new`].
    pub fn add_previous_signing_key(&mut self, key: impl Into<String>) {
        self.previous_keys.push(key.into());
    }

    /// Build a relative URL and put parameters not consumed by the path in its
    /// query. Supports whole-segment optional `{value?}` and catch-all
    /// `{*path}` placeholders. Missing required values and invalid patterns
    /// return `None`.
    pub fn route_with_query(
        &self,
        name: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Option<String> {
        self.registry.get(name)?.resolve(params, &self.defaults)
    }

    /// Build an absolute URL using the configured public HTTP(S) origin.
    pub fn absolute_route(
        &self,
        name: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Option<String> {
        let path = self.route_with_query(name, params)?;
        Some(format!("{}{path}", self.signing_base()?))
    }

    /// Generate a signed URL bound to the configured origin.
    pub fn signed_route(
        &self,
        name: &str,
        params: HashMap<String, ParamValue>,
        expires_in_minutes: Option<i64>,
    ) -> Option<SignedUrl> {
        self.sign(self.absolute_route(name, &params)?, expires_in_minutes)
    }

    /// Generate a signature for the path and query alone. Use only when the
    /// same link is intentionally valid at multiple origins.
    pub fn relative_signed_route(
        &self,
        name: &str,
        params: HashMap<String, ParamValue>,
        expires_in_minutes: Option<i64>,
    ) -> Option<SignedUrl> {
        self.sign(self.route_with_query(name, &params)?, expires_in_minutes)
    }

    fn sign(&self, url: String, expires_in_minutes: Option<i64>) -> Option<SignedUrl> {
        if self.secret.is_empty() {
            return None;
        }
        if let Some((_, query)) = url.split_once('?') {
            for parameter in query.split('&') {
                let key = query_key(
                    parameter
                        .split_once('=')
                        .map_or(parameter, |(name, _)| name),
                )?;
                if matches!(key.as_str(), "signature" | "expires") {
                    return None;
                }
            }
        }
        let mut builder = SignedUrlBuilder::new(url, &self.secret);
        if let Some(minutes) = expires_in_minutes {
            builder = builder.expires_in_minutes(minutes);
        }
        Some(builder.build())
    }

    /// Verify a signed HTTP request against this generator's configured origin.
    ///
    /// Configure an absolute HTTP(S) origin, such as `https://example.com`.
    /// The URI authority and `Host` header, when present, must both match
    /// that origin using their effective port. Origin-form requests use
    /// `Host` and the configured scheme. Forwarding headers are ignored
    /// unless a separate layer first normalizes the request.
    pub fn verify_signed_request(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        self.verify_signed_request_ignoring(uri, headers, &[])
    }

    /// Verify an origin-bound link with optional unsigned presentation
    /// parameters. Keep identity and authorization inputs signed. A name in
    /// this list permits anyone with the link to change that query parameter.
    pub fn verify_signed_request_ignoring(
        &self,
        uri: &Uri,
        headers: &HeaderMap,
        ignored_query: &[&str],
    ) -> bool {
        let Some(origin) = &self.origin else {
            return false;
        };
        if !origin.matches_request(uri, headers) {
            return false;
        }
        let Some(path_and_query) = uri.path_and_query() else {
            return false;
        };
        let url = format!(
            "{}{path_and_query}",
            self.signing_base().expect("origin checked above")
        );
        self.verify_url(&url, ignored_query)
    }

    /// Verify a signature created by [`Self::relative_signed_route`].
    pub fn verify_relative_signed_request(&self, uri: &Uri) -> bool {
        self.verify_relative_signed_request_ignoring(uri, &[])
    }

    /// Verify a relative link with explicitly unsigned presentation inputs.
    pub fn verify_relative_signed_request_ignoring(
        &self,
        uri: &Uri,
        ignored_query: &[&str],
    ) -> bool {
        uri.path_and_query()
            .is_some_and(|path| self.verify_url(path.as_str(), ignored_query))
    }

    fn verify_url(&self, url: &str, ignored_query: &[&str]) -> bool {
        !self.secret.is_empty()
            && parse_signature(url, ignored_query).is_some_and(|signed| {
                signed.verify(&self.secret)
                    || self
                        .previous_keys
                        .iter()
                        .any(|key| !key.is_empty() && signed.verify(key))
            })
    }

    fn signing_base(&self) -> Option<&str> {
        self.origin.as_ref()?;
        Some(self.base_url.trim_end_matches('/'))
    }

    /// Get the base URL.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Get the route registry.
    pub fn registry(&self) -> &RouteRegistry {
        &self.registry
    }
}

pub(crate) struct ApplicationOrigin {
    scheme: Scheme,
    authority: Authority,
    default_port: u16,
    port: u16,
}

impl ApplicationOrigin {
    pub(crate) fn parse(base_url: &str) -> Option<Self> {
        let uri: Uri = base_url.parse().ok()?;
        if uri.path() != "/" || uri.query().is_some() || base_url.contains('#') {
            return None;
        }

        let scheme = uri.scheme()?.clone();
        let default_port = match scheme.as_str() {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let authority = uri.authority()?.clone();
        let port = effective_port(&authority, default_port)?;
        Some(Self {
            scheme,
            authority,
            default_port,
            port,
        })
    }

    pub(crate) fn accepts(&self, scheme: &Scheme, authority: &Authority) -> bool {
        scheme == &self.scheme && self.matches_authority(authority)
    }

    fn matches_authority(&self, authority: &Authority) -> bool {
        self.authority.host().eq_ignore_ascii_case(authority.host())
            && effective_port(authority, self.default_port) == Some(self.port)
    }

    fn matches_request(&self, uri: &Uri, headers: &HeaderMap) -> bool {
        if uri.scheme().is_some_and(|scheme| scheme != &self.scheme) {
            return false;
        }
        let authority = uri.authority();
        let mut hosts = headers.get_all(HOST).iter();
        let host = hosts.next();
        if hosts.next().is_some() || (authority.is_none() && host.is_none()) {
            return false;
        }

        authority.is_none_or(|authority| self.matches_authority(authority))
            && host.is_none_or(|host| {
                host.to_str()
                    .ok()
                    .and_then(|host| host.parse::<Authority>().ok())
                    .is_some_and(|authority| self.matches_authority(&authority))
            })
    }
}

fn effective_port(authority: &Authority, default_port: u16) -> Option<u16> {
    if authority.host().is_empty() || authority.as_str().contains('@') {
        return None;
    }

    if authority.as_str() == authority.host() {
        Some(default_port)
    } else {
        authority.port_u16()
    }
}

/// Helper macro for generating URLs.
#[macro_export]
macro_rules! route_params {
    ($($key:expr => $value:expr),* $(,)?) => {{
        let mut params: std::collections::HashMap<String, $crate::ParamValue> = std::collections::HashMap::new();
        $(
            params.insert($key.to_string(), $value.into());
        )*
        params
    }};
}

/// Query string builder.
#[derive(Debug, Clone, Default)]
pub struct QueryStringBuilder {
    params: HashMap<String, String>,
}

impl QueryStringBuilder {
    /// Create a new query string builder.
    pub fn new() -> Self {
        Self {
            params: HashMap::new(),
        }
    }

    /// Add a parameter.
    pub fn add(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }

    /// Build the query string.
    pub fn build(self) -> String {
        if self.params.is_empty() {
            return String::new();
        }

        let pairs: Vec<String> = self
            .params
            .iter()
            .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
            .collect();

        format!("?{}", pairs.join("&"))
    }
}

/// URL builder for constructing complex URLs.
#[derive(Debug, Clone)]
pub struct UrlBuilder {
    base: String,
    path_segments: Vec<String>,
    query_params: HashMap<String, String>,
    fragment: Option<String>,
}

impl UrlBuilder {
    /// Create a new URL builder.
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            path_segments: Vec::new(),
            query_params: HashMap::new(),
            fragment: None,
        }
    }

    /// Add a path segment.
    pub fn segment(mut self, segment: impl Into<String>) -> Self {
        self.path_segments.push(segment.into());
        self
    }

    /// Add a query parameter.
    pub fn query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query_params.insert(key.into(), value.into());
        self
    }

    /// Set the fragment.
    pub fn fragment(mut self, fragment: impl Into<String>) -> Self {
        self.fragment = Some(fragment.into());
        self
    }

    /// Build the final URL.
    pub fn build(self) -> String {
        let mut url = self.base;

        // Add path segments
        for segment in self.path_segments {
            if !url.ends_with('/') && !segment.starts_with('/') {
                url.push('/');
            }
            url.push_str(&segment);
        }

        // Add query parameters
        if !self.query_params.is_empty() {
            let query = QueryStringBuilder::new();
            let query = self
                .query_params
                .into_iter()
                .fold(query, |q, (k, v)| q.add(k, v));
            url.push_str(&query.build());
        }

        // Add fragment
        if let Some(fragment) = self.fragment {
            url.push('#');
            url.push_str(&fragment);
        }

        url
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::named_routes::NamedRoute;

    #[test]
    fn test_url_generator() {
        let mut generator = UrlGenerator::new("https://example.com", "secret");

        let route = NamedRoute::new("users.show", "/users/{id}");
        generator.register(route);

        let params = route_params! {
            "id" => 123
        };

        let url = generator.route("users.show", params);
        assert_eq!(url, Some("/users/123".to_string()));
    }

    #[test]
    fn test_query_string_builder() {
        let query = QueryStringBuilder::new()
            .add("page", "1")
            .add("per_page", "10")
            .add("sort", "name")
            .build();

        assert!(query.starts_with('?'));
        assert!(query.contains("page=1"));
        assert!(query.contains("per_page=10"));
        assert!(query.contains("sort=name"));
    }

    #[test]
    fn test_url_builder() {
        let url = UrlBuilder::new("https://example.com")
            .segment("api")
            .segment("users")
            .segment("123")
            .query("include", "posts")
            .query("fields", "name,email")
            .fragment("profile")
            .build();

        assert!(url.starts_with("https://example.com/api/users/123"));
        assert!(url.contains("include=posts"));
        // The query builder percent-encodes everything outside the RFC 3986
        // unreserved set, so the comma in the value is escaped as %2C.
        assert!(url.contains("fields=name%2Cemail"));
        assert!(url.ends_with("#profile"));
    }

    #[test]
    fn test_url_builder_no_query() {
        let url = UrlBuilder::new("https://example.com")
            .segment("api")
            .segment("users")
            .build();

        assert_eq!(url, "https://example.com/api/users");
    }

    #[test]
    fn test_route_params_macro() {
        let params = route_params! {
            "id" => 123,
            "slug" => "test-post",
        };

        assert_eq!(params.len(), 2);
        assert!(params.contains_key("id"));
        assert!(params.contains_key("slug"));
    }
}
