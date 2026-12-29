use async_trait::async_trait;
use axum::{
    extract::{FromRequestParts, Query, State},
    http::{header, request::Parts, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use rf_mail::{Address, MailBuilder, Mailer};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use super::{handlers::VerifyEmailQuery, EmailVerification, VERIFY_PATH};
use crate::Claims;

const AUDIENCE: &str = "rustforge:account-email-verification";

/// An account's current address and revision, resolved from persistent storage.
pub struct EmailVerificationAccount {
    pub email: String,
    /// Increment this revision and clear verification atomically on every address
    /// change or explicit verification reset, even when the address stays the same.
    pub email_revision: i64,
}

/// The account and address revision that must still match when a link is used.
#[derive(Serialize, Deserialize)]
pub struct EmailVerificationAttempt {
    /// Stable account ID that is never reused for a different account.
    #[serde(rename = "sub")]
    pub account_id: i64,
    pub email: String,
    pub email_revision: i64,
    /// Link expiration as Unix seconds.
    #[serde(rename = "exp")]
    pub expires_at: usize,
}

impl EmailVerificationAttempt {
    /// Whether the link has reached its expiry.
    pub fn is_expired(&self) -> bool {
        self.expires_at as u64 <= jsonwebtoken::get_current_timestamp()
    }
}

/// Connect the verification router to the application's persisted accounts.
#[async_trait]
pub trait EmailVerificationStore: Send + Sync + 'static {
    /// Fetch the current address and revision of an eligible, unverified account.
    async fn pending_account(
        &self,
        account_id: i64,
    ) -> anyhow::Result<Option<EmailVerificationAccount>>;

    /// Atomically mark an eligible, unverified account verified if its ID, exact
    /// stored address, and revision match this unexpired attempt. Return true
    /// only for the first successful transition. Roll back changes on failure.
    async fn confirm(&self, attempt: &EmailVerificationAttempt) -> anyhow::Result<bool>;
}

/// Request extension set by trusted application authentication middleware.
/// RustForge's JWT middleware also supplies an identity through [`Claims`].
#[derive(Clone, Copy)]
pub struct EmailVerificationIdentity(pub i64);

impl<S: Send + Sync> FromRequestParts<S> for EmailVerificationIdentity {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .copied()
            .or_else(|| {
                parts
                    .extensions
                    .get::<Claims>()
                    .map(|claims| Self(i64::from(claims.user_id)))
            })
            .ok_or(StatusCode::UNAUTHORIZED)
    }
}

/// The application base URL must be absolute HTTPS and contain no credentials,
/// query, or fragment.
#[derive(Debug, thiserror::Error)]
#[error("email verification requires an absolute HTTPS base URL without credentials, query, or fragment")]
pub struct InvalidVerificationUrl;

#[derive(Clone)]
struct VerificationState {
    verification: Arc<EmailVerification>,
    store: Arc<dyn EmailVerificationStore>,
    mailer: Arc<dyn Mailer>,
    base_url: Uri,
    sender: Address,
}

/// Mount authenticated `POST /email/verify/send` and `GET /email/verify` routes.
///
/// The send route takes the account ID from the request's authenticated identity
/// and resolves the delivery address in the store. It returns an empty `202`
/// when mail is sent or the account has no pending verification. Apply the
/// application's request throttling to this route.
///
/// The emailed link confirms only for the same signed-in account and current
/// address revision. It returns `204` when verified and `400` for invalid,
/// expired, stale, or previously redeemed links. Both routes return `401`
/// without an authenticated identity and `503` on an internal failure.
/// Configure authentication middleware on the router to supply [`Claims`] or
/// [`EmailVerificationIdentity`]. Issue a new link after an address change or
/// after clearing verification.
pub fn persistent_email_verification_routes(
    verification: Arc<EmailVerification>,
    store: Arc<dyn EmailVerificationStore>,
    mailer: Arc<dyn Mailer>,
    base_url: &str,
    sender: Address,
) -> Result<Router, InvalidVerificationUrl> {
    verification_routes(verification, store, mailer, base_url, sender, false)
}

/// Mount scanner-safe verification. Opening the emailed URL shows a form for
/// the signed-in account. Submitting the form with POST changes the account.
pub fn persistent_email_confirmation_routes(
    verification: Arc<EmailVerification>,
    store: Arc<dyn EmailVerificationStore>,
    mailer: Arc<dyn Mailer>,
    base_url: &str,
    sender: Address,
) -> Result<Router, InvalidVerificationUrl> {
    verification_routes(verification, store, mailer, base_url, sender, true)
}

fn verification_routes(
    verification: Arc<EmailVerification>,
    store: Arc<dyn EmailVerificationStore>,
    mailer: Arc<dyn Mailer>,
    base_url: &str,
    sender: Address,
    confirmation_form: bool,
) -> Result<Router, InvalidVerificationUrl> {
    let url: Uri = base_url.parse().map_err(|_| InvalidVerificationUrl)?;
    if url.scheme_str() != Some("https")
        || url.host().is_none_or(str::is_empty)
        || url
            .authority()
            .is_none_or(|authority| authority.as_str().contains('@'))
        || url.query().is_some()
        || base_url.contains('#')
    {
        return Err(InvalidVerificationUrl);
    }
    let verify = if confirmation_form {
        get(show_confirmation).post(confirm_verification)
    } else {
        get(confirm_verification)
    };
    Ok(Router::new()
        .route("/email/verify/send", post(send_verification))
        .route(VERIFY_PATH, verify)
        .layer(axum::middleware::map_response(private_response))
        .with_state(VerificationState {
            verification,
            store,
            mailer,
            base_url: url,
            sender,
        }))
}

async fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn send_verification(
    EmailVerificationIdentity(account_id): EmailVerificationIdentity,
    State(state): State<VerificationState>,
) -> StatusCode {
    match send_to_pending_account(&state, account_id).await {
        Ok(()) => StatusCode::ACCEPTED,
        Err(_) => {
            tracing::error!("account email verification delivery failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

async fn send_to_pending_account(state: &VerificationState, account_id: i64) -> anyhow::Result<()> {
    let Some(account) = state.store.pending_account(account_id).await? else {
        return Ok(());
    };
    let attempt = EmailVerificationAttempt {
        account_id,
        email: account.email,
        email_revision: account.email_revision,
        expires_at: state.verification.expiration(jiff::Timestamp::now())?,
    };
    let token = state.verification.sign(&attempt, AUDIENCE)?;
    let url = format!(
        "{}{VERIFY_PATH}?token={token}",
        state.base_url.to_string().trim_end_matches('/'),
    );
    let mail = MailBuilder::new()
        .from(state.sender.clone())
        .to(Address::new(attempt.email))
        .subject("Verify Your Email Address")
        .text(format!(
            "Open this link to confirm your email address:\n{url}"
        ))
        .build()?;
    state.mailer.send(mail).await?;
    Ok(())
}

async fn show_confirmation(
    EmailVerificationIdentity(account_id): EmailVerificationIdentity,
    State(state): State<VerificationState>,
    Query(query): Query<VerifyEmailQuery>,
) -> Result<Response, StatusCode> {
    let attempt = valid_attempt(&state.verification, account_id, &query.token)?;
    state
        .store
        .pending_account(account_id)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .filter(|account| {
            account.email == attempt.email && account.email_revision == attempt.email_revision
        })
        .ok_or(StatusCode::BAD_REQUEST)?;
    // The HTML form submits to the current URL, including the signed query parameter.
    Ok(Html(r#"<!doctype html><title>Verify email</title><form method="post"><button>Verify email</button></form>"#).into_response())
}

fn valid_attempt(
    verification: &EmailVerification,
    account_id: i64,
    token: &str,
) -> Result<EmailVerificationAttempt, StatusCode> {
    if token.len() > 4096 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let attempt = verification
        .verify_signed(token, AUDIENCE, |attempt: &EmailVerificationAttempt| {
            attempt.expires_at
        })
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if attempt.account_id != account_id {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(attempt)
}

async fn confirm_verification(
    EmailVerificationIdentity(account_id): EmailVerificationIdentity,
    State(state): State<VerificationState>,
    Query(query): Query<VerifyEmailQuery>,
) -> StatusCode {
    let attempt = match valid_attempt(&state.verification, account_id, &query.token) {
        Ok(attempt) => attempt,
        Err(status) => return status,
    };
    match state.store.confirm(&attempt).await {
        Ok(true) => StatusCode::NO_CONTENT,
        Ok(false) => StatusCode::BAD_REQUEST,
        Err(_) => {
            tracing::error!("account email verification failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
