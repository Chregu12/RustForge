use crate::SanctumConfig;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    middleware::{from_fn_with_state, Next},
    response::{IntoResponse, Response},
    Extension, Router,
};
use axum_extra::extract::cookie::{Cookie, SameSite};
use rf_web::{
    csrf::{CsrfConfig, CsrfMiddleware},
    in_session_scope, session_scope_with, SessionFacade, SessionMiddleware,
};
use std::sync::Arc;

const PRINCIPAL_KEY: &str = "rf.sanctum.authenticated_account";
const CSRF_HEADER: &str = "x-xsrf-token";

tokio::task_local! {
    static SPA_SESSION_SCOPE: ();
}

#[derive(Clone, Copy)]
pub(crate) struct VerifiedSessionIdentity(i64);

impl VerifiedSessionIdentity {
    pub(crate) fn account_id(self) -> i64 {
        self.0
    }
}

/// The origin must be an absolute HTTPS origin without credentials, path,
/// query, or fragment.
#[derive(Debug, thiserror::Error)]
#[error("Sanctum SPA requires an HTTPS origin without credentials, path, query, or fragment")]
pub struct InvalidSpaOrigin;

/// Authentication was invoked outside a configured HTTP session scope.
#[derive(Debug, thiserror::Error)]
#[error("Sanctum SPA session middleware is missing")]
pub struct SpaSessionUnavailable;

impl IntoResponse for SpaSessionUnavailable {
    fn into_response(self) -> Response {
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    }
}

/// Browser authentication over rf-web's server-side session and CSRF store.
///
/// Configure the public HTTPS origin even when a TLS terminator forwards
/// requests over internal HTTP. For the session cookie use Secure, HttpOnly,
/// and a host-only scope such as `__Host-rf_session` with SameSite=Lax.
#[derive(Clone)]
pub struct SpaSession {
    origins: Arc<Vec<HeaderValue>>,
    csrf: CsrfMiddleware,
}

impl SpaSession {
    /// Configure the application's public HTTPS origin.
    pub fn new(origin: &str) -> Result<Self, InvalidSpaOrigin> {
        Ok(Self {
            origins: Arc::new(vec![https_origin(origin)?]),
            csrf: CsrfMiddleware::with_config(CsrfConfig::new().header_name(CSRF_HEADER))
                .bind_to_session(),
        })
    }

    /// Allow an additional, explicit same-site HTTPS origin.
    pub fn allow_origin(mut self, origin: &str) -> Result<Self, InvalidSpaOrigin> {
        Arc::make_mut(&mut self.origins).push(https_origin(origin)?);
        Ok(self)
    }

    /// Protect routes whose handlers or auth middleware extract a
    /// [`crate::SanctumGuard`]. Requests with Authorization use token
    /// authentication and skip browser sessions and CSRF.
    pub fn protect<S>(&self, router: Router<S>, sessions: SessionMiddleware) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.apply(router, sessions, true)
    }

    /// Protect browser-only routes such as login, logout, and CSRF bootstrap.
    /// These routes always use origin and session CSRF protection. They reject
    /// requests carrying Authorization.
    pub fn browser_routes<S>(&self, router: Router<S>, sessions: SessionMiddleware) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        self.apply(router, sessions, false)
    }

    fn apply<S>(
        &self,
        router: Router<S>,
        sessions: SessionMiddleware,
        allow_bearer: bool,
    ) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        router
            .route_layer(from_fn_with_state(self.clone(), validate_browser_session))
            .route_layer(from_fn_with_state(
                (self.clone(), sessions, allow_bearer),
                load_session,
            ))
    }

    /// Start a session after the application's login handler verifies the
    /// account's credentials. Discard pre-login state and rotate the session ID.
    pub fn login(account_id: i64) -> Result<(), SpaSessionUnavailable> {
        if SPA_SESSION_SCOPE.try_with(|_| ()).is_err() {
            return Err(SpaSessionUnavailable);
        }
        SessionFacade::invalidate();
        SessionFacade::put(PRINCIPAL_KEY, account_id.into());
        Ok(())
    }

    /// Invalidate the current auth session and rotate the session ID.
    pub fn logout() -> Result<(), SpaSessionUnavailable> {
        if SPA_SESSION_SCOPE.try_with(|_| ()).is_err() {
            return Err(SpaSessionUnavailable);
        }
        SessionFacade::invalidate();
        Ok(())
    }
}

fn https_origin(origin: &str) -> Result<HeaderValue, InvalidSpaOrigin> {
    let uri: Uri = origin.parse().map_err(|_| InvalidSpaOrigin)?;
    let authority = uri.authority().ok_or(InvalidSpaOrigin)?;
    if uri.scheme_str() != Some("https")
        || authority.host().is_empty()
        || authority.as_str().contains('@')
        || uri.path() != "/"
        || uri.query().is_some()
        || origin.contains('#')
    {
        return Err(InvalidSpaOrigin);
    }
    HeaderValue::from_str(&format!("https://{authority}")).map_err(|_| InvalidSpaOrigin)
}

fn trusted_origin(headers: &HeaderMap, origins: &[HeaderValue]) -> bool {
    let mut fetch_sites = headers.get_all("sec-fetch-site").iter();
    let fetch_site = fetch_sites.next().map(HeaderValue::as_bytes);
    if fetch_sites.next().is_some()
        || !matches!(fetch_site, None | Some(b"same-origin" | b"same-site"))
    {
        return false;
    }

    let mut request_origins = headers.get_all(header::ORIGIN).iter();
    let request_origin = request_origins.next();
    if request_origins.next().is_some() {
        return false;
    }
    match request_origin {
        Some(origin) => origins.contains(origin),
        None => fetch_site == Some(b"same-origin"),
    }
}

async fn load_session(
    State((spa, sessions, allow_bearer)): State<(SpaSession, SessionMiddleware, bool)>,
    request: Request,
    next: Next,
) -> Response {
    if request.headers().contains_key(header::AUTHORIZATION) {
        if allow_bearer {
            return next.run(request).await;
        }
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if !trusted_origin(request.headers(), &spa.origins) {
        return StatusCode::FORBIDDEN.into_response();
    }
    session_scope_with(State(sessions), request, next).await
}

async fn validate_browser_session(
    State(spa): State<SpaSession>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.headers().contains_key(header::AUTHORIZATION) {
        return next.run(request).await;
    }
    if !in_session_scope() {
        return SpaSessionUnavailable.into_response();
    }
    if let Some(id) = SessionFacade::get(PRINCIPAL_KEY).and_then(|id| id.as_i64()) {
        request.extensions_mut().insert(VerifiedSessionIdentity(id));
    }
    request.extensions_mut().insert(spa.clone());
    let mut response = SPA_SESSION_SCOPE
        .scope((), spa.csrf.handle(request, next))
        .await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Mount at `GET /sanctum/csrf-cookie` inside [`SpaSession::browser_routes`].
/// Bootstrap before login and again after the login handler rotates the
/// session. Read the configured CSRF cookie or the `X-XSRF-TOKEN` response
/// header, and send its value in the `X-XSRF-TOKEN` header on unsafe requests.
pub async fn session_csrf_cookie(
    Extension(spa): Extension<SpaSession>,
    config: Option<Extension<SanctumConfig>>,
) -> Response {
    if SPA_SESSION_SCOPE.try_with(|_| ()).is_err() {
        return SpaSessionUnavailable.into_response();
    }
    let Some(token) = spa.csrf.session_token() else {
        return SpaSessionUnavailable.into_response();
    };
    let cookie_name = config
        .as_ref()
        .map_or("XSRF-TOKEN", |config| config.csrf_cookie.as_str());
    if header::HeaderName::from_bytes(cookie_name.as_bytes()).is_err()
        || cookie_name.starts_with(':')
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let cookie = Cookie::build((cookie_name, token.token()))
        .path("/")
        .same_site(SameSite::Lax)
        .secure(true)
        .to_string();
    let (Ok(mut cookie), Ok(mut value)) = (
        HeaderValue::from_str(&cookie),
        HeaderValue::from_str(token.token()),
    ) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    cookie.set_sensitive(true);
    value.set_sensitive(true);
    (
        StatusCode::NO_CONTENT,
        [
            (header::SET_COOKIE, cookie),
            (header::HeaderName::from_static(CSRF_HEADER), value),
        ],
    )
        .into_response()
}
