//! URL generation helpers

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rf_global_helpers::navigation;
use std::collections::HashMap;

const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Prefer an explicitly supplied base, then the application's configured public origin.
pub fn url(path: &str, base_url: Option<&str>) -> String {
    let configured = navigation::origin();
    let base = base_url
        .or(configured.as_deref())
        .unwrap_or("http://localhost:3000");
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

pub fn secure_url(path: &str, base_url: Option<&str>) -> String {
    let base = url(path, base_url);
    match base.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => base,
    }
}

/// Generate a URL to an asset
pub fn asset(path: &str, base_url: Option<&str>) -> String {
    url(
        &format!("/assets/{}", path.trim_start_matches('/')),
        base_url,
    )
}

/// Generate a URL to a secure asset
pub fn secure_asset(path: &str, base_url: Option<&str>) -> String {
    secure_url(
        &format!("/assets/{}", path.trim_start_matches('/')),
        base_url,
    )
}

/// Resolve an application route, failing explicitly on absent required parameters.
pub fn route(name: &str, params: HashMap<String, String>) -> Option<String> {
    navigation::route(name, &params)
}
pub use navigation::{current, full, previous};

/// The handler key is the same one supplied to the router, including an
/// optional Controller@method qualifier.
pub fn action(handler: &str, params: HashMap<String, String>) -> Option<String> {
    navigation::action(handler, &params)
}

pub fn to_action(
    handler: &str,
    params: HashMap<String, String>,
) -> Option<rf_global_helpers::RedirectResponse> {
    action(handler, params).map(rf_global_helpers::redirect)
}

pub fn to_route(
    name: &str,
    params: HashMap<String, String>,
) -> Option<rf_global_helpers::RedirectResponse> {
    route(name, params).map(rf_global_helpers::redirect)
}

/// URL encode a string
pub fn encode(value: &str) -> String {
    utf8_percent_encode(value, COMPONENT).to_string()
}

/// URL decode a string
pub fn decode(value: &str) -> Result<String, String> {
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map(|s| s.to_string())
        .map_err(|e| e.to_string())
}

/// Build a query string from parameters
pub fn build_query(params: HashMap<String, String>) -> String {
    let mut parts = params
        .into_iter()
        .map(|(k, v)| format!("{}={}", encode(&k), encode(&v)))
        .collect::<Vec<_>>();
    parts.sort();
    parts.join("&")
}

/// Parse a form query. Repeated names retain the last value.
pub fn parse_query(query: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes())
        .into_owned()
        .collect()
}

/// Match a glob against the current path or configured absolute URL.
pub fn is_url(pattern: &str) -> bool {
    let expression = regex::escape(pattern).replace(r"\*", ".*");
    regex::Regex::new(&format!("^{expression}$")).is_ok_and(|re| {
        re.is_match(&current())
            || re.is_match(navigation::path().trim_start_matches('/'))
            || re.is_match(&navigation::path())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url() {
        assert_eq!(url("/users", None), "http://localhost:3000/users");
        assert_eq!(url("users", None), "http://localhost:3000/users");
        assert_eq!(
            url("/users", Some("http://example.com")),
            "http://example.com/users"
        );
    }

    #[test]
    fn test_secure_url() {
        assert_eq!(secure_url("/users", None), "https://localhost:3000/users");
        assert_eq!(
            secure_url("/users", Some("https://example.com")),
            "https://example.com/users"
        );
    }

    #[test]
    fn test_asset() {
        assert_eq!(
            asset("css/app.css", None),
            "http://localhost:3000/assets/css/app.css"
        );
        assert_eq!(
            asset("/css/app.css", None),
            "http://localhost:3000/assets/css/app.css"
        );
    }

    #[test]
    fn test_encode() {
        assert_eq!(encode("hello world"), "hello%20world");
        assert_eq!(encode("hello<>world"), "hello%3C%3Eworld");
    }

    #[test]
    fn test_decode() {
        assert_eq!(decode("hello%20world").unwrap(), "hello world");
        assert_eq!(decode("hello%3C%3Eworld").unwrap(), "hello<>world");
    }

    #[test]
    fn test_build_query() {
        let mut params = HashMap::new();
        params.insert("foo".to_string(), "bar".to_string());
        params.insert("baz".to_string(), "qux".to_string());
        let query = build_query(params);
        // Order is not guaranteed, so check both possibilities
        assert!(query == "foo=bar&baz=qux" || query == "baz=qux&foo=bar");
    }

    #[test]
    fn test_parse_query() {
        let params = parse_query("foo=bar&baz=qux");
        assert_eq!(params.get("foo"), Some(&"bar".to_string()));
        assert_eq!(params.get("baz"), Some(&"qux".to_string()));
    }

    #[test]
    fn test_route() {
        let mut params = HashMap::new();
        params.insert("id".to_string(), "123".to_string());
        assert!(route("not-registered.show", params).is_none());
        assert_eq!(encode("a/?b&c=ü#"), "a%2F%3Fb%26c%3D%C3%BC%23");
        assert_eq!(parse_query("a=b+c&x=%26")["a"], "b c");
    }
}
