# rf-socialite

RustForge OAuth 2.0 browser sign-in and explicit account linking. The built-in
configuration includes GitHub, Google, Facebook, Twitter/X, GitLab,
Bitbucket Cloud, LinkedIn OpenID and Sign in with Slack. The Generic driver
supports other trusted OAuth endpoints. LinkedIn and Slack resolve the
identity through the authenticated UserInfo endpoint.

## Browser flow

Create one application-scoped `SocialiteManager` from `SocialiteConfig` or
`SocialiteManager::from_env()`. Environment variables such as
`GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, and `GITHUB_REDIRECT_URI` configure
the corresponding driver. Provider URLs and callback URLs use HTTPS or
loopback HTTP for local development.

```rust
use rf_socialite::{routes, SocialiteManager, User};

fn start(
    shared: &SocialiteManager,
    session_id: &str,
    provider: &str,
) -> rf_socialite::Result<String> {
    let browser = shared.for_session(session_id)?;
    routes::redirect_to_provider(&browser, provider, true)
}

async fn finish(
    shared: &SocialiteManager,
    session_id: &str,
    provider: &str,
    query: &str,
) -> rf_socialite::Result<User> {
    let browser = shared.for_session(session_id)?;
    let callback = routes::CallbackParams::parse_query(query)?;
    routes::handle_callback(&browser, provider, callback).await
}
```

At each request, obtain the opaque `session_id` from the application's
validated session. Anonymous sign-in still needs an application-issued browser
session before the OAuth redirect. The application owns session cookies,
session rotation after sign-in, local account policy, and response rendering.

Pass the URL from `start` to the browser as a redirect. Mount the callback
under the corresponding provider path. When the callback succeeds, resolve
the exact `(provider, user.id)` to a local user before creating the application's
local authenticated session. Treat email, name, and avatar as profile
attributes. Do not use an email match as proof of ownership of a local account.

Browser flows keep a random state, the selected provider, the browser session,
the operation, and the optional S256 PKCE verifier together on the server. A valid
callback consumes the entry before network access. A callback from another
session, provider, or operation leaves the rightful entry intact. Authorization
denial and upstream failure consume a correctly bound entry, so the browser
starts a fresh flow after either. The callback parser rejects repeated OAuth
parameters and accepts denial callbacks with no authorization code.

The browser helper signatures are unchanged. Existing callers now obtain
a `for_session` view from the shared manager before calling them. The standalone
`generate_state` and `verify_state` methods remain available for custom
protocol integrations. A standalone state cannot complete a browser flow.

## Provider registration details

Configure `GITLAB_*`, `BITBUCKET_*`, `LINKEDIN_OPENID_*`, or
`SLACK_OPENID_*` using the same variable suffixes as other providers. The
registration keys are `gitlab`, `bitbucket`, `linkedin-openid`, and
`slack-openid`. Twitter registrations can also use the `X_*` variable prefix.
Use optional provider scopes only when supported by the provider. Bitbucket
assigns scopes to the OAuth consumer. GitHub can return a verified private
primary address when the OAuth client requests `user:email` or `user`. Twitter requires S256 and confidential
Twitter and Bitbucket registrations send HTTP Basic client credentials.

Use `with_provider_config` for programmatic built-in registration. Use
`with_provider_endpoints` to keep an adapter while configuring trusted
endpoints for a self-hosted deployment. Slack sign-in uses a composite
workspace and subject identifier. Bitbucket uses the account's UUID, and
LinkedIn uses the OpenID subject. Start a fresh OAuth flow after changing the registration's endpoints,
validation requirements or scopes.

## OpenID Connect and Slack bot installation

Attach `OpenIdValidation::new(issuer, jwks_uri)` via
`SocialiteManager::with_openid_validation` to require RS256 ID tokens for
a registration. Configure both URLs from trusted provider configuration, or call
`OpenIdValidation::discover(issuer).await` to read the issuer's metadata at
startup. Discovery verifies the exact issuer and RS256 support before pinning
the advertised JWKS endpoint.
The browser flow sends a bound nonce and validates the token's issuer,
audience, lifetime and signature against the configured JWKS. The UserInfo
subject must match the signed subject. Fresh key retrieval makes provider
rotation effective at the next callback. The same settings work with
the shared PostgreSQL browser store.

Configure `SLACK_BOT_CLIENT_ID`, `SLACK_BOT_CLIENT_SECRET`,
`SLACK_BOT_REDIRECT_URI` and `SLACK_BOT_SCOPES` for bot installations.
Call `redirect_to_install_slack_bot` from an application-authorized installation
route and `handle_slack_bot_installation` from the callback. The result includes
the Slack team or enterprise, approved bot scopes and credentials. The
application persists bot installations and handles lifecycle events. For
shared replica state, use the corresponding `PostgresSocialite` methods.
Sign in with Slack continues to use the separate `slack-openid` registration.

## Explicit account linking

Authorize link initiation for the authenticated local user and protect it
with the application's CSRF mechanism. Call
`routes::redirect_to_link_account` with that user's ID. When both operations
share the provider's registered callback URI, call
`routes::handle_browser_callback` with the verified session, the currently
authenticated local user (if present), and the application's `SocialAccountStore`.
The pending flow selects the operation. The result is either a provider
identity or a completed account link. A deployment with a dedicated link
callback route can use `routes::handle_link_callback` instead.

Implement `SocialAccountStore` using the application's database. Use the
unique constraint in
[`account_linking::MIGRATION_SQL`](src/account_linking.rs) on
`(provider, provider_user_id)`, and implement `insert_if_absent` as an atomic
insert or retrieval of the unchanged row. Socialite returns existing links for
the same owner and rejects links to another owner. It leaves local account
creation and token updates to the application. The default linking strategy
is now `AskUser`.

Tokens are server-side credentials. `User` JSON exposes public profile fields
and omits the access token and raw profile payload. Access tokens and
refresh tokens needed for API calls remain available through the Rust fields
on the respective server-side types. Keep retained tokens encrypted at rest.
`Driver::refresh_token` provides an explicit refresh operation.

## Shared PostgreSQL storage

Enable the `postgres` feature and apply [the PostgreSQL migration](migrations/postgres.sql)
with the migration role before serving requests. Use a stable namespace for
each application and share its database and OAuth registration across workers.
The application should continue to validate an opaque, high-entropy browser
session ID before calling these APIs.

```rust
use rf_encryption::KeyRing;
use rf_socialite::{postgres::{PostgresSocialite, PostgresSocialiteStore}, SocialiteManager};
use sqlx::PgPool;

fn service(pool: PgPool, primary_key: &str, previous_keys: &[&str])
    -> Result<PostgresSocialite, Box<dyn std::error::Error>>
{
    let keys = KeyRing::new(primary_key, previous_keys)?;
    let store = PostgresSocialiteStore::new(pool, "my-application", keys)?;
    Ok(PostgresSocialite::new(SocialiteManager::from_env(), store))
}
```

Use the async `redirect_to_provider` or `redirect_to_link_account` methods
and pass the validated session ID again to `handle_browser_callback`.
PostgreSQL decides expiry and atomically claims the correct state, session,
provider, and owner. The callback validates the encrypted payload and current
provider registration before committing consumption. It completes all
database work before contacting the provider. A worker restart can resume
an unexpired redirect. A denial or upstream error after claiming the state
requires a fresh redirect.

Only SHA-256 digests of state and session ID are stored. The PKCE verifier
and account tokens are encrypted with the configured `rf_encryption::KeyRing`.
Keep keys outside the database. For rolling key changes, deploy support for
both keys on all workers before switching the write key. Retain old keys
while there are unexpired browser flows or account rows encrypted with them.
The store does not proactively re-encrypt existing accounts.

The store also implements `SocialAccountStore`. The encrypted account table
uses a unique namespace/provider/subject constraint and leaves an existing
owner and its credentials unchanged. The app provides local user creation,
referential integrity, and any token update or retention workflow. Schedule
`cleanup_expired` in the application to remove old browser rows. The shared
store covers PostgreSQL, with no SQLite backend in this feature.

## Scope and deployment

The default in-memory browser state store is shared by manager clones within
one process. It expires entries after ten minutes by default and limits active
browser flows to 4096 per store. `with_state_manager` accepts a store with a
custom TTL. A restart expires outstanding flows. A deployment using this store
must route the start and callback to the same process. The crate supplies the
persistence interface for social account links, and the application supplies
its database implementation.

The default driver uses JSON token and user-info responses. For the existing
Generic provider, register trusted endpoints with
`SocialiteManager::with_generic_provider`. OAuth endpoint URLs come from
application configuration. Token and user-info requests set a timeout and
return an error when the provider responds with an HTTP redirect. Low-level
`Socialite::driver` and `Driver` APIs are available for custom integrations
that provide their own state validation. The built-in loopback fixtures exercise the controlled provider endpoints.
Provider-specific credentials and scopes require staging verification.

[Laravel Socialite](https://laravel.com/docs/13.x/socialite) · [PKCE (RFC 7636)](https://www.rfc-editor.org/rfc/rfc7636) · [OAuth security BCP (RFC 9700)](https://www.rfc-editor.org/rfc/rfc9700)

## Verification

```sh
cargo test --offline --locked -p rf-socialite
```

The integration tests run an application fixture and a controlled OAuth
provider on loopback. They cover provider and browser-session separation,
single-use state with concurrent callbacks, S256 verifier binding, denial and
expiration, upstream error handling, and atomic account-link ownership in
the supplied test store.

To exercise the shared store, set `RF_SOCIALITE_TEST_POSTGRES_URL` to an empty,
disposable PostgreSQL database on `127.0.0.1` and run
`cargo test --locked -p rf-socialite --features postgres --test oauth_loopback -- --include-ignored`.
The fixture replaces a worker and its connection pool, races callbacks across
separate pools, checks session/provider/owner separation and stored ciphertext,
and races two attempts to link the same provider identity.
