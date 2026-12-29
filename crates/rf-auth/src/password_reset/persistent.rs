use async_trait::async_trait;
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header::CACHE_CONTROL, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use rand_core::{OsRng, RngCore};
use rf_mail::{Address, MailBuilder, Mailer};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, Semaphore},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::PasswordHasher;

const TOKEN_LIFETIME: Duration = Duration::from_secs(15 * 60);
const REQUEST_INTERVAL: Duration = Duration::from_secs(60);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// Account details needed to issue a token from the persistent user table.
pub struct ResetAccount {
    /// Stable account identifier that is never reused for a different account.
    pub id: i64,
    /// Address stored in the account record.
    pub email: String,
    /// Monotonic revision incremented whenever the account's credentials change.
    pub credential_version: i64,
}

/// Digest of an opaque password reset token. Persist these bytes instead of the link.
pub struct ResetTokenDigest([u8; 32]);

impl ResetTokenDigest {
    /// Bytes to store in a fixed-size binary column or the equivalent.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }
}

/// Persistent account lookup and one-time token redemption.
#[async_trait]
pub trait PasswordResetStore: Send + Sync + 'static {
    /// Resolve the account from the supplied address. Persist a replacement digest
    /// before returning the account's delivery address, with at most one current
    /// token per account. Return `None` for unknown, ineligible or throttled accounts.
    async fn issue(
        &self,
        email: &str,
        digest: &ResetTokenDigest,
        lifetime: Duration,
        minimum_interval: Duration,
    ) -> anyhow::Result<Option<String>>;

    /// Check whether the digest is current and unexpired before password hashing.
    async fn is_active(&self, digest: &ResetTokenDigest) -> anyhow::Result<bool>;

    /// Atomically recheck expiry and account eligibility, update the account's
    /// password hash and invalidate the digest. Return `false` if redemption could
    /// not occur. Errors must roll back both token and account state.
    async fn redeem(&self, digest: &ResetTokenDigest, password_hash: &str) -> anyhow::Result<bool>;
}

/// Reset form URL must be a configured absolute HTTPS URL without credentials,
/// query parameters or a fragment.
#[derive(Debug, thiserror::Error)]
#[error(
    "password reset requires an absolute HTTPS form URL without credentials, query, or fragment"
)]
pub struct InvalidResetUrl;

#[derive(Clone)]
struct ResetState {
    requests: mpsc::Sender<String>,
    store: Arc<dyn PasswordResetStore>,
    hashing: Arc<Semaphore>,
    policy: ResetPolicy,
}

/// Timing and password rules for a persistent reset broker.
#[derive(Clone)]
pub struct ResetPolicy {
    lifetime: Duration,
    request_interval: Duration,
    hasher: PasswordHasher,
    require_confirmation: bool,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "reset durations must be positive whole seconds with cooldown at most lifetime and lifetime at most 365 days"
)]
pub struct InvalidResetPolicy;

impl ResetPolicy {
    /// Use the application's password hasher and set token lifetime and resend cooldown.
    pub fn new(
        lifetime: Duration,
        request_interval: Duration,
        hasher: PasswordHasher,
    ) -> Result<Self, InvalidResetPolicy> {
        let max = Duration::from_secs(365 * 24 * 60 * 60);
        if request_interval.as_secs() == 0
            || lifetime > max
            || request_interval > lifetime
            || lifetime.subsec_nanos() != 0
            || request_interval.subsec_nanos() != 0
        {
            return Err(InvalidResetPolicy);
        }
        Ok(Self {
            lifetime,
            request_interval,
            hasher,
            require_confirmation: false,
        })
    }

    /// Require clients to repeat the new password in `new_password_confirmation`.
    pub fn require_confirmation(mut self) -> Self {
        self.require_confirmation = true;
        self
    }
}

impl Default for ResetPolicy {
    fn default() -> Self {
        Self {
            lifetime: TOKEN_LIFETIME,
            request_interval: REQUEST_INTERVAL,
            hasher: PasswordHasher::argon2().expect("default Argon2id configuration"),
            require_confirmation: false,
        }
    }
}

/// Build `POST /password/reset/request` and `POST /password/reset` routes.
///
/// The request body accepts an email address. The route returns the same empty
/// `202 Accepted` for a known, unknown or throttled account. The delivery task
/// resolves the account and sends the link outside the HTTP response path.
/// The reset body accepts `token` and `new_password`. A successful redemption
/// returns `204 No Content`. The default settings allow one email per minute
/// per account, with a 15-minute link lifetime and Argon2 password hashing.
///
/// Call this function inside the application's Tokio runtime. On graceful
/// shutdown, stop serving the router, drop its clones, and await the returned
/// task to drain accepted requests. The delivery buffer is bounded and kept
/// in process memory. An unclean shutdown can interrupt delivery, in which
/// case the user can submit a new request after the per-account cooldown.
/// Delivery failures are logged without recipient addresses or links. A full
/// buffer returns `503`, so clients can retry.
///
/// The configured URL serves the reset form and should use
/// `Referrer-Policy: no-referrer`. Apply request rate limits at the app or proxy
/// and follow the app's session revocation policy on successful password change.
pub fn persistent_password_reset_routes(
    store: Arc<dyn PasswordResetStore>,
    mailer: Arc<dyn Mailer>,
    reset_form_url: &str,
    sender: Address,
) -> Result<(Router, JoinHandle<()>), InvalidResetUrl> {
    persistent_password_reset_routes_with_policy(
        store,
        mailer,
        reset_form_url,
        sender,
        ResetPolicy::default(),
    )
}

/// Mount the persistent reset routes with application timing and hashing settings.
pub fn persistent_password_reset_routes_with_policy(
    store: Arc<dyn PasswordResetStore>,
    mailer: Arc<dyn Mailer>,
    reset_form_url: &str,
    sender: Address,
    policy: ResetPolicy,
) -> Result<(Router, JoinHandle<()>), InvalidResetUrl> {
    let url = reset_form_url.parse::<Uri>().map_err(|_| InvalidResetUrl)?;
    if url.scheme_str() != Some("https")
        || url.host().is_none_or(str::is_empty)
        || url
            .authority()
            .is_none_or(|authority| authority.as_str().contains('@'))
        || url.query().is_some()
        || reset_form_url.contains('#')
    {
        return Err(InvalidResetUrl);
    }

    let (requests, mut pending) = mpsc::channel::<String>(64);
    let delivery_store = Arc::clone(&store);
    let timing = (policy.lifetime, policy.request_interval);
    let delivery = tokio::spawn(async move {
        while let Some(email) = pending.recv().await {
            match tokio::time::timeout(
                DELIVERY_TIMEOUT,
                deliver_reset(&*delivery_store, &*mailer, &url, &sender, &email, timing),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(stage)) => tracing::error!(?stage, "password reset delivery failed"),
                Err(_) => tracing::error!("password reset delivery timed out"),
            }
        }
    });

    let router = Router::new()
        .route("/password/reset/request", post(request_reset))
        .route("/password/reset", post(reset_password))
        .layer(DefaultBodyLimit::max(4096))
        .layer(axum::middleware::map_response(no_store))
        .with_state(ResetState {
            requests,
            store,
            hashing: Arc::new(Semaphore::new(4)),
            policy,
        });
    Ok((router, delivery))
}

async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct ResetRequest {
    email: String,
}

async fn request_reset(
    State(state): State<ResetState>,
    Json(request): Json<ResetRequest>,
) -> StatusCode {
    let email = request.email.trim();
    if email.is_empty() || email.len() > 254 || email.chars().any(char::is_control) {
        return StatusCode::BAD_REQUEST;
    }
    match state.requests.try_send(email.to_owned()) {
        Ok(()) => StatusCode::ACCEPTED,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[derive(Debug)]
enum DeliveryStage {
    Entropy,
    Store,
    Message,
    Transport,
}

async fn deliver_reset(
    store: &dyn PasswordResetStore,
    mailer: &dyn Mailer,
    url: &Uri,
    sender: &Address,
    email: &str,
    (lifetime, minimum_interval): (Duration, Duration),
) -> Result<(), DeliveryStage> {
    let mut prefix = [0; 16];
    let mut suffix = [0; 16];
    OsRng
        .try_fill_bytes(&mut prefix)
        .map_err(|_| DeliveryStage::Entropy)?;
    OsRng
        .try_fill_bytes(&mut suffix)
        .map_err(|_| DeliveryStage::Entropy)?;
    let token = format!(
        "{}{}",
        Uuid::from_bytes(prefix).simple(),
        Uuid::from_bytes(suffix).simple()
    );
    let digest = ResetTokenDigest::of(&token);
    let recipient = store
        .issue(email, &digest, lifetime, minimum_interval)
        .await
        .map_err(|_| DeliveryStage::Store)?;
    if let Some(recipient) = recipient {
        let mail = MailBuilder::new()
            .from(sender.clone())
            .to(Address::new(recipient))
            .subject("Reset Your Password")
            .text(format!(
                "Open this link to reset your password:\n{url}?token={token}\n\nIf you did not request a reset, ignore this email."
            ))
            .build()
            .map_err(|_| DeliveryStage::Message)?;
        mailer
            .send(mail)
            .await
            .map_err(|_| DeliveryStage::Transport)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct ResetSubmission {
    token: String,
    new_password: String,
    new_password_confirmation: Option<String>,
}

async fn reset_password(
    State(state): State<ResetState>,
    Json(body): Json<ResetSubmission>,
) -> impl IntoResponse {
    if body.token.len() != 64 || !body.token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, "Invalid or expired reset link");
    }
    if !(15..=128).contains(&body.new_password.chars().count()) {
        return (
            StatusCode::BAD_REQUEST,
            "Password must contain 15 to 128 characters",
        );
    }

    if !state
        .policy
        .hasher
        .accepts_password_length(&body.new_password)
    {
        return (
            StatusCode::BAD_REQUEST,
            "Password exceeds the configured hash length limit",
        );
    }
    if state.policy.require_confirmation
        && body.new_password_confirmation.as_deref() != Some(&body.new_password)
    {
        return (StatusCode::BAD_REQUEST, "Password confirmation must match");
    }

    let digest = ResetTokenDigest::of(&body.token);
    match state.store.is_active(&digest).await {
        Ok(true) => {}
        Ok(false) => return (StatusCode::BAD_REQUEST, "Invalid or expired reset link"),
        Err(_) => return reset_unavailable(),
    }
    let Ok(permit) = state.hashing.try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Password reset is busy");
    };
    let hasher = state.policy.hasher;
    let hash = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hasher.hash(&body.new_password)
    })
    .await;
    let Ok(Ok(hash)) = hash else {
        return reset_unavailable();
    };

    match state.store.redeem(&digest, &hash).await {
        Ok(true) => (StatusCode::NO_CONTENT, ""),
        Ok(false) => (StatusCode::BAD_REQUEST, "Invalid or expired reset link"),
        Err(_) => reset_unavailable(),
    }
}

fn reset_unavailable() -> (StatusCode, &'static str) {
    tracing::error!("password reset redemption failed");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Password reset is unavailable",
    )
}
