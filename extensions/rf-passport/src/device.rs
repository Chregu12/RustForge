use axum::{
    extract::State,
    http::{HeaderMap, Uri},
    Extension, Form, Json,
};
use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait, Value};
use serde::{Deserialize, Serialize};

use crate::{
    client::ClientRepository,
    credential::{credential_id, digest, expires_at},
    oauth::{client_credentials, no_store, DeviceClients},
    token::{OAuthAccessToken, TokenRepository},
    PassportError, PassportResult, PassportState, ScopeRepository, TokenResponse,
};

const LIFETIME: i64 = 600;
const INTERVAL: i32 = 5;

#[derive(Clone)]
pub struct DeviceAuthorization {
    verification_uri: String,
    clients: DeviceClients,
}

impl DeviceAuthorization {
    /// The host application serves consent at this preconfigured verification URL.
    pub fn new(verification_uri: &str, clients: DeviceClients) -> PassportResult<Self> {
        super::oauth::validate_redirect(verification_uri)?;
        let uri: Uri = verification_uri
            .parse()
            .map_err(|_| PassportError::InvalidRedirectUri)?;
        if uri.query().is_some() {
            return Err(PassportError::InvalidRedirectUri);
        }
        Ok(Self {
            verification_uri: verification_uri.into(),
            clients,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct DeviceForm {
    client_id: Option<i64>,
    client_secret: Option<String>,
    scope: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: i64,
    interval: i32,
}

pub(crate) async fn issue(
    State(state): State<PassportState>,
    Extension(config): Extension<DeviceAuthorization>,
    headers: HeaderMap,
    form: Result<Form<DeviceForm>, axum::extract::rejection::FormRejection>,
) -> PassportResult<impl axum::response::IntoResponse> {
    let DeviceForm {
        client_id,
        client_secret,
        scope,
    } = super::oauth::read_form(form)?;
    let (client_id, secret) = client_credentials(&headers, client_id, client_secret)?;
    let transaction = state.db.begin().await?;
    let client = ClientRepository::from_connection(&transaction)
        .authenticate_locked(client_id, secret.as_deref())
        .await?;
    let allowed = config.clients.scopes(client.id).ok_or_else(|| {
        PassportError::UnauthorizedClient("Client is not enabled for device grants".into())
    })?;
    let scopes: Vec<String> = scope
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(|| state.config.default_scopes.clone());
    if ScopeRepository::validate(&scopes).is_err()
        || scopes.iter().any(|scope| !allowed.contains(scope))
    {
        return Err(PassportError::InvalidScope(
            "Invalid device grant scopes".into(),
        ));
    }
    let scopes = serde_json::to_string(&scopes).map_err(|_| bad_grant())?;
    let device_code = OAuthAccessToken::generate_token_id();
    let raw_user = digest(&OAuthAccessToken::generate_token_id());
    let user_code = format!(
        "{}-{}-{}",
        &raw_user[..4],
        &raw_user[4..8],
        &raw_user[8..12]
    )
    .to_ascii_uppercase();
    transaction
        .execute_raw(stmt(
            "INSERT INTO oauth_device_authorizations
          (device_digest,user_digest,client_id,scopes,expires_at,next_poll_at,interval_seconds)
         VALUES ($1,$2,$3,$4::jsonb, clock_timestamp() + interval '600 seconds',
                 clock_timestamp() + interval '5 seconds', $5)",
            [
                digest(&device_code).into(),
                digest(&user_code).into(),
                client_id.into(),
                scopes.into(),
                INTERVAL.into(),
            ],
        ))
        .await?;
    transaction.commit().await?;
    Ok((
        no_store(),
        Json(DeviceCode {
            device_code,
            user_code,
            verification_uri: config.verification_uri,
            expires_in: LIFETIME,
            interval: INTERVAL,
        }),
    ))
}

/// The exact client and scopes shown to the consenting resource owner.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceConsent {
    pub client_id: i64,
    pub client_name: String,
    pub scopes: Vec<String>,
}

/// Retrieve an active device request for the application's protected consent UI.
/// Rate limit both inspection and approval at that UI.
pub async fn inspect_device_authorization(
    state: &PassportState,
    code: &str,
) -> PassportResult<DeviceConsent> {
    let row = state
        .db
        .query_one_raw(stmt(
            "SELECT d.client_id, c.name, d.scopes::text AS scopes
         FROM oauth_device_authorizations d JOIN oauth_clients c ON c.id=d.client_id
         WHERE d.user_digest=$1 AND NOT c.revoked AND d.user_id IS NULL AND NOT d.denied
               AND NOT d.consumed AND d.expires_at > clock_timestamp()",
            [user_digest(code)?.into()],
        ))
        .await?
        .ok_or_else(bad_grant)?;
    Ok(DeviceConsent {
        client_id: row.try_get("", "client_id")?,
        client_name: row.try_get("", "name")?,
        scopes: serde_json::from_str(&row.try_get::<String>("", "scopes")?)
            .map_err(|_| bad_grant())?,
    })
}

/// Record the authenticated user's decision. The application first verifies the
/// user's session, CSRF protection, and approval of the exact inspected request.
pub async fn decide_device_authorization(
    state: &PassportState,
    code: &str,
    consent: &DeviceConsent,
    user_id: i64,
    approve: bool,
) -> PassportResult<()> {
    if user_id <= 0 {
        return Err(bad_grant());
    }
    let scopes = serde_json::to_string(&consent.scopes).map_err(|_| bad_grant())?;
    let updated = state
        .db
        .execute_raw(stmt(
            "UPDATE oauth_device_authorizations SET user_id=$1, denied=$2
         WHERE user_digest=$3 AND client_id=$4 AND scopes=$5::jsonb
            AND user_id IS NULL AND NOT denied AND NOT consumed AND expires_at > clock_timestamp()",
            [
                Some(user_id).filter(|_| approve).into(),
                (!approve).into(),
                user_digest(code)?.into(),
                consent.client_id.into(),
                scopes.into(),
            ],
        ))
        .await?;
    if updated.rows_affected() != 1 {
        return Err(bad_grant());
    }
    Ok(())
}

/// Delete expired device requests after their expiry error retention window.
pub async fn prune_device_authorizations(state: &PassportState) -> PassportResult<u64> {
    Ok(state.db.execute_unprepared(
        "DELETE FROM oauth_device_authorizations WHERE expires_at < clock_timestamp() - interval '1 day'"
    ).await?.rows_affected())
}

pub(crate) async fn poll(
    state: &PassportState,
    config: &DeviceAuthorization,
    client_id: i64,
    secret: Option<&str>,
    code: &str,
) -> PassportResult<TokenResponse> {
    let code = credential_id(code).ok_or_else(bad_grant)?;
    let tx = state.db.begin().await?;
    ClientRepository::from_connection(&tx)
        .authenticate_locked(client_id, secret)
        .await?;
    if config.clients.scopes(client_id).is_none() {
        return Err(PassportError::UnauthorizedClient(
            "Client is not enabled for device grants".into(),
        ));
    }
    let row = tx
        .query_one_raw(stmt(
            "SELECT user_id, denied, consumed, scopes::text AS scopes,
            expires_at <= clock_timestamp() AS expired, next_poll_at > clock_timestamp() AS early
         FROM oauth_device_authorizations WHERE device_digest=$1 AND client_id=$2 FOR UPDATE",
            [code.clone().into(), client_id.into()],
        ))
        .await?
        .ok_or_else(bad_grant)?;
    if row.try_get::<bool>("", "consumed")? {
        return Err(bad_grant());
    }
    if row.try_get::<bool>("", "expired")? {
        return Err(PassportError::DeviceExpired);
    }
    if row.try_get::<bool>("", "denied")? {
        return Err(PassportError::DeviceDenied);
    }
    let early = row.try_get::<bool>("", "early")?;
    let user_id = row.try_get::<Option<i64>>("", "user_id")?;
    if early || user_id.is_none() {
        tx.execute_raw(stmt(
            "UPDATE oauth_device_authorizations SET
               interval_seconds=LEAST(interval_seconds+$2, 600),
               next_poll_at=clock_timestamp() + make_interval(secs => LEAST(interval_seconds+$2, 600)::double precision)
             WHERE device_digest=$1",
            [code.into(), if early { 5i32 } else { 0i32 }.into()],
        )).await?;
        tx.commit().await?;
        return Err(if early {
            PassportError::DeviceSlowDown
        } else {
            PassportError::DevicePending
        });
    }
    let scopes: Vec<String> =
        serde_json::from_str(&row.try_get::<String>("", "scopes")?).map_err(|_| bad_grant())?;
    if ScopeRepository::validate(&scopes).is_err()
        || config
            .clients
            .scopes(client_id)
            .is_none_or(|allowed| scopes.iter().any(|scope| !allowed.contains(scope)))
    {
        return Err(PassportError::InvalidScope(
            "Device grant scopes are unavailable".into(),
        ));
    }
    let claimed = tx
        .execute_raw(stmt(
            "UPDATE oauth_device_authorizations SET consumed=TRUE
          WHERE device_digest=$1 AND NOT consumed AND expires_at>clock_timestamp()",
            [code.into()],
        ))
        .await?;
    if claimed.rows_affected() != 1 {
        return Err(PassportError::DeviceExpired);
    }
    let repository = TokenRepository::from_connection(&tx);
    let access = repository
        .create_access_token(
            user_id,
            client_id,
            scopes,
            expires_at(state.config.access_token_lifetime)?,
            None,
        )
        .await?;
    let refresh = if state.config.enable_refresh_token_grant {
        Some(
            repository
                .create_refresh_token(
                    access.id.clone(),
                    expires_at(state.config.refresh_token_lifetime)?,
                )
                .await?
                .id,
        )
    } else {
        None
    };
    tx.commit().await?;
    Ok(TokenResponse {
        token_type: "Bearer".into(),
        expires_in: state.config.access_token_lifetime,
        scope: Some(access.get_scopes().join(" ")),
        access_token: access.id,
        refresh_token: refresh,
    })
}

fn stmt(sql: &str, values: impl IntoIterator<Item = Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn user_digest(code: &str) -> PassportResult<String> {
    let code = code.trim();
    if code.len() != 14
        || !code.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 9) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return Err(bad_grant());
    }
    Ok(digest(&code.to_ascii_uppercase()))
}

fn bad_grant() -> PassportError {
    PassportError::InvalidGrant("Invalid device request".into())
}
