//! Authenticator enrollment, proof and recovery for server-side sessions.
use super::profile::lock_account;
use super::{
    authenticated, confirm_password, AuthError, AuthForm, AuthResult, AuthService, AuthState,
};
use crate::browser::{deadline, digest, storage_error, Account};
use crate::two_factor::TwoFactorService;
use crate::KeyRing;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::{Any, Transaction};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) fn routes() -> Router<Arc<AuthState>> {
    Router::new()
        .route(
            "/user/two-factor-authentication",
            post(begin).delete(disable),
        )
        .route("/user/confirmed-two-factor-authentication", post(confirm))
        .route("/user/two-factor-recovery-codes", post(regenerate))
}

#[derive(Deserialize)]
struct Password {
    password: String,
}

#[derive(Deserialize)]
struct Proof {
    code: String,
}

#[derive(Deserialize)]
struct Credentials {
    password: String,
    code: String,
}

#[derive(Serialize)]
struct Setup {
    secret: String,
    svg: String,
}

#[derive(Serialize)]
struct Codes {
    recovery_codes: Vec<String>,
}

fn keys(service: &AuthService) -> AuthResult<&KeyRing> {
    service
        .factor_keys
        .as_deref()
        .ok_or(AuthError::InvalidConfiguration)
}

// Include the account and purpose inside the authenticated envelope.
fn seal(keys: &KeyRing, id: Uuid, secret: &str) -> AuthResult<String> {
    keys.encrypt(&format!("browser-totp:v1:{id}:{secret}"))
        .map_err(|_| AuthError::StoreUnavailable)
}

fn open(keys: &KeyRing, id: Uuid, sealed: &str) -> AuthResult<String> {
    let decrypted = keys
        .decrypt(sealed)
        .map_err(|_| AuthError::StoreUnavailable)?;
    decrypted
        .strip_prefix(&format!("browser-totp:v1:{id}:"))
        .map(str::to_owned)
        .ok_or(AuthError::StoreUnavailable)
}

fn verify(service: &AuthService, secret: &str, code: &str) -> AuthResult<i64> {
    TwoFactorService::new(service.config.app_name.clone())
        .matching_step(secret, code, OffsetDateTime::now_utc().unix_timestamp())
        .map_err(|_| AuthError::InvalidConfiguration)?
        .ok_or(AuthError::InvalidTwoFactorCode)
}

async fn begin(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Password>,
) -> AuthResult<Json<Setup>> {
    let service = &state.service;
    keys(service)?;
    let account = confirm_password(&state, &headers, form.password).await?;
    if !account.sealed_factor.is_empty() {
        return Err(AuthError::TwoFactorRequired);
    }
    let store = service.browser()?;
    store.charge("enroll", &account.user.email).await?;
    let authenticator = TwoFactorService::new(service.config.app_name.clone());
    let secret = authenticator.generate_secret();
    let svg = authenticator
        .generate_qr_code(&account.user.email, &secret)
        .map_err(|_| AuthError::InvalidConfiguration)?;
    let sealed = seal(keys(service)?, account.user.id, &secret)?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    let rows = sqlx::query(
        "INSERT INTO rf_browser_factor_requests (user_id, generation, sealed, expires_at)
         SELECT id, generation, $1, $2 FROM rf_browser_users WHERE id=$3 AND generation=$4
         AND NOT EXISTS (SELECT 1 FROM rf_browser_factors WHERE user_id=$3)
         ON CONFLICT(user_id) DO UPDATE SET generation=excluded.generation,
         sealed=excluded.sealed, expires_at=excluded.expires_at",
    )
    .bind(sealed)
    .bind(deadline(600)?)
    .bind(account.user.id.to_string())
    .bind(&account.generation)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?
    .rows_affected();
    if rows != 1 {
        return Err(AuthError::SessionExpired);
    }
    tx.commit().await.map_err(storage_error)?;
    Ok(Json(Setup { secret, svg }))
}

// Invalidate all outstanding password-only sessions in the same transaction
// as the factor change. Competing resets and factor changes cannot both win.
async fn revoke_sessions(tx: &mut Transaction<'_, Any>, account: &Account) -> AuthResult<()> {
    let id = account.user.id.to_string();
    let changed =
        sqlx::query("UPDATE rf_browser_users SET generation=$1 WHERE id=$2 AND generation=$3")
            .bind(Uuid::new_v4().to_string())
            .bind(&id)
            .bind(&account.generation)
            .execute(&mut **tx)
            .await
            .map_err(storage_error)?
            .rows_affected();
    if changed != 1 {
        return Err(AuthError::SessionExpired);
    }
    sqlx::query("DELETE FROM rf_browser_sessions WHERE user_id=$1")
        .bind(&id)
        .execute(&mut **tx)
        .await
        .map_err(storage_error)?;
    sqlx::query("DELETE FROM rf_browser_recovery WHERE user_id=$1")
        .bind(&id)
        .execute(&mut **tx)
        .await
        .map_err(storage_error)?;
    Ok(())
}

async fn issue_codes(
    service: &AuthService,
    tx: &mut Transaction<'_, Any>,
    id: Uuid,
) -> AuthResult<Codes> {
    let id = id.to_string();
    let mut recovery_codes = Vec::with_capacity(8);
    for _ in 0..8 {
        // Use the same high-entropy generator as password reset tokens.
        let code = service.generate_token();
        sqlx::query("INSERT INTO rf_browser_recovery (user_id,digest) VALUES ($1,$2)")
            .bind(&id)
            .bind(digest(&code))
            .execute(&mut **tx)
            .await
            .map_err(storage_error)?;
        recovery_codes.push(code);
    }
    Ok(Codes { recovery_codes })
}

async fn confirm(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Proof>,
) -> AuthResult<Json<Codes>> {
    let account = authenticated(&state, &headers).await?;
    let service = &state.service;
    let store = service.browser()?;
    store.charge("confirm-factor", &account.user.email).await?;
    let id = account.user.id.to_string();
    let sealed:String=sqlx::query_scalar(
        "SELECT sealed FROM rf_browser_factor_requests WHERE user_id=$1 AND generation=$2 AND expires_at > $3"
    ).bind(&id).bind(&account.generation).bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_optional(&store.pool).await.map_err(storage_error)?.ok_or(AuthError::InvalidToken)?;
    let secret = open(keys(service)?, account.user.id, &sealed)?;
    let step = verify(service, &secret, &form.code)?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    revoke_sessions(&mut tx, &account).await?;
    let removed=sqlx::query(
        "DELETE FROM rf_browser_factor_requests WHERE user_id=$1 AND generation=$2 AND sealed=$3 AND expires_at > $4"
    ).bind(&id).bind(&account.generation).bind(&sealed).bind(OffsetDateTime::now_utc().unix_timestamp())
        .execute(&mut *tx).await.map_err(storage_error)?.rows_affected();
    if removed != 1 {
        return Err(AuthError::InvalidToken);
    }
    sqlx::query("INSERT INTO rf_browser_factors (user_id,sealed,last_step) VALUES ($1,$2,$3)")
        .bind(&id)
        .bind(sealed)
        .bind(step)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    let codes = issue_codes(service, &mut tx, account.user.id).await?;
    tx.commit().await.map_err(storage_error)?;
    Ok(Json(codes))
}

/// Consume the matched time interval or one recovery code before granting a
/// session. Database predicates arbitrate concurrent requests across workers.
pub(super) async fn consume(
    service: &AuthService,
    account: &Account,
    code: &str,
) -> AuthResult<()> {
    let keys = keys(service)?;
    if code.is_empty() || account.sealed_factor.is_empty() {
        return Err(AuthError::TwoFactorRequired);
    }
    let store = service.browser()?;
    let id = account.user.id.to_string();
    store.charge("second-factor", &account.user.email).await?;
    let changed = if code.len() == 43 {
        sqlx::query(
            "DELETE FROM rf_browser_recovery WHERE user_id=$1 AND digest=$2
             AND EXISTS (SELECT 1 FROM rf_browser_users WHERE id=$1 AND generation=$3)",
        )
        .bind(&id)
        .bind(digest(code))
        .bind(&account.generation)
        .execute(&store.pool)
        .await
        .map_err(storage_error)?
        .rows_affected()
    } else {
        let secret = open(keys, account.user.id, &account.sealed_factor)?;
        let step = verify(service, &secret, code)?;
        let rewrapped = seal(keys, account.user.id, &secret)?;
        sqlx::query(
            "UPDATE rf_browser_factors SET last_step=$1,sealed=$2
            WHERE user_id=$3 AND sealed=$4 AND last_step < $1
            AND EXISTS (SELECT 1 FROM rf_browser_users WHERE id=$3 AND generation=$5)",
        )
        .bind(step)
        .bind(rewrapped)
        .bind(&id)
        .bind(&account.sealed_factor)
        .bind(&account.generation)
        .execute(&store.pool)
        .await
        .map_err(storage_error)?
        .rows_affected()
    };
    if changed != 1 {
        return Err(AuthError::InvalidTwoFactorCode);
    }
    store
        .clear_attempts("second-factor", &account.user.email)
        .await?;
    Ok(())
}

async fn regenerate(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Credentials>,
) -> AuthResult<Json<Codes>> {
    let account = confirm_password(&state, &headers, form.password).await?;
    let service = &state.service;
    consume(service, &account, &form.code).await?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    revoke_sessions(&mut tx, &account).await?;
    let codes = issue_codes(service, &mut tx, account.user.id).await?;
    tx.commit().await.map_err(storage_error)?;
    Ok(Json(codes))
}

async fn disable(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Credentials>,
) -> AuthResult<StatusCode> {
    let account = confirm_password(&state, &headers, form.password).await?;
    let service = &state.service;
    consume(service, &account, &form.code).await?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    revoke_sessions(&mut tx, &account).await?;
    let deleted = sqlx::query("DELETE FROM rf_browser_factors WHERE user_id=$1")
        .bind(account.user.id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?
        .rows_affected();
    if deleted != 1 {
        return Err(AuthError::InvalidTwoFactorCode);
    }
    tx.commit().await.map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}
