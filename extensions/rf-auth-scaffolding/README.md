# Browser authentication for Axum

`rf-auth-scaffolding` is a beta extension. It provides HTML forms, server-side
sessions and account management backed by SQLite or PostgreSQL. The separate
`rf-auth` crate provides the core guards and token APIs.

## Headless authentication and recent password confirmation

Mount `auth_api_routes(AuthRouteOptions::default())` instead of
`auth_routes()` when the application supplies its own UI. The same endpoints
accept JSON and URL-encoded form submissions. Login, logout and other
successful operations that normally redirect return 204 with their session
cookie headers in API mode. Provide the application's reset and verification
pages for the email links. The public application origin must still match the
request `Origin` on mutations.

For an enrolled account, a headless login without a factor returns
`{"two_factor":true}` and sets a five-minute challenge cookie. Submit
`code` or `recovery_code` to `POST /two-factor-challenge` with that cookie
and the same trusted Origin. The backend issues the authenticated session
after verification and consumes the challenge with session rotation. The
challenge can finish on a replica that uses the same authentication database.

`GET /user/sessions` lists the current account's sessions with opaque
management IDs and expiry times. `DELETE /user/sessions/{id}` revokes a
different session after checking `current_password` and, for enrolled
accounts, a fresh factor `code`. Use the sign-out endpoint to end the
current session.

A signed-in client can post its password to `/user/confirm-password` and
read `/user/confirmed-password-status`. Add
`RequireConfirmedPassword::with_state` to a sensitive route to require recent
confirmation on that exact session. Anonymous requests receive 401 and an
authenticated session that requires confirmation receives 423. Login rotation,
logout and credential revocation invalidate existing confirmations.
`AuthService::with_password_confirmation_lifetime` changes the default
three-hour window. Set `AuthService::with_argon2id` to configure password
hashing. A successful login upgrades eligible older Argon2 hashes within
the session issuance transaction.

## Mount the routes

Use one public HTTPS origin in `AuthConfig::app_url`. The routes are mounted at
the site root. A local HTTP origin is accepted for loopback development.
`AuthService::connect` opens the database and creates missing `rf_browser_*`
tables and indexes. The database user must be able to run the initialization
SQL. Use a file URL such as `sqlite://app.db?mode=rwc` for one local instance
or a PostgreSQL URL shared by the replicas.

```rust,no_run
use axum::{middleware::from_fn_with_state, routing::get, Extension, Router};
use rf_auth_scaffolding::{
    auth_routes, handlers::AuthState, AuthConfig, AuthService, AuthenticatedUser,
    NotificationSink, RequireAuth,
};
use std::sync::Arc;

async fn app(url: &str, mail: Arc<dyn NotificationSink>)
    -> Result<Router, rf_auth_scaffolding::auth::AuthError>
{
    let config = AuthConfig {
        app_url: "https://accounts.example.org".into(),
        require_email_verification: true,
        ..Default::default()
    };
    let service = AuthService::connect(config, url).await?.with_notifications(mail);
    let state = Arc::new(AuthState { service });
    let dashboard = Router::new()
        .route("/dashboard", get(|Extension(user): Extension<AuthenticatedUser>| async move {
            axum::Json(user)
        }))
        .route_layer(from_fn_with_state(state.clone(), RequireAuth::with_state));
    Ok(auth_routes().with_state(state).merge(dashboard))
}
```

The password-only constructor `AuthService::new` supports direct hashing and
in-memory model helpers. HTTP handlers require a connected service.
`RequireAuth::with_state` inserts an `AuthenticatedUser` extension after
checking the server-side session. `OptionalAuth::with_state` also permits
anonymous requests. Install the same origin and CSRF controls on any other
state-changing routes in the application.

## Client behavior

- Send URL-encoded forms and the exact public `Origin` for writes, including
  `DELETE`. Omitted, duplicate and cross-origin values are rejected. The
  routes ignore forwarded host headers. Request bodies are limited to 16 KiB.
- A successful `POST /login` redirects to the application's `/dashboard`.
  Registration uses `POST /register`. Use `POST /logout` to revoke the current
  session. Read the current public identity with `GET /auth/user`.
- By default sessions last two hours. The `remember=true` form option makes
  the cookie persistent for 30 days. HTTPS uses `__Host-rf_auth`, `Secure`,
  `Path=/`, `HttpOnly` and `SameSite=Lax`. Session identifiers rotate on login.
- Attach a `NotificationSink` before enabling email verification or resets.
  The `email` feature supplies `email::EmailService` for authenticated implicit
  TLS SMTP. A custom sink can enqueue delivery. Keep tokens out of logs,
  analytics and error reports, including proxy logs for verification URLs.
- `POST /password/forgot` and `POST /email/resend` accept an email address.
  Links open a confirmation form. A GET leaves the challenge active. The
  corresponding POST consumes it once. Password resets revoke sessions.
- The shared store allows five attempts in a 60-second window for each action
  and identity. Successful authentication clears its failed attempts.
  Keep an additional per-source limit at the ingress for distributed traffic
  and requests using many different addresses. The service runs at most four
  password tasks concurrently per instance.
- Call `AuthService::prune_expired().await` periodically. Reads reject expired
  sessions and challenges even before cleanup. Synchronize replica clocks.

## Require verification again

After authorizing an account-management action, call
`AuthService::mark_email_as_unverified(account_id).await?` on the connected
service. The method returns whether the account exists. It clears verification
and discards previous confirmation links and pending address changes for the
account. Use the existing resend flow to issue a new verification link.
Sessions remain assigned to the same account. With
`require_email_verification` enabled, the session cannot access protected
routes until the address is verified again.

## Delivering public reset and verification requests

With a configured sink, both public request endpoints return 202 once the
database has accepted the request. Unknown and already verified addresses
follow the same queue path. SMTP errors never change this response. A worker
checks the account and its generation before minting a link. Jobs contain a
bucket digest, the optional account reference and delivery metadata. They
never store the plaintext link. A newer request supersedes any waiting job
for the same address and purpose.

Each service tries up to four immediate deliveries concurrently. In production,
also schedule **`service.dispatch_pending_notifications(50).await`** every
few seconds on a worker with the same store, settings and sink. The worker
recovers backlog after saturation, restart or transport failure. Use
`.with_external_notice_worker()` on the HTTP service to do all such delivery
in workers. Set transport timeouts below the 60-second claim period.
Workers attempt a job at most five times before link expiry. A failed send
invalidates its own link. A crash after delivery can cause a second message
with a new link. Only the latest link works. Record worker errors, monitor
`failed_notification_count().await` and run `prune_expired()` periodically.
The initial registration message and an authenticated change of address go
directly through the configured sink.

## Profile changes

All four operations require a valid session, `current_password` and, for
enrolled users, a fresh authenticator or recovery `code`.

| HTTP operation | Additional form fields | Result |
| --- | --- | --- |
| `POST /user/profile-information` | `name`, `email` | 204 for a name change. A new address receives a confirmation link and returns 202. Verification switches the address and revokes existing sessions. Submitting the current address cancels a pending change. |
| `POST /user/password` | `password`, `password_confirmation` | Revokes sessions and reset links, then redirects to login. |
| `POST /user/logout-other-sessions` | None | Preserves the requesting session and revokes all others. |
| `DELETE /user` | None | Deletes the account and its browser credentials, then expires the cookie. |

## Authenticator enrollment

Enable the `two-factor` feature and set `config.enable_two_factor = true`.
Call `AuthService::connect_with_two_factor(config, database_url, keys)` with
a dedicated `KeyRing::new(active_key, &previous_keys)`. Use a generated
32-byte base64 key from a secret manager, shared across replicas. The
`rf_encryption::Encryptor::generate_key()` helper produces the supported
format. Enrollment requires HTTPS. Existing enrollments remain protected if
a replica lacks the feature or key.

1. With an authenticated session, submit `password` to
   `POST /user/two-factor-authentication`. Display the returned SVG or Base32
   secret privately. Pending enrollment expires in ten minutes.
2. Send the six-digit `code` to `POST /user/confirmed-two-factor-authentication`.
   Store the eight recovery codes shown once. Confirmation revokes prior sessions.
3. Include `code` with the email and password on subsequent logins. Codes
   have a 30-second time step and one interval of clock tolerance. The
   database arbitrates replay across replicas. Each recovery code works once.
4. Send a fresh `password` and `code` to `POST /user/two-factor-recovery-codes`
   to replace codes, or `DELETE /user/two-factor-authentication` to disable
   the factor. Either operation revokes the other credentials for that session.

The database holds encrypted authenticator secrets and digests of recovery
codes, session tokens and email challenges. Successful TOTP use re-encrypts
the secret with the active key. Retain previous keys until every enrollment
has been migrated, including dormant accounts. Losing a key can prevent login.
Applications supply their own enrollment UI and recovery support.

## Existing repositories

The separate `repositories` module expects an application-owned PostgreSQL
schema. It uses `users`, `sessions`, `password_resets` and `email_verifications`.
It does not populate the browser tables. A unique email constraint and unique
token columns holding at least 64 characters are required. Invalidate old
plaintext tokens during upgrade. Lookups by user, email or UUID now return
an empty token. Use `consume_reset` and `consume_verification` for single-use
redemption. The matching in-memory managers expose `consume`.

Run `cargo test --locked -p rf-auth-scaffolding` for local tests. With
`RF_BROWSER_AUTH_TEST_PG_URL` set to a fresh PostgreSQL fixture on
`127.0.0.1`, run `cargo test --locked -p rf-auth-scaffolding --lib -- --include-ignored`.
The tests use a local notification sink.


## TLS transport

The built-in email service uses implicit TLS 1.3 with pure ML-KEM768
on SMTP port 465. To use a different implicit-TLS port or a private CA,
configure `with_smtp_port` and `with_smtp_private_roots`.

For the independent relay check, configure a loopback
`RF_AUTH_TEST_SMTP_ADDR`, its PEM trust root in `RF_AUTH_TEST_SMTP_CA`,
and `RF_AUTH_TEST_SMTP_ACCEPTED=true` only for the pure ML-KEM relay.

```sh
cargo test --locked -p rf-auth-scaffolding --features email \
  --test pq_smtp -- --ignored
```
