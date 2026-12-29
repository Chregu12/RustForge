# RustForge Passport

Passport issues opaque OAuth 2.0 credentials for an authenticated, consenting
user. The supported HTTP flow uses an authorization code with S256 PKCE, a
PostgreSQL-backed access token, rotating refresh tokens, and token revocation.

## Database setup

Apply [the initial PostgreSQL schema](migrations/postgres.sql) to a new database.
For an existing installation, apply the [token family upgrade](migrations/upgrade_token_families.sql)
during deployment. Stop the old application instances before migrating. Existing
codes, access tokens, and refresh tokens are invalidated. Clients must obtain
fresh authorization. Existing client IDs and client secrets continue to work.
The migration retains old rows as revoked records. Apply your normal retention
policy to those records.

If you used the earlier README schema with `TIMESTAMP` columns, migrate
`created_at` and `updated_at` on all four OAuth tables, and `expires_at` on
`oauth_auth_codes`, `oauth_access_tokens`, and `oauth_refresh_tokens` to
`TIMESTAMPTZ`. Use the timezone in which the original values were written.
For example, for values originally written in UTC:

```sql
ALTER TABLE oauth_access_tokens
    ALTER COLUMN expires_at TYPE TIMESTAMPTZ USING expires_at AT TIME ZONE 'UTC',
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at AT TIME ZONE 'UTC',
    ALTER COLUMN updated_at TYPE TIMESTAMPTZ USING updated_at AT TIME ZONE 'UTC';
```

## Integrating with an application

Create a `PassportState` with the application's PostgreSQL connection and
`PassportConfig`. Register clients with `ClientRepository` and register the
available scopes with `ScopeRepository::register`. Configure default scopes
explicitly. Clients are public when registered without a secret. A registered
confidential client must authenticate on token exchange, refresh, and revocation
even if the older `require_client_authentication` setting is disabled.

1. Mount `authorization_endpoint` on the application's consent submission
   route. Use your session authentication and CSRF protection there. After the
   authenticated user approves the client and exact scope, insert
   `ApprovedAuthorization { user_id, request }` into the request extensions.
   Build this value from the approved server-side state. The handler expects
   S256, returns a 303 to the exact registered redirect URI, and returns the
   client-provided state as an encoded query parameter. Redirects support HTTPS
   and HTTP at literal loopback IP addresses. The registered URI must be exact,
   including port, path, and any existing query parameters. URI fragments,
   userinfo and preexisting OAuth response parameters are rejected.
2. Merge `oauth_routes(state.clone())` into the Axum application. It serves
   `POST /oauth/token` and `POST /oauth/revoke` with URL-encoded form bodies.
   The token endpoint accepts `grant_type=authorization_code` with `code`,
   `redirect_uri` and `code_verifier`, or `grant_type=refresh_token` with
   `refresh_token` and optional narrower `scope`. Use `client_id` for a public
   client. Confidential clients can send HTTP Basic or the `client_id` and
   `client_secret` form fields. Clients should verify the returned `state`
   against the value they stored when starting authorization.
3. Add `Extension(DatabaseExtension(state.db.clone()))` to protected Axum routes.
   Use `PassportAuth` for bearer authentication and enforce scopes in application
   handlers with `check_scopes` or `check_any_scope`. Token repository lookups and
   the token list return stored identifiers. An identifier from a list or
   database row cannot authenticate as a bearer token.
4. Revoke a grant by posting its `token` to `/oauth/revoke` with the same client
   authentication. The endpoint returns 200 for unknown or other clients'
   tokens and changes nothing in those cases. Revoking an access token revokes
   its refresh family when present. A verified replay of a code revokes its
   linked refresh family when one was issued. Replay of a rotated refresh token
   invalidates the family. Serialize refresh calls in your client and store the
   replacement token before using it again. A refresh may narrow the scopes,
   and a grant's refresh expiration does not slide on rotation.

Run browser-facing OAuth endpoints over HTTPS. The application supplies user
authentication, consent records or UI, and CSRF protection. These endpoints
cover one PostgreSQL-backed authorization service. Issuer metadata, OpenID
Connect, sender-constrained tokens and multiple resource audiences are outside this router. The existing Rust grant and legacy
JSON APIs remain available for applications that mount them separately.
For expiry cleanup, prune expired refresh tokens before expired access
tokens. Access rows referenced by refresh tokens are kept for grant validation.

Protocol references: [PKCE](https://www.rfc-editor.org/rfc/rfc7636),
[OAuth security best current practice](https://www.rfc-editor.org/rfc/rfc9700),
and [token revocation](https://www.rfc-editor.org/rfc/rfc7009).

## Machine-to-machine credentials

Use `oauth_routes_with_machine_clients(state, clients)` and configure a
`MachineClients` allowlist with each confidential client's permitted scopes.
A client posts `grant_type=client_credentials` with HTTP Basic credentials
and its requested scope. The token request uses the configured access-token
lifetime and returns an access token with no user identity or refresh token.
The same client can revoke it through `POST /oauth/revoke`.

On machine routes use `PassportClientAuth` and check the required scopes.
On user-only routes use `PassportUserAuth`. Both extractors distinguish
machine identity from a consenting resource owner. The general
`PassportAuth` extractor remains available for endpoints that intentionally
serve both kinds of credentials.

## Tests

```sh
cargo test --locked -p rf-passport
bash scripts/run-required-test.sh -p rf-passport --test oauth_http \
  -- --ignored --exact postgresql_oauth_http_workflow
```

Set `RF_PASSPORT_TEST_PG_URL` to a disposable PostgreSQL database on
`127.0.0.1` with an explicit port and permission to create schemas.
The integration test creates a private schema and serves
real requests on an ephemeral loopback port. It verifies approval, exact
redirects, S256, confidential client authentication, one-use codes, bearer
authentication, scope narrowing, rotation, and revocation. The fixture uses
local credentials and has no external provider.

## Device authorization

Apply [the device authorization migration](migrations/device_authorization.sql)
after the base schema. Configure the trusted verification URL and a separate
`DeviceClients` allowlist of public or confidential client IDs and allowed scopes. Mount
`oauth_routes_with_device_clients(state, config, machine_clients)`. Existing
applications that omit this router continue to use their existing grants.

A device posts its client ID and optional `scope`. Confidential clients
also send their client secret. Send this request to
`POST /oauth/device/code`. Show the returned `user_code` and link to
`verification_uri`. Poll `POST /oauth/token` with the same credentials and
`grant_type=urn:ietf:params:oauth:grant-type:device_code` and `device_code`.
Use the supplied polling interval and add five seconds on `slow_down`.
`authorization_pending` means the user has yet to decide. A denial or
expiry ends the request. One successful poll issues the user grant and
consumes the device code.

The application owns the browser consent UI. Authenticate the user and rate
limit code lookups. Use `inspect_device_authorization` to display the
client's identity and exact scopes. On a CSRF-protected POST, call
`decide_device_authorization` with the decision, the inspected grant and
the authenticated user's ID. Schedule `prune_device_authorizations` to
delete old records. The database retains digests of both codes and checks
their expiry on use.
