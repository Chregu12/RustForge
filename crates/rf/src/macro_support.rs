//! Runtime paths used by the facade proc macros.

pub use rf_web::SessionFacade as Session;
pub use {jiff, rf_db_facade, rf_orm, rf_queue, rf_validation};
pub use {serde, serde_json};

use axum::{
    extract::Request,
    http::{header, HeaderValue, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::collections::HashMap;

tokio::task_local! {
    static BACK_LOCATION: Option<HeaderValue>;
}

fn valid_location(value: &str, external: bool) -> Option<HeaderValue> {
    if value.contains('\\')
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return None;
    }
    let target = value.split('#').next()?;
    let uri = target.parse::<Uri>().ok()?;
    let local = target.starts_with('/')
        && !target.starts_with("//")
        && uri.scheme().is_none()
        && uri.authority().is_none();
    let remote = external
        && matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.authority().is_some_and(|authority| {
            !authority.as_str().contains('@') && !authority.host().is_empty()
        });
    (local || remote)
        .then(|| HeaderValue::from_str(value).ok())
        .flatten()
}

fn previous_location(request: &Request) -> Option<HeaderValue> {
    let mut values = request.headers().get_all(header::REFERER).iter();
    let referer = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    if referer.starts_with('/') {
        return valid_location(referer, false);
    }

    let uri = referer.parse::<Uri>().ok()?;
    let authority = uri.authority()?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || authority.as_str().contains('@') {
        return None;
    }
    let mut hosts = request.headers().get_all(header::HOST).iter();
    let host = hosts.next()?.to_str().ok()?;
    if hosts.next().is_some() || !authority.as_str().eq_ignore_ascii_case(host) {
        return None;
    }
    // Always send a local path, even if the supplied Host is untrusted.
    valid_location(uri.path_and_query()?.as_str(), false)
}

pub(crate) async fn redirect_scope(request: Request, next: Next) -> Response {
    let previous = previous_location(&request);
    BACK_LOCATION.scope(previous, next.run(request)).await
}

#[must_use]
pub struct MacroRedirect {
    location: Result<HeaderValue, StatusCode>,
    status: StatusCode,
    flashes: Vec<(String, serde_json::Value)>,
}

impl MacroRedirect {
    fn new(location: Option<HeaderValue>) -> Self {
        Self {
            location: location.ok_or(StatusCode::BAD_REQUEST),
            status: StatusCode::FOUND,
            flashes: Vec::new(),
        }
    }

    /// Choose the redirect response status.
    pub fn status(mut self, status: StatusCode) -> Self {
        self.status = status;
        self
    }

    /// Flash a value into the current HTTP session for the next request.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.flashes.push((key.into(), value.into()));
        self
    }

    /// Build the Axum response.
    pub fn build(self) -> Response {
        self.into_response()
    }
}

impl IntoResponse for MacroRedirect {
    fn into_response(self) -> Response {
        let location = match self.location {
            Ok(location) => location,
            Err(status) => return status.into_response(),
        };
        if !self.flashes.is_empty() && !rf_web::in_session_scope() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Redirect flash requires an HTTP session",
            )
                .into_response();
        }
        for (key, value) in self.flashes {
            Session::flash(key, value);
        }
        (self.status, [(header::LOCATION, location)]).into_response()
    }
}

pub fn back_redirect(fallback: &str) -> MacroRedirect {
    MacroRedirect::new(
        BACK_LOCATION
            .try_with(Clone::clone)
            .ok()
            .flatten()
            .or_else(|| {
                let stored = rf_global_helpers::navigation::previous("");
                (stored != "/")
                    .then(|| valid_location(&stored, false))
                    .flatten()
            })
            .or_else(|| valid_location(fallback, false)),
    )
}

pub fn literal_redirect(target: &str) -> MacroRedirect {
    MacroRedirect::new(valid_location(target, true))
}

pub fn local_redirect(target: impl AsRef<str>) -> MacroRedirect {
    MacroRedirect::new(valid_location(target.as_ref(), false))
}

pub fn named_redirect(name: &str, params: &[(&str, String)]) -> MacroRedirect {
    let params: HashMap<_, _> = params
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    match rf_global_helpers::navigation::route(name, &params) {
        Some(path) if !path.contains(['{', '}']) => local_redirect(path),
        Some(_) => MacroRedirect::new(None),
        None if rf_global_helpers::navigation::has_route(name) => MacroRedirect::new(None),
        None => MacroRedirect {
            location: Err(StatusCode::NOT_FOUND),
            ..MacroRedirect::new(None)
        },
    }
}
