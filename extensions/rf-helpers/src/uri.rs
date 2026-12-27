//! Immutable HTTP URI operations. An input without an authority uses the
//! configured application origin for resolution, never the inbound Host.
use crate::{e, of, Stringable};
use rf_global_helpers::{navigation, redirect, RedirectResponse};
use std::{
    collections::{HashMap, HashSet},
    fmt,
};
use url::{Position, Url};

/// A URL for use in navigation. Userinfo is rejected to avoid carrying
/// credentials in generated HTML or redirect responses.
#[derive(Clone, Eq, PartialEq)]
pub struct Uri(Url);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    #[error("invalid HTTP URI")]
    Invalid,
    #[error("route or required parameter unavailable")]
    Route,
    #[error("redirect target is outside the application")]
    External,
}

type Result<T> = std::result::Result<T, UriError>;

/// Parse an absolute HTTP(S) URL or resolve a relative application path.
pub fn uri(input: &str) -> Result<Uri> {
    Uri::of(input)
}

fn origin() -> String {
    navigation::origin().unwrap_or_else(|| "http://localhost:3000".to_owned())
}

fn clean(s: &str) -> bool {
    !s.contains('\\') && s.trim() == s && !s.chars().any(char::is_control)
}

impl Uri {
    pub fn of(input: &str) -> Result<Self> {
        if !clean(input) || input.starts_with("//") {
            return Err(UriError::Invalid);
        }
        let base = Url::parse(&origin()).map_err(|_| UriError::Invalid)?;
        let url = base.join(input).map_err(|_| UriError::Invalid)?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path().starts_with("//")
        {
            return Err(UriError::Invalid);
        }
        Ok(Self(url))
    }

    /// Force a path to be local even if the input resembles an absolute URI.
    pub fn to(path: &str) -> Result<Self> {
        if !clean(path) || path.starts_with("//") || Url::parse(path).is_ok() {
            return Err(UriError::Invalid);
        }
        Self::of(&format!("/{}", path.trim_start_matches('/')))
    }

    pub fn route(name: &str, params: &HashMap<String, String>) -> Result<Self> {
        Self::to(&navigation::route(name, params).ok_or(UriError::Route)?)
    }

    pub fn action(handler: &str, params: &HashMap<String, String>) -> Result<Self> {
        Self::to(&navigation::action(handler, params).ok_or(UriError::Route)?)
    }

    /// Use the same canonicalization, defaults and key as the route verifier.
    pub fn signed_route(
        generator: &navigation::UrlGenerator,
        name: &str,
        params: HashMap<String, navigation::ParamValue>,
    ) -> Result<Self> {
        Self::of(
            &generator
                .signed_route(name, params, None)
                .ok_or(UriError::Route)?
                .to_string(),
        )
    }

    pub fn temporary_signed_route(
        generator: &navigation::UrlGenerator,
        name: &str,
        params: HashMap<String, navigation::ParamValue>,
        minutes: i64,
    ) -> Result<Self> {
        if minutes <= 0 {
            return Err(UriError::Invalid);
        }
        Self::of(
            &generator
                .signed_route(name, params, Some(minutes))
                .ok_or(UriError::Route)?
                .to_string(),
        )
    }

    pub fn current() -> Result<Self> {
        Self::of(&navigation::full())
    }
    pub fn previous(default: &str) -> Result<Self> {
        Self::to(&navigation::previous(default))
    }
    pub fn scheme(&self) -> &str {
        self.0.scheme()
    }
    pub fn authority(&self) -> &str {
        &self.0[Position::BeforeHost..Position::AfterPort]
    }
    pub fn host(&self) -> &str {
        self.0.host_str().unwrap_or_default()
    }
    pub fn port(&self) -> Option<u16> {
        self.0.port()
    }
    pub fn path(&self) -> &str {
        self.0.path()
    }
    pub fn path_segments(&self) -> impl Iterator<Item = &str> {
        self.0
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|v| !v.is_empty())
    }
    pub fn query(&self) -> Vec<(String, String)> {
        self.0.query_pairs().into_owned().collect()
    }
    pub fn fragment(&self) -> Option<&str> {
        self.0.fragment()
    }
    pub fn value(&self) -> &str {
        self.0.as_str()
    }

    /// Build a new URI. The original and its query ordering remain untouched.
    pub fn with_scheme(&self, scheme: &str) -> Result<Self> {
        if !matches!(scheme, "http" | "https") {
            return Err(UriError::Invalid);
        }
        let mut next = self.clone();
        next.0.set_scheme(scheme).map_err(|_| UriError::Invalid)?;
        Ok(next)
    }
    pub fn with_host(&self, host: &str) -> Result<Self> {
        if !clean(host)
            || host.is_empty()
            || host.contains(['@', '/', '#', '?'])
            || (host.contains(':') && !host.starts_with('['))
        {
            return Err(UriError::Invalid);
        }
        let host = url::Host::parse(host).map_err(|_| UriError::Invalid)?;
        let mut next = self.clone();
        next.0
            .set_host(Some(&host.to_string()))
            .map_err(|_| UriError::Invalid)?;
        Ok(next)
    }
    pub fn with_port(&self, port: Option<u16>) -> Result<Self> {
        if port == Some(0) {
            return Err(UriError::Invalid);
        }
        let mut next = self.clone();
        next.0.set_port(port).map_err(|_| UriError::Invalid)?;
        Ok(next)
    }
    pub fn with_path(&self, path: &str) -> Result<Self> {
        if !clean(path) || path.starts_with("//") {
            return Err(UriError::Invalid);
        }
        let mut next = self.clone();
        next.0.set_path(path);
        if next.path().starts_with("//") {
            return Err(UriError::Invalid);
        }
        Ok(next)
    }
    pub fn with_query<K: AsRef<str>, V: AsRef<str>>(
        &self,
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let pairs: Vec<_> = pairs.into_iter().collect();
        let removed: HashSet<&str> = pairs.iter().map(|(k, _)| k.as_ref()).collect();
        let rest = self
            .0
            .query_pairs()
            .filter(|(k, _)| !removed.contains(k.as_ref()));
        self.replace_query(rest)
            .push_onto_query(pairs.iter().map(|(k, v)| (k.as_ref(), v.as_ref())))
    }
    pub fn with_query_if_missing<K: AsRef<str>, V: AsRef<str>>(
        &self,
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let keys: HashSet<_> = self.0.query_pairs().map(|(k, _)| k).collect();
        self.push_onto_query(
            pairs
                .into_iter()
                .filter(|(k, _)| !keys.contains(k.as_ref())),
        )
    }
    pub fn push_onto_query<K: AsRef<str>, V: AsRef<str>>(
        &self,
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let mut next = self.clone();
        for (k, v) in pairs {
            next.0.query_pairs_mut().append_pair(k.as_ref(), v.as_ref());
        }
        next
    }
    pub fn without_query(&self, keys: &[&str]) -> Self {
        self.replace_query(
            self.0
                .query_pairs()
                .filter(|(k, _)| !keys.contains(&k.as_ref())),
        )
    }
    pub fn replace_query<K: AsRef<str>, V: AsRef<str>>(
        &self,
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let mut next = self.clone();
        next.0.set_query(None);
        next.push_onto_query(pairs)
    }
    pub fn with_fragment(&self, fragment: &str) -> Self {
        let mut next = self.clone();
        next.0.set_fragment(Some(fragment));
        next
    }
    pub fn without_fragment(&self) -> Self {
        let mut next = self.clone();
        next.0.set_fragment(None);
        next
    }
    pub fn to_stringable(&self) -> Stringable {
        of(self.value())
    }
    pub fn to_html(&self) -> String {
        e(self.value())
    }
    pub fn decode(&self) -> Result<String> {
        crate::url::decode(self.value()).map_err(|_| UriError::Invalid)
    }

    /// Redirect only to a local path on this application's public origin.
    pub fn redirect(&self) -> Result<RedirectResponse> {
        let local = Url::parse(&origin()).map_err(|_| UriError::Invalid)?;
        if self.0.origin() != local.origin() || self.path().starts_with("//") {
            return Err(UriError::External);
        }
        Ok(redirect(&self.0[Position::BeforePath..]))
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.value())
    }
}
impl fmt::Debug for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Uri")
            .field("origin", &self.0.origin().ascii_serialization())
            .finish_non_exhaustive()
    }
}
impl std::str::FromStr for Uri {
    type Err = UriError;
    fn from_str(input: &str) -> Result<Self> {
        Self::of(input)
    }
}
impl serde::Serialize for Uri {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.value())
    }
}
