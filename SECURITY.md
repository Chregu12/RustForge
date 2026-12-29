# Security policy

## Responsibilities

Treat HTTP headers, cookies, query strings, bodies, uploaded files, webhooks
and job payloads as untrusted. Choose limits and authorization rules for each
application. Operators control the running code, configuration, credentials,
trusted proxy list and storage permissions. A request ID identifies a
request for tracing. It grants no authority.

## Browser applications

| Control | Configuration and limits |
| --- | --- |
| Session identity | [Session middleware](crates/rf-web/src/session_facade.rs) resolves the browser's opaque cookie against server-side state. The default scope uses process-local memory. Use `session_scope_with` and [SQLite or PostgreSQL storage](crates/rf-web/src/session/middleware.rs) for persistence. Multi-instance deployments need a shared database and namespace. |
| Cookie transport | The default `session_scope` enables Secure with `APP_ENV=production` or `SESSION_SECURE=true`. Set secure, HTTP-only and SameSite options explicitly for custom [SessionConfig](crates/rf-web/src/session/middleware.rs). Test HTTPS through the actual proxy. |
| Cross-site request forgery | Mount [CsrfLayer](crates/rf-web/src/csrf.rs) on state-changing browser routes. The token can be sent in a header or a supported form body. Default lifetime is two hours. A standalone token store lives in one process. Use session-bound tokens with shared sessions across nodes. |
| Trusted origins | Configure the canonical origin in `CsrfOriginPolicy`. Matching requests can bypass token validation. Otherwise the policy falls back to token verification or denies the request in origin-only mode. Do not derive trusted origins from arbitrary forwarding headers. |
| Security headers | [SecurityHeadersLayer](crates/rf-web/src/middleware/headers.rs) supports frame, content-type and referrer protections. Configure HSTS and a content security policy for the actual HTTPS deployment. |
| Login and recovery | The [browser starter](extensions/rf-auth-scaffolding/README.md) uses persistent accounts, session rotation, verification and password reset. A worker must handle pending delivery and recovery. Configure a separate encryption key before enabling two-factor enrollment. |

Check revocation, expiry, concurrent updates and session regeneration in
staging. A stolen live session can be replayed until it expires or is revoked.
Review the [OWASP session guidance](https://cheatsheetseries.owasp.org/cheatsheets/Session_Management_Cheat_Sheet.html)
and [CSRF guidance](https://cheatsheetseries.owasp.org/cheatsheets/Cross-Site_Request_Forgery_Prevention_Cheat_Sheet.html)
when selecting cookie, origin and proxy settings.

## Service and administrative access

- The [generated posts API](crates/forge-cli/src/commands/templates/new/api_usage.md.in)
  permits anonymous loopback access in development without a key. Set
  `APP_ENV=production` even behind a loopback reverse proxy and provision
  `JWT_SECRET` as 32 random bytes encoded as 64 hexadecimal characters.
  Use a trusted issuer and short-lived tokens. Authenticated positive user IDs
  can read the shared posts and `editor` can write. Enforce ownership and
  tenancy in the application before storing private records.
- Gate every [Horizon](extensions/rf-horizon/README.md) dashboard and
  WebSocket route with an authenticated operator policy. Configure the
  public origin. Mutations require `X-RustForge-Horizon-Intent: write` in
  addition to the authorization decision.
- For [Sanctum SPA sessions](crates/rf-sanctum/README.md), install the trusted
  session middleware, scope allowed domains and apply CSRF protection. For
  API tokens enforce abilities and resource ownership in the handler.
- [Passport](extensions/rf-passport/README.md) expects authenticated consent
  from the host application before issuing a code. Apply CSRF protection on
  the approval route. Validate state and redirect URIs. Review
  [OAuth 2.0 security best practices](https://www.rfc-editor.org/rfc/rfc9700.html)
  before exposing clients.
- [Foundry HTTP](extensions/rf-api/src/http.rs) exposes only `/health` at
  initialization. The CLI enables privileged command and upload endpoints on
  loopback when `FOUNDRY_HTTP_TOKEN` is set. Use at least 32 random printable
  ASCII bytes without spaces. Anyone with this token can invoke administrative
  commands. Keep the listener off public networks.
- [Cashier webhooks](extensions/rf-cashier/README.md) require original signed
  bytes and a dedicated endpoint secret. Limit request sizes. Keep the endpoint
  separate from application forms and test redelivery.
- Validate uploaded data using file and decoded image limits. Use a private
  directory outside the web root. Authorize downloads against the record
  owner. Review [upload behavior](extensions/rf-upload/README.md) before
  accepting client filenames or serving transformed files.
- Bind all SQL data as parameters. Select table names, columns, expressions
  and order directions in application code. Keep connection URLs, credentials,
  token values, form bodies and signed links out of logs, traces and errors.

## Key exchange and transport boundaries

RustForge TLS uses TLS 1.3 and pure ML-KEM-768 by default. Explicit
ML-KEM-1024 selection requires support at both ends. See the
[transport implementation and tests](crates/rf-tls/README.md). Verified
connections fail when the peer offers only a hybrid group or classical
exchange. Verify certificate names, usage, lifetime, trust chain and
revocation policy independently of the key exchange.

Keep [database patches](crates/forge-cli/README.md#verify-an-existing-project)
at the root of the final application's Cargo workspace. Test provider and
proxy compatibility from that build before deployment. A provider that
cannot negotiate the selected group requires a compatible service endpoint.
Check client-facing browsers, CDN termination, third-party SDKs and each
upstream independently. Reverse proxies and tools that run outside the
RustForge process select their own crypto settings. OpenSSH's current
[post-quantum choices](https://www.openssh.org/pq.html) use hybrid groups.
The [deployment agent](extensions/rf-envoy/README.md) supports named tasks
through pinned mutual TLS without requiring OpenSSH.

Use direct loopback HTTP and plaintext Unix sockets only in controlled local
contexts. A local HTTP URL provides no transport encryption. The
[staging guide](docs/LINUX_STAGING.md) covers private CA handling, identity
rotation, negative handshake probes and recovery. Never export the
`.rustforge/` directory as part of a release archive or Docker build.

## Secrets and deployment

The optional [ApplicationServiceProvider](extensions/rf-service-container/src/providers/application.rs)
checks for missing and placeholder `APP_KEY` values during production boot.
Applications that do not install this provider must enforce their own
startup checks. The [reference app](examples/reference-app/README.md)
has separate production requirements for PostgreSQL, storage and JWT signing.
The [application JWT service](extensions/rf-application/src/auth/jwt.rs)
provides `JwtService::try_new` for fallible startup.

Generate separate secrets for each environment and purpose. Generate a new
base64 application key with `openssl rand -base64 32` and prefix its value
with `base64:` when the consumer expects that format. Use a secret manager
for distribution, auditing and rotation. Never commit secret files. Keep
previous encryption keys available only as long as data recovery requires
them. Rehearse credential rotation and data restoration before cutover.
See the [OWASP secrets guidance](https://cheatsheetseries.owasp.org/cheatsheets/Secrets_Management_Cheat_Sheet.html).

Use a TLS endpoint and trusted reverse proxy configuration. Confirm that
the deployed artifact, feature set and native dependencies match the
[release verification](docs/RELEASE_VERIFICATION.md). Run `cargo audit` and
`cargo deny --locked check` with a current advisory database. Track maintenance
warnings and revisit exceptions before each release.

## Reporting a vulnerability

If you discover a security vulnerability in RustForge, **do not open a public GitHub issue**.

Use **GitHub's private vulnerability reporting**. Navigate to the repository's **Security** tab and click **"Report a vulnerability"** to open a GitHub Security Advisory. This keeps disclosure private until a patch is ready.

Please include the following information.
- A description of the vulnerability and its impact
- Steps to reproduce or a proof-of-concept
- The version / commit hash affected

We aim to acknowledge within 72 hours and provide a fix or mitigation timeline within 14 days.

Public disclosure is coordinated after a patch is available (responsible disclosure).
