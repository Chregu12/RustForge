//! HTML authentication routes. POST requests require an exact Origin matching
//! the application's public URL. No host or forwarding header is trusted.
use crate::auth::{normalize_email, AuthError, AuthResult, AuthService, RegisterData};
use crate::browser::{digest, storage_error, Account};
use crate::templates::*;
use crate::{AuthenticatedUser, Notice};
use axum::{
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize};
use std::sync::Arc;

#[cfg(feature = "two-factor")]
mod factor;
mod profile;

/// Authentication state, shared with authorization middleware.
pub struct AuthState {
    pub service: AuthService,
}

pub(super) struct AuthForm<T>(T);

impl<T, S> FromRequest<S> for AuthForm<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let json_content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
        if json_content_type {
            Json::<T>::from_request(request, state)
                .await
                .map(|Json(body)| Self(body))
                .map_err(IntoResponse::into_response)
        } else {
            Form::<T>::from_request(request, state)
                .await
                .map(|Form(body)| Self(body))
                .map_err(IntoResponse::into_response)
        }
    }
}

#[derive(Deserialize)]
pub struct LoginForm {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub remember: bool,
    /// Authenticator or recovery code for enrolled accounts.
    #[serde(default, alias = "two_factor_code", alias = "recovery_code")]
    pub code: String,
}

#[derive(Deserialize)]
pub struct RegisterForm {
    pub name: String,
    pub email: String,
    pub password: String,
    pub password_confirmation: String,
}

#[derive(Deserialize)]
pub struct ForgotPasswordForm {
    pub email: String,
}

#[derive(Deserialize)]
pub struct ResetPasswordForm {
    pub token: String,
    pub email: String,
    pub password: String,
    pub password_confirmation: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ResetLink {
    token: String,
    email: String,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AuthError::InvalidCredentials => (StatusCode::UNAUTHORIZED, "Invalid credentials"),
            AuthError::EmailAlreadyExists => (StatusCode::CONFLICT, "Email already exists"),
            AuthError::EmailNotVerified => (StatusCode::FORBIDDEN, "Email not verified"),
            AuthError::TwoFactorRequired => (StatusCode::FORBIDDEN, "Two-factor required"),
            AuthError::InvalidTwoFactorCode => (StatusCode::UNAUTHORIZED, "Invalid 2FA code"),
            AuthError::SessionNotFound | AuthError::SessionExpired => {
                (StatusCode::UNAUTHORIZED, "Sign in required")
            }
            AuthError::InvalidOrigin => (StatusCode::FORBIDDEN, "Invalid origin"),
            AuthError::InvalidForm => (StatusCode::UNPROCESSABLE_ENTITY, "Invalid account details"),
            AuthError::InvalidToken => (StatusCode::BAD_REQUEST, "Invalid or expired token"),
            AuthError::RateLimited => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "60")],
                    "Please retry later",
                )
                    .into_response()
            }
            AuthError::Busy => (StatusCode::TOO_MANY_REQUESTS, "Retry later"),
            AuthError::StoreUnavailable | AuthError::InvalidConfiguration => (
                StatusCode::SERVICE_UNAVAILABLE,
                "Authentication unavailable",
            ),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "Internal error"),
        };
        (status, message).into_response()
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

pub(crate) fn origin(value: &str) -> AuthResult<Origin> {
    let uri: Uri = value.parse().map_err(|_| AuthError::InvalidOrigin)?;
    let scheme = uri.scheme_str().ok_or(AuthError::InvalidOrigin)?;
    let authority = uri.authority().ok_or(AuthError::InvalidOrigin)?;
    let host = authority.host().to_ascii_lowercase();
    if host.is_empty()
        || value.contains('#')
        || authority.as_str().contains('@')
        || uri.query().is_some()
        || !matches!(uri.path(), "" | "/")
    {
        return Err(AuthError::InvalidOrigin);
    }
    let default_port = match scheme {
        "https" => 443,
        "http" if matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") => 80,
        _ => return Err(AuthError::InvalidOrigin),
    };
    let suffix = &authority.as_str()[host.len()..];
    let port = if suffix.is_empty() {
        default_port
    } else {
        authority
            .port_u16()
            .filter(|port| *port > 0)
            .ok_or(AuthError::InvalidOrigin)?
    };
    Ok(Origin {
        scheme: scheme.into(),
        host,
        port,
    })
}

fn guard(state: &AuthState, headers: &HeaderMap) -> AuthResult<()> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let supplied = origins
        .next()
        .and_then(|val| val.to_str().ok())
        .ok_or(AuthError::InvalidOrigin)?;
    if origins.next().is_some() || origin(supplied)? != origin(&state.service.config.app_url)? {
        return Err(AuthError::InvalidOrigin);
    }
    state.service.browser()?;
    Ok(())
}

fn cookie_name(state: &AuthState) -> AuthResult<&'static str> {
    Ok(
        if origin(&state.service.config.app_url)?.scheme == "https" {
            "__Host-rf_auth"
        } else {
            "rf_auth"
        },
    )
}

pub(crate) fn cookie<'a>(state: &AuthState, headers: &'a HeaderMap) -> AuthResult<Option<&'a str>> {
    named_cookie(headers, cookie_name(state)?)
}

fn named_cookie<'a>(headers: &'a HeaderMap, name: &str) -> AuthResult<Option<&'a str>> {
    let mut token = None;
    for header in headers.get_all(header::COOKIE) {
        for fragment in header
            .to_str()
            .map_err(|_| AuthError::SessionNotFound)?
            .split(';')
        {
            let Some((key, value)) = fragment.trim().split_once('=') else {
                continue;
            };
            if key == name {
                if token.is_some() || value.len() != 86 || !url_token(value) {
                    return Err(AuthError::SessionNotFound);
                }
                token = Some(value);
            }
        }
    }
    Ok(token)
}

fn challenge_cookie_name(state: &AuthState) -> AuthResult<&'static str> {
    Ok(
        if origin(&state.service.config.app_url)?.scheme == "https" {
            "__Host-rf_challenge"
        } else {
            "rf_challenge"
        },
    )
}

fn challenge_cookie_header(
    state: &AuthState,
    token: &str,
    max_age: i64,
) -> AuthResult<HeaderValue> {
    let name = challenge_cookie_name(state)?;
    let secure = if name.starts_with("__Host-") {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::from_str(&format!(
        "{name}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}"
    ))
    .map_err(|_| AuthError::InvalidConfiguration)
}

fn url_token(token: &str) -> bool {
    token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn redirect_with_cookie(
    state: &AuthState,
    path: &str,
    token: &str,
    ttl: Option<i64>,
) -> AuthResult<Response> {
    let name = cookie_name(state)?;
    let mut cookie = format!("{name}={token}; Path=/; HttpOnly; SameSite=Lax");
    if name.starts_with("__Host-") {
        cookie.push_str("; Secure");
    }
    if let Some(age) = ttl {
        cookie.push_str(&format!("; Max-Age={age}"));
    }
    let mut response = Redirect::to(path).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(|_| AuthError::InvalidConfiguration)?,
    );
    Ok(response)
}

async fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    // Keep token paths and query strings out of Referer while letting browsers
    // send a same-origin Origin header on native form submissions.
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
    ));
    response
}

/// Optional public routes. Email change confirmations remain available even
/// when registration does not require verified addresses.
#[derive(Debug, Clone, Copy)]
pub struct AuthRouteOptions {
    pub password_reset: bool,
    pub email_resend: bool,
}

impl Default for AuthRouteOptions {
    fn default() -> Self {
        Self {
            password_reset: true,
            email_resend: true,
        }
    }
}

/// Mount at the site root with an AuthService created by AuthService::connect.
/// In addition to these routes, install a distributed request limit at your ingress.
pub fn auth_routes() -> Router<Arc<AuthState>> {
    auth_routes_with_options(AuthRouteOptions::default())
}

/// Construct the router and the login page from the same set of options.
pub fn auth_routes_with_options(options: AuthRouteOptions) -> Router<Arc<AuthState>> {
    auth_router(options, true)
}

/// Build the authentication API without HTML pages, for an application-owned UI.
///
/// JSON and form bodies use the same validation. Successful mutations that
/// normally redirect return 204 here and preserve any Set-Cookie header.
pub fn auth_api_routes(options: AuthRouteOptions) -> Router<Arc<AuthState>> {
    auth_router(options, false).layer(axum::middleware::map_response(api_response))
}

fn auth_router(options: AuthRouteOptions, views: bool) -> Router<Arc<AuthState>> {
    let mut login_route = if views { post(login) } else { post(login_api) };
    let mut register_route = post(register);
    let mut verify_route = post(verify);
    if views {
        login_route = login_route.get(move || async move {
            Html(LoginTemplate {}.render_with_password_reset(options.password_reset))
        });
        register_route = register_route.get(|| async { Html(RegisterTemplate {}.render()) });
        verify_route = verify_route.get(confirmation);
    }
    let mut router = Router::new()
        .route("/login", login_route)
        .route("/register", register_route)
        .route("/logout", post(logout))
        .route("/two-factor-challenge", post(two_factor_challenge))
        .route("/auth/user", get(current))
        .route("/user/confirm-password", post(confirm_current_password))
        .route(
            "/user/confirmed-password-status",
            get(confirmed_password_status),
        )
        .merge(profile::routes())
        .route("/email/verify/{token}", verify_route);
    if options.password_reset {
        let mut forgot_route = post(forgot);
        let mut reset_route = post(reset);
        if views {
            forgot_route = forgot_route.get(|| async { Html(ForgotPasswordTemplate {}.render()) });
            reset_route = reset_route.get(show_reset);
        }
        router = router
            .route("/password/forgot", forgot_route)
            .route("/password/reset", reset_route);
    }
    if options.email_resend {
        router = router.route("/email/resend", post(resend));
    }
    #[cfg(feature = "two-factor")]
    let router = router.merge(factor::routes());
    router
        .layer(DefaultBodyLimit::max(16 * 1024))
        .layer(axum::middleware::map_response(private_response))
}

async fn api_response(mut response: Response) -> Response {
    if response.status() == StatusCode::SEE_OTHER {
        *response.status_mut() = StatusCode::NO_CONTENT;
        response.headers_mut().remove(header::LOCATION);
    }
    response
}

pub(crate) async fn principal(
    state: &AuthState,
    headers: &HeaderMap,
) -> AuthResult<Option<AuthenticatedUser>> {
    let Some(token) = cookie(state, headers)? else {
        return Ok(None);
    };
    let user = state.service.browser()?.resolve(token).await?;
    Ok(user.filter(|u| !state.service.config.require_email_verification || u.email_verified))
}

async fn require_factor(service: &AuthService, account: &Account, code: &str) -> AuthResult<()> {
    if account.sealed_factor.is_empty() {
        return Ok(());
    }
    #[cfg(feature = "two-factor")]
    {
        factor::consume(service, account, code).await
    }
    #[cfg(not(feature = "two-factor"))]
    {
        let _ = (service, code);
        Err(AuthError::TwoFactorRequired)
    }
}

async fn authenticated(state: &AuthState, headers: &HeaderMap) -> AuthResult<Account> {
    guard(state, headers)?;
    let user = principal(state, headers)
        .await?
        .ok_or(AuthError::SessionNotFound)?;
    state
        .service
        .browser()?
        .account(&user.email)
        .await?
        .filter(|account| account.user.id == user.id)
        .ok_or(AuthError::SessionNotFound)
}

async fn confirm_password(
    state: &AuthState,
    headers: &HeaderMap,
    password: String,
) -> AuthResult<Account> {
    let account = authenticated(state, headers).await?;
    let store = state.service.browser()?;
    store
        .charge("confirm-password", &account.user.email)
        .await?;
    let hash = account.password_hash.clone();
    if !state
        .service
        .password_task(move |s| s.verify_password(&password, &hash))
        .await?
    {
        return Err(AuthError::InvalidCredentials);
    }
    store
        .clear_attempts("confirm-password", &account.user.email)
        .await?;
    Ok(account)
}

#[derive(Deserialize)]
struct ConfirmPassword {
    password: String,
}

async fn confirm_current_password(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<ConfirmPassword>,
) -> AuthResult<StatusCode> {
    guard(&state, &headers)?;
    let account = confirm_password(&state, &headers, form.password).await?;
    let mut transaction = profile::lock_account(&state, &headers, &account).await?;
    let token = cookie(&state, &headers)?.ok_or(AuthError::SessionNotFound)?;
    sqlx::query(
        "INSERT INTO rf_browser_password_confirmations (digest, confirmed_at) VALUES ($1, $2)
         ON CONFLICT (digest) DO UPDATE SET confirmed_at=excluded.confirmed_at",
    )
    .bind(digest(token))
    .bind(time::OffsetDateTime::now_utc().unix_timestamp())
    .execute(&mut *transaction)
    .await
    .map_err(storage_error)?;
    transaction.commit().await.map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn confirmed_password_status(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
) -> AuthResult<Json<serde_json::Value>> {
    let user = principal(&state, &headers)
        .await?
        .ok_or(AuthError::SessionNotFound)?;
    let confirmed = password_is_confirmed(&state, &headers, &user).await?;
    Ok(Json(serde_json::json!({"confirmed": confirmed})))
}

pub(crate) async fn password_is_confirmed(
    state: &AuthState,
    headers: &HeaderMap,
    user: &AuthenticatedUser,
) -> AuthResult<bool> {
    let token = cookie(state, headers)?.ok_or(AuthError::SessionNotFound)?;
    state
        .service
        .browser()?
        .password_confirmation(token, user, state.service.confirmation_lifetime)
        .await
}

async fn current(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
) -> AuthResult<Json<AuthenticatedUser>> {
    principal(&state, &headers)
        .await?
        .map(Json)
        .ok_or(AuthError::SessionNotFound)
}

async fn login(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<LoginForm>,
) -> AuthResult<Response> {
    login_request(state, headers, form, false).await
}

async fn login_api(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<LoginForm>,
) -> AuthResult<Response> {
    login_request(state, headers, form, true).await
}

async fn login_request(
    state: Arc<AuthState>,
    headers: HeaderMap,
    form: LoginForm,
    staged: bool,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    let service = &state.service;
    let store = service.browser()?;
    let email = normalize_email(&form.email).map_err(|_| AuthError::InvalidCredentials)?;
    store.charge("login", &email).await?;
    let account = store.account(&email).await?;
    let hash = account.as_ref().map(|a| a.password_hash.clone());
    let (valid, rehash) = service
        .password_task(move |service| match hash {
            Some(hash) => {
                if !service.verify_password(&form.password, &hash)? {
                    return Ok((false, None));
                }
                let rehash = service
                    .needs_password_rehash(&hash)?
                    .then(|| service.hash_password(&form.password))
                    .transpose()?;
                Ok((true, rehash))
            }
            None => {
                // Also perform a password operation when there is no matching row.
                service.hash_password(&form.password)?;
                Ok((false, None))
            }
        })
        .await?;
    let account = account
        .filter(|_| valid)
        .ok_or(AuthError::InvalidCredentials)?;
    if service.config.require_email_verification && !account.user.email_verified {
        return Err(AuthError::EmailNotVerified);
    }
    if staged && !account.sealed_factor.is_empty() && form.code.is_empty() {
        #[cfg(feature = "two-factor")]
        if service.factor_keys.is_none() {
            return Err(AuthError::InvalidConfiguration);
        }
        #[cfg(not(feature = "two-factor"))]
        return Err(AuthError::TwoFactorRequired);
        #[cfg(feature = "two-factor")]
        {
            if let Some(previous) = named_cookie(&headers, challenge_cookie_name(&state)?)? {
                store.revoke_login_challenge(previous).await?;
            }
            let challenge = service.generate_session_token();
            store
                .issue_login_challenge(&account, &challenge, form.remember, rehash.as_deref())
                .await?;
            let cookie = challenge_cookie_header(&state, &challenge, 300)?;
            return Ok((
                [(header::SET_COOKIE, cookie)],
                Json(serde_json::json!({"two_factor": true})),
            )
                .into_response());
        }
    }
    require_factor(service, &account, &form.code).await?;
    complete_login(
        &state,
        &headers,
        &account,
        form.remember,
        rehash.as_deref(),
        None,
    )
    .await
}

async fn complete_login(
    state: &AuthState,
    headers: &HeaderMap,
    account: &Account,
    remember: bool,
    rehash: Option<&str>,
    challenge: Option<&str>,
) -> AuthResult<Response> {
    let service = &state.service;
    let store = service.browser()?;
    let ttl = if remember {
        service.config.remember_lifetime
    } else {
        service.config.session_lifetime
    };
    store.clear_attempts("login", &account.user.email).await?;
    let token = service.generate_session_token();
    store
        .rotate(
            account,
            cookie(state, headers)?,
            &token,
            ttl,
            rehash,
            challenge,
        )
        .await?;
    redirect_with_cookie(state, "/dashboard", &token, remember.then_some(ttl))
}

#[derive(Deserialize)]
struct ChallengeForm {
    #[serde(alias = "recovery_code", alias = "two_factor_code")]
    code: String,
}

async fn two_factor_challenge(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<ChallengeForm>,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    let challenge =
        named_cookie(&headers, challenge_cookie_name(&state)?)?.ok_or(AuthError::InvalidToken)?;
    let (account, remember, rehash) = state
        .service
        .browser()?
        .lookup_login_challenge(challenge)
        .await?;
    if account.sealed_factor.is_empty()
        || (state.service.config.require_email_verification && !account.user.email_verified)
    {
        return Err(AuthError::InvalidToken);
    }
    require_factor(&state.service, &account, &form.code).await?;
    let mut response = complete_login(
        &state,
        &headers,
        &account,
        remember,
        rehash.as_deref(),
        Some(challenge),
    )
    .await?;
    response
        .headers_mut()
        .append(header::SET_COOKIE, challenge_cookie_header(&state, "", 0)?);
    Ok(response)
}

async fn register(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<RegisterForm>,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    let service = &state.service;
    if service.config.require_email_verification && service.notifications.is_none() {
        return Err(AuthError::StoreUnavailable);
    }
    let data = RegisterData {
        name: form.name,
        email: form.email,
        password: form.password,
        password_confirmation: form.password_confirmation,
    };
    data.validate()?;
    service
        .browser()?
        .charge("register", &normalize_email(&data.email)?)
        .await?;
    let user = service
        .password_task(move |service| service.register(data))
        .await?;
    service
        .browser()?
        .create(user.name, &user.email, user.password_hash)
        .await?;
    if service.config.require_email_verification {
        service
            .issue_notice(&user.email, Notice::VerifyEmail)
            .await?;
        return Ok((
            StatusCode::ACCEPTED,
            "Check your email to verify your account.",
        )
            .into_response());
    }
    Ok(Redirect::to("/login").into_response())
}

async fn logout(State(state): State<Arc<AuthState>>, headers: HeaderMap) -> AuthResult<Response> {
    guard(&state, &headers)?;
    if let Some(token) = cookie(&state, &headers)? {
        state.service.browser()?.revoke(token).await?;
    }
    if let Some(challenge) = named_cookie(&headers, challenge_cookie_name(&state)?)? {
        state
            .service
            .browser()?
            .revoke_login_challenge(challenge)
            .await?;
    }
    redirect_with_cookie(&state, "/login", "", Some(0))
}

async fn request_notice(
    state: &AuthState,
    headers: &HeaderMap,
    email: &str,
    kind: Notice,
) -> AuthResult<StatusCode> {
    guard(state, headers)?;
    let email = normalize_email(email)?;
    let scope = match kind {
        Notice::ResetPassword => "forgot",
        Notice::VerifyEmail => "resend",
    };
    state.service.browser()?.charge(scope, &email).await?;
    state.service.queue_notice(&email, kind).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn forgot(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<ForgotPasswordForm>,
) -> AuthResult<StatusCode> {
    request_notice(&state, &headers, &form.email, Notice::ResetPassword).await
}

async fn resend(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<ForgotPasswordForm>,
) -> AuthResult<StatusCode> {
    request_notice(&state, &headers, &form.email, Notice::VerifyEmail).await
}

async fn show_reset(Query(link): Query<ResetLink>) -> Html<String> {
    Html(
        ResetPasswordTemplate {
            token: link.token,
            email: link.email,
        }
        .render(),
    )
}

async fn reset(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<ResetPasswordForm>,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    let email = normalize_email(&form.email)?;
    if form.token.len() != 43 || !url_token(&form.token) {
        return Err(AuthError::InvalidToken);
    }
    if form.password != form.password_confirmation || form.password.chars().count() < 8 {
        return Err(AuthError::InvalidForm);
    }
    state.service.browser()?.charge("reset", &email).await?;
    let hash = state
        .service
        .password_task(move |service| service.hash_password(&form.password))
        .await?;
    state
        .service
        .browser()?
        .reset(&email, &form.token, hash)
        .await?;
    redirect_with_cookie(&state, "/login", "", Some(0))
}

// Email link scanners may fetch GET URLs. Only a user-confirmed POST consumes the token.
async fn confirmation(Path(token): Path<String>) -> AuthResult<Html<String>> {
    if token.len() != 43 || !url_token(&token) {
        return Err(AuthError::InvalidToken);
    }
    Ok(Html(format!(
        r#"<!doctype html><title>Verify email</title><form method="post" action="/email/verify/{token}"><button>Verify email</button></form>"#
    )))
}

async fn verify(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> AuthResult<Redirect> {
    guard(&state, &headers)?;
    state.service.browser()?.verify(&token).await?;
    Ok(Redirect::to("/login"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AuthConfig;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn create_app() -> Router {
        let config = AuthConfig::default();
        let service = AuthService::new(config);
        let state = Arc::new(AuthState { service });

        auth_routes().with_state(state)
    }

    #[tokio::test]
    async fn test_show_login() {
        let app = create_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/login")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_show_register() {
        let app = create_app();

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/register")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }
}
