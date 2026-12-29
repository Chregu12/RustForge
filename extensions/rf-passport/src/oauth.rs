//! Axum endpoints for approved authorization, code exchange, refresh and revocation.

use crate::{
    client::ClientRepository, credential::credential_id, handlers::PassportState,
    token::TokenRepository, AuthorizationCodeGrant, AuthorizationCodeTokenRequest,
    AuthorizationRequest, ClientCredentialsGrant, ClientCredentialsRequest, PassportError,
    PassportResult, RefreshTokenGrant, RefreshTokenRequest, TokenResponse,
};
use axum::{
    extract::{rejection::FormRejection, DefaultBodyLimit, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Form, Json, Router,
};
use headers::{authorization::Basic, Authorization, HeaderMapExt};
use sea_orm::TransactionTrait;
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// An authorization request already approved by the authenticated resource owner.
///
/// Insert this extension only after validating the user's session, CSRF protection,
/// the requested client and scopes, and consent for this exact request. Construct it
/// from the approved values, never from an unauthenticated user identifier.
#[derive(Clone)]
pub struct ApprovedAuthorization {
    pub user_id: i64,
    pub request: AuthorizationRequest,
}

/// Mount the authorization handler on an application route with an approval layer.
///
/// This handler requires an application-supplied `ApprovedAuthorization`. It does
/// not infer identity or consent from cookies, request parameters, or bearer tokens.
pub async fn authorization_endpoint(
    State(state): State<PassportState>,
    approval: Option<Extension<ApprovedAuthorization>>,
) -> PassportResult<Response> {
    let Extension(ApprovedAuthorization { user_id, request }) = approval
        .ok_or_else(|| PassportError::AccessDenied("Authorization approval is required".into()))?;
    if user_id <= 0 || request.code_challenge_method.as_deref() != Some("S256") {
        return Err(PassportError::InvalidRequest(
            "S256 authorization approval is required".into(),
        ));
    }

    let redirect = request.redirect_uri.clone();
    let code = AuthorizationCodeGrant::new(&state.db, &state.config)
        .authorize(user_id, request)
        .await?;
    let separator = if redirect.contains('?') { '&' } else { '?' };
    let mut location = format!("{redirect}{separator}code={}", code.code);
    if let Some(state) = code.state {
        location.push_str("&state=");
        append_query_value(&mut location, &state);
    }
    let location =
        HeaderValue::from_str(&location).map_err(|_| PassportError::InvalidRedirectUri)?;

    Ok((
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            ),
        ],
    )
        .into_response())
}

/// Scope grants for explicitly authorized machine clients.
#[derive(Clone, Debug, Default)]
pub struct MachineClients(HashMap<i64, HashSet<String>>);

impl MachineClients {
    /// Permit this configured client to request the listed scopes.
    pub fn allow(
        mut self,
        client_id: i64,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.0
            .insert(client_id, scopes.into_iter().map(Into::into).collect());
        self
    }
}

/// Explicit client and scope allowlist for device authorization.
pub type DeviceClients = MachineClients;

impl MachineClients {
    pub(crate) fn scopes(&self, client_id: i64) -> Option<&HashSet<String>> {
        self.0.get(&client_id)
    }
}

/// Mount the OAuth form endpoints with device authorization and machine-client policies.
pub fn oauth_routes_with_device_clients(
    state: PassportState,
    config: crate::DeviceAuthorization,
    machine_clients: MachineClients,
) -> Router {
    let device = Router::new()
        .route("/oauth/device/code", post(crate::device::issue))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state.clone());
    oauth_routes_with_machine_clients(state, machine_clients)
        .merge(device)
        .layer(Extension(config))
}

/// Mount the OAuth form protocol endpoints for user grants.
pub fn oauth_routes(state: PassportState) -> Router {
    oauth_form_routes(state)
}

/// Mount the OAuth endpoints with an explicit client credentials allowlist.
pub fn oauth_routes_with_machine_clients(state: PassportState, clients: MachineClients) -> Router {
    oauth_form_routes(state).layer(Extension(Arc::new(clients)))
}

fn oauth_form_routes(state: PassportState) -> Router {
    Router::new()
        .route("/oauth/token", post(form_token_endpoint))
        .route("/oauth/revoke", post(form_revoke_endpoint))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: String,
    client_id: Option<i64>,
    client_secret: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    device_code: Option<String>,
    scope: Option<String>,
}

async fn form_token_endpoint(
    State(state): State<PassportState>,
    headers: HeaderMap,
    clients: Option<Extension<Arc<MachineClients>>>,
    device: Option<Extension<crate::DeviceAuthorization>>,
    form: Result<Form<TokenForm>, FormRejection>,
) -> PassportResult<impl IntoResponse> {
    let TokenForm {
        grant_type,
        client_id,
        client_secret,
        code,
        redirect_uri,
        code_verifier,
        refresh_token,
        device_code,
        scope,
    } = read_form(form)?;
    let (client_id, client_secret) = client_credentials(&headers, client_id, client_secret)?;
    let token: TokenResponse = match grant_type.as_str() {
        "authorization_code" => {
            AuthorizationCodeGrant::new(&state.db, &state.config)
                .exchange_token(AuthorizationCodeTokenRequest {
                    grant_type,
                    code: required(code, "code")?,
                    redirect_uri: required(redirect_uri, "redirect_uri")?,
                    client_id,
                    client_secret,
                    code_verifier,
                })
                .await?
        }
        "refresh_token" => {
            RefreshTokenGrant::new(&state.db, &state.config)
                .refresh(RefreshTokenRequest {
                    grant_type,
                    refresh_token: required(refresh_token, "refresh_token")?,
                    client_id,
                    client_secret,
                    scope,
                })
                .await?
        }
        "urn:ietf:params:oauth:grant-type:device_code" if device.is_some() => {
            let Extension(config) = device.expect("device endpoint enabled");
            crate::device::poll(
                &state,
                &config,
                client_id,
                client_secret.as_deref(),
                &required(device_code, "device_code")?,
            )
            .await?
        }
        "client_credentials"
            if state.config.enable_client_credentials_grant && clients.is_some() =>
        {
            let secret = client_secret
                .ok_or_else(|| PassportError::InvalidClient("Invalid client credentials".into()))?;
            let Extension(clients) = clients.expect("machine grants enabled");
            let allowed = clients.0.get(&client_id).ok_or_else(|| {
                PassportError::UnauthorizedClient("Client does not have a machine grant".into())
            })?;
            ClientCredentialsGrant::new(&state.db, &state.config)
                .issue_scoped_token(
                    ClientCredentialsRequest {
                        grant_type,
                        client_id,
                        client_secret: secret,
                        scope,
                    },
                    Some(allowed),
                )
                .await?
        }
        _ => {
            return Err(PassportError::UnsupportedGrantType(
                "Unsupported grant type".into(),
            ))
        }
    };

    Ok((no_store(), Json(token)))
}

#[derive(Deserialize)]
struct RevocationForm {
    token: String,
    client_id: Option<i64>,
    client_secret: Option<String>,
}

async fn form_revoke_endpoint(
    State(state): State<PassportState>,
    headers: HeaderMap,
    form: Result<Form<RevocationForm>, FormRejection>,
) -> PassportResult<impl IntoResponse> {
    let RevocationForm {
        token,
        client_id,
        client_secret,
    } = read_form(form)?;
    let (client_id, secret) = client_credentials(&headers, client_id, client_secret)?;
    let tx = state.db.begin().await?;
    ClientRepository::from_connection(&tx)
        .authenticate_locked(client_id, secret.as_deref())
        .await?;

    if let Some(id) = credential_id(&token) {
        let repo = TokenRepository::from_connection(&tx);
        let access_id = match repo.find_refresh_token(&id).await? {
            Some(refresh) => refresh.access_token_id,
            None => id,
        };
        if let Some(access) = repo.find_access_token(&access_id).await? {
            if access.client_id == client_id {
                repo.revoke_access_and_family(&access.id).await?;
            }
        }
    }
    tx.commit().await?;
    Ok((StatusCode::OK, no_store()))
}

pub(crate) fn read_form<T>(form: Result<Form<T>, FormRejection>) -> PassportResult<T> {
    form.map(|Form(form)| form)
        .map_err(|_| PassportError::InvalidRequest("Expected an OAuth form body".into()))
}

fn required<T>(value: Option<T>, name: &str) -> PassportResult<T> {
    value.ok_or_else(|| PassportError::MissingParameter(name.into()))
}

pub(crate) fn client_credentials(
    headers: &HeaderMap,
    client_id: Option<i64>,
    secret: Option<String>,
) -> PassportResult<(i64, Option<String>)> {
    if headers.contains_key(header::AUTHORIZATION) {
        if headers.get_all(header::AUTHORIZATION).iter().count() != 1
            || client_id.is_some()
            || secret.is_some()
        {
            return Err(PassportError::InvalidRequest(
                "Ambiguous client authentication".into(),
            ));
        }
        let Authorization(basic) = headers
            .typed_try_get::<Authorization<Basic>>()
            .ok()
            .flatten()
            .ok_or_else(|| PassportError::InvalidClient("Invalid client credentials".into()))?;
        let id = basic
            .username()
            .parse()
            .map_err(|_| PassportError::InvalidClient("Invalid client credentials".into()))?;
        return Ok((id, Some(basic.password().to_owned())));
    }

    Ok((required(client_id, "client_id")?, secret))
}

pub(crate) fn no_store() -> [(header::HeaderName, &'static str); 2] {
    [
        (header::CACHE_CONTROL, "no-store"),
        (header::PRAGMA, "no-cache"),
    ]
}

pub(crate) fn validate_redirect(value: &str) -> PassportResult<()> {
    let uri: Uri = value
        .parse()
        .map_err(|_| PassportError::InvalidRedirectUri)?;
    let allowed_scheme = match uri.scheme_str() {
        Some("https") => true,
        Some("http") => matches!(uri.host(), Some("127.0.0.1" | "[::1]")),
        _ => false,
    };
    if !allowed_scheme
        || uri
            .authority()
            .is_none_or(|authority| authority.as_str().contains('@'))
        || value.contains(['#', '\\'])
        || value.len() > 2048
    {
        return Err(PassportError::InvalidRedirectUri);
    }
    let Query(params) = Query::<Vec<(String, String)>>::try_from_uri(&uri)
        .map_err(|_| PassportError::InvalidRedirectUri)?;
    if params
        .iter()
        .any(|(key, _)| matches!(key.as_str(), "code" | "state" | "error"))
    {
        return Err(PassportError::InvalidRedirectUri);
    }
    Ok(())
}

fn append_query_value(target: &mut String, value: &str) {
    use std::fmt::Write;
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            target.push(char::from(byte));
        } else {
            let _ = write!(target, "%{byte:02X}");
        }
    }
}
