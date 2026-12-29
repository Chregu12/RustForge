//! Profile and credential changes require the active session, current password
//! and (for enrolled users) a fresh second factor.
use super::{
    confirm_password, cookie, guard, normalize_email, redirect_with_cookie, require_factor,
    Account, AuthError, AuthForm, AuthResult, AuthState,
};
use crate::browser::{deadline, digest, storage_error, BrowserStore, Notice};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::{Any, Transaction};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) fn routes() -> Router<Arc<AuthState>> {
    Router::new()
        .route("/user/profile-information", post(update))
        .route("/user/password", post(change_password))
        .route("/user/logout-other-sessions", post(logout_others))
        .route("/user/sessions", get(sessions))
        .route("/user/sessions/{id}", delete(revoke_session))
        .route("/user", delete(remove))
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    email: String,
    current_password: String,
    #[serde(default)]
    code: String,
}

#[derive(Deserialize)]
struct Password {
    current_password: String,
    password: String,
    password_confirmation: String,
    #[serde(default)]
    code: String,
}

#[derive(Deserialize)]
struct Credentials {
    current_password: String,
    #[serde(default)]
    code: String,
}

async fn authorize(
    state: &AuthState,
    headers: &HeaderMap,
    current_password: String,
    code: &str,
) -> AuthResult<Account> {
    let account = confirm_password(state, headers, current_password).await?;
    require_factor(&state.service, &account, code).await?;
    Ok(account)
}

/// Re-check the current session after the credential work and any wait for
/// a concurrent password change or sign-out. Lock the owner before its rows.
pub(super) async fn lock_account(
    state: &AuthState,
    headers: &HeaderMap,
    account: &Account,
) -> AuthResult<Transaction<'static, Any>> {
    let mut tx = state
        .service
        .browser()?
        .pool
        .begin()
        .await
        .map_err(storage_error)?;
    let id = account.user.id.to_string();
    let changed = sqlx::query(
        "UPDATE rf_browser_users SET generation=generation WHERE id=$1 AND generation=$2",
    )
    .bind(&id)
    .bind(&account.generation)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?
    .rows_affected();
    if changed != 1 {
        return Err(AuthError::SessionExpired);
    }
    let session = cookie(state, headers)?.ok_or(AuthError::SessionNotFound)?;
    let active = sqlx::query(
        "UPDATE rf_browser_sessions SET generation=generation
        WHERE user_id=$1 AND digest=$2 AND generation=$3 AND expires_at>$4",
    )
    .bind(&id)
    .bind(digest(session))
    .bind(&account.generation)
    .bind(OffsetDateTime::now_utc().unix_timestamp())
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?
    .rows_affected();
    if active != 1 {
        return Err(AuthError::SessionExpired);
    }
    Ok(tx)
}

async fn update(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Profile>,
) -> AuthResult<StatusCode> {
    guard(&state, &headers)?;
    let email = normalize_email(&form.email)?;
    let name = form.name.trim();
    if !crate::auth::valid_name(name) {
        return Err(AuthError::InvalidForm);
    }
    let account = authorize(&state, &headers, form.current_password, &form.code).await?;
    let service = &state.service;
    let store = service.browser()?;
    let id = account.user.id.to_string();
    let changed = account.user.email != email;
    if changed {
        if service.notifications.is_none() {
            return Err(AuthError::StoreUnavailable);
        }
        store.charge("email-change", &account.user.email).await?;
        if store.account(&email).await?.is_some() {
            return Err(AuthError::EmailAlreadyExists);
        }
    }
    let mut tx = lock_account(&state, &headers, &account).await?;
    sqlx::query("UPDATE rf_browser_users SET name=$1 WHERE id=$2")
        .bind(name)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    if !changed {
        // Submitting the current address cancels a pending change.
        sqlx::query("DELETE FROM rf_browser_email_changes WHERE user_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        tx.commit().await.map_err(storage_error)?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let sink = service
        .notifications
        .as_ref()
        .ok_or(AuthError::StoreUnavailable)?;
    let token = service.generate_token();
    let key = digest(&token);
    sqlx::query(
        "INSERT INTO rf_browser_email_changes (user_id, email, generation, digest, expires_at)
        VALUES ($1,$2,$3,$4,$5) ON CONFLICT(user_id) DO UPDATE SET email=excluded.email,
        generation=excluded.generation, digest=excluded.digest, expires_at=excluded.expires_at",
    )
    .bind(&id)
    .bind(&email)
    .bind(&account.generation)
    .bind(&key)
    .bind(deadline(service.config.email_verification_lifetime)?)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    if sink
        .send(Notice::VerifyEmail, &email, &token)
        .await
        .is_err()
    {
        sqlx::query("DELETE FROM rf_browser_email_changes WHERE digest=$1")
            .bind(key)
            .execute(&store.pool)
            .await
            .map_err(storage_error)?;
        return Err(AuthError::StoreUnavailable);
    }
    Ok(StatusCode::ACCEPTED)
}

async fn change_password(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Password>,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    if form.password != form.password_confirmation || form.password.chars().count() < 8 {
        return Err(AuthError::InvalidForm);
    }
    let account = authorize(&state, &headers, form.current_password, &form.code).await?;
    let hash = state
        .service
        .password_task(move |service| service.hash_password(&form.password))
        .await?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    let id = account.user.id.to_string();
    sqlx::query("UPDATE rf_browser_users SET password_hash=$1,generation=$2 WHERE id=$3")
        .bind(hash)
        .bind(Uuid::new_v4().to_string())
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    BrowserStore::revoke_credentials(&mut tx, &id).await?;
    tx.commit().await.map_err(storage_error)?;
    redirect_with_cookie(&state, "/login", "", Some(0))
}

#[derive(Serialize)]
struct SessionSummary {
    id: String,
    current: bool,
    expires_at: i64,
}

async fn sessions(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
) -> AuthResult<Json<Vec<SessionSummary>>> {
    let current = digest(cookie(&state, &headers)?.ok_or(AuthError::SessionNotFound)?);
    let user = super::principal(&state, &headers)
        .await?
        .ok_or(AuthError::SessionNotFound)?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT target.digest,target.expires_at FROM rf_browser_sessions target
         JOIN rf_browser_users u ON u.id=target.user_id AND u.generation=target.generation
         JOIN rf_browser_sessions current ON current.user_id=u.id AND current.generation=u.generation
         WHERE current.digest=$1 AND u.id=$2 AND current.expires_at>$3 AND target.expires_at>$3
         ORDER BY target.expires_at DESC, target.digest",
    ).bind(&current).bind(user.id.to_string()).bind(OffsetDateTime::now_utc().unix_timestamp())
      .fetch_all(&state.service.browser()?.pool).await.map_err(storage_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|(id, expires_at)| SessionSummary {
                current: id == current,
                id,
                expires_at,
            })
            .collect(),
    ))
}

async fn revoke_session(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    AuthForm(form): AuthForm<Credentials>,
) -> AuthResult<StatusCode> {
    guard(&state, &headers)?;
    let current = digest(cookie(&state, &headers)?.ok_or(AuthError::SessionNotFound)?);
    if id == current || id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AuthError::InvalidForm);
    }
    let account = authorize(&state, &headers, form.current_password, &form.code).await?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    sqlx::query("DELETE FROM rf_browser_sessions WHERE user_id=$1 AND digest=$2")
        .bind(account.user.id.to_string())
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn logout_others(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Credentials>,
) -> AuthResult<StatusCode> {
    guard(&state, &headers)?;
    let account = authorize(&state, &headers, form.current_password, &form.code).await?;
    let keep = digest(cookie(&state, &headers)?.ok_or(AuthError::SessionNotFound)?);
    let mut tx = lock_account(&state, &headers, &account).await?;
    let id = account.user.id.to_string();
    let generation = Uuid::new_v4().to_string();
    sqlx::query("UPDATE rf_browser_users SET generation=$1 WHERE id=$2")
        .bind(&generation)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    sqlx::query("UPDATE rf_browser_sessions SET generation=$1 WHERE user_id=$2 AND digest=$3")
        .bind(&generation)
        .bind(&id)
        .bind(&keep)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    sqlx::query("DELETE FROM rf_browser_sessions WHERE user_id=$1 AND digest<>$2")
        .bind(&id)
        .bind(&keep)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    tx.commit().await.map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove(
    State(state): State<Arc<AuthState>>,
    headers: HeaderMap,
    AuthForm(form): AuthForm<Credentials>,
) -> AuthResult<Response> {
    guard(&state, &headers)?;
    let account = authorize(&state, &headers, form.current_password, &form.code).await?;
    let mut tx = lock_account(&state, &headers, &account).await?;
    let id = account.user.id.to_string();
    // Keep deletion safe even if a SQLite connection disables foreign keys.
    BrowserStore::revoke_credentials(&mut tx, &id).await?;
    for command in [
        "DELETE FROM rf_browser_tokens WHERE user_id=$1",
        "DELETE FROM rf_browser_notice_jobs WHERE user_id=$1",
        "DELETE FROM rf_browser_factors WHERE user_id=$1",
        "DELETE FROM rf_browser_recovery WHERE user_id=$1",
        "DELETE FROM rf_browser_users WHERE id=$1",
    ] {
        sqlx::query(command)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
    }
    tx.commit().await.map_err(storage_error)?;
    let mut response = redirect_with_cookie(&state, "/login", "", Some(0))?;
    response.headers_mut().remove(header::LOCATION);
    *response.status_mut() = StatusCode::NO_CONTENT;
    Ok(response)
}
