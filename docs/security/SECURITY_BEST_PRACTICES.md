# Security best practices

Use this checklist for the build and routes you plan to deploy. The
[production readiness report](../PRODUCTION_READINESS.md) describes the
tested reference API profiles and outstanding work. The
[package tiers](../TIERS.md) identify optional and experimental packages.

## Security checklist

### Application code

- [ ] **Authenticate protected operations.** Attach a
  [route guard](AUTHORIZATION.md) to every protected method. Check ownership
  against the stored record before reading private data or making changes.
  Test the same operation as another signed-in user.
- [ ] **Protect passwords.** [`rf_auth::PasswordHasher`](../../crates/rf-auth/src/password.rs)
  supports Argon2 and bcrypt. Set your password policy during validation.
  The [authentication tests](../../crates/rf-auth/tests/auth_depth.rs)
  include hashing, verification and rejected credentials.
- [ ] **Validate accepted fields.** Apply the same access checks to
  [validation previews and submissions](../PRECOGNITION.md#protected-endpoints).
  Derive ownership from the authenticated user. Use bound query values as
  shown in the [database tests](../../crates/rf-orm/tests/raw_bindings.rs).
- [ ] **Protect browser sessions.** Use [`rf::session_scope`](../SESSIONS.md)
  on routes that need session data and call `Session::regenerate()` after
  authentication. Keep secrets out of redirect messages. Enforce
  [session-bound CSRF checks](CSRF_PROTECTION.md) on cookie-authenticated
  writes. Review [OAuth callback handling](OAUTH_SETUP.md) separately.
- [ ] **Keep uploads private.** Limit file sizes and accepted types for your
  application. Generate storage keys on the server and authorize downloads.
  The [reference upload API](../../examples/reference-app/README.md#private-uploads)
  checks ownership and returns 404 for another user's file.
- [ ] **Choose failure behavior.** Decide which operations can continue if
  the [rate limiter](RATE_LIMITING.md) is unavailable. Return safe errors to
  clients and exclude credentials, tokens and session IDs from logs.

### Host and deployment

- [ ] Serve production traffic over HTTPS. Configure the ingress to
  replace client-supplied forwarding headers. Limit access to internal
  health and metrics endpoints.
- [ ] Inspect the cookie returned by the deployed session routes.
  [`rf::session_scope`](../../crates/rf-web/src/session_facade.rs) sets
  `HttpOnly` and `SameSite=Lax`. It adds `Secure` when
  `APP_ENV=production` or `SESSION_SECURE=true`.
- [ ] Supply deployment-specific secrets through the host. The
  [reference app](../../examples/reference-app/README.md#database-and-probes)
  requires a persistent database and a deployment-specific `JWT_SECRET`
  of at least 32 bytes in production mode. The
  [startup tests](../../examples/reference-app/tests/startup.rs) cover
  these checks. Other applications must validate their own settings.
- [ ] Check browser responses at the public endpoint. If you use
  [`rf_web::cors_layer`](../../crates/rf-web/src/middleware/cors.rs),
  set allowed origins explicitly. `CorsConfig::default()` permits any
  origin. The [security headers layer](../../crates/rf-web/src/middleware/headers.rs)
  leaves HSTS and Content Security Policy unset by default. See the
  [header integration test](../../tests/probe-sweep/tests/security_headers.rs).
- [ ] Verify which state survives restarts and which is shared across
  instances. The session facade uses process memory. Review the
  [backend checklist](../PRODUCTION_BACKENDS.md#verification-and-rollout)
  before adding replicas.

### Release checks

- [ ] Review the [dependency report](../PRODUCTION_READINESS.md#dependency-review)
  for your selected drivers and repeat the checks after changing features
  or dependencies.
- [ ] Run the [reference API smoke test](../../examples/reference-app/README.md#test-the-running-api)
  in isolation. Add equivalent checks for your own endpoints. Confirm that
  rejected writes leave stored data unchanged.
- [ ] Review the [reporting policy](../../SECURITY.md#reporting-a-vulnerability)
  and document who can rotate credentials and respond to incidents.

For further guidance, see OWASP on
[REST APIs](https://cheatsheetseries.owasp.org/cheatsheets/REST_Security_Cheat_Sheet.html),
[session management](https://cheatsheetseries.owasp.org/cheatsheets/Session_Management_Cheat_Sheet.html),
[uploads](https://cheatsheetseries.owasp.org/cheatsheets/File_Upload_Cheat_Sheet.html)
and [logging](https://cheatsheetseries.owasp.org/cheatsheets/Logging_Cheat_Sheet.html).
