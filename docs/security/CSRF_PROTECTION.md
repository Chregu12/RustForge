# CSRF protection for browser forms

For state-changing requests authenticated by cookies, check that the
submitted token belongs to the browser session that received it.

**The application must enforce session binding.** The
[`rf-web` token store](../../crates/rf-web/src/csrf.rs) records token values
and creation times in process memory. It has no session identifier.
Registering `rf::session_scope` alongside a shared `CsrfLayer` does not
connect the two stores. Do not rely on that combination alone for
authenticated form submissions.

## What the layer does

The following API belongs to the `rf-web` crate, imported as `rf_web`.
Install `CsrfLayer` explicitly on the protected Axum routes.

1. Clone the store with `layer.token_store().clone()` before attaching the
   layer to the router. In the form handler, call `CsrfToken::generate()`
   and `store.register(&token).await`. The
   [Axum integration test](../../tests/probe-sweep/tests/csrf_protection.rs)
   shows how the handler and layer share one store.
2. `csrf_field(&token)` renders a hidden `_token` input.
   `csrf_meta(&token)` renders a meta tag. A JavaScript client must send the
   value in `X-CSRF-TOKEN` itself.
3. The layer checks the header first. It also reads the configured field
   from URL-encoded or multipart forms, buffering up to 4 MiB. For JSON or
   larger uploads, send the header. A missing or invalid token returns 403.
4. Successful validation consumes the token before the handler runs.
   Issue a fresh token for another submission, including a retry after a
   handler validation error.

The layer skips GET, HEAD and OPTIONS. Keep these methods read-only.
`CsrfConfig::exempt` matches literal path prefixes. Review the full set of
matching routes before adding an exception. The default lifetime is two
hours. `lifetime_hours` can shorten it, but `CsrfToken::verify` still
enforces a two-hour maximum. The HTML helper always uses `_token` even
when the layer has a custom field name.

## Application checks

- Associate each issued token with the current session on the server.
  Check the association before accepting a write. Invalidate outstanding
  tokens when the login session changes. Keep tokens out of URLs and logs.
- Test with two independent cookie jars. A token issued to the first
  session must fail in the second. Also test missing, expired and reused
  tokens, plus a valid submission with its original form fields intact.
- Plan for restarts and replicas. The default token store and the
  [session facade](../SESSIONS.md) both keep state in one process.

The [layer and store tests](../../crates/rf-web/src/csrf.rs) cover
single use, expiry, headers and form body preservation. The
[session tests](../../crates/rf-web/src/session_facade.rs) cover session
isolation and ID rotation separately. See the
[OWASP CSRF guidance](https://cheatsheetseries.owasp.org/cheatsheets/Cross-Site_Request_Forgery_Prevention_Cheat_Sheet.html)
for the session checks required in the application.
