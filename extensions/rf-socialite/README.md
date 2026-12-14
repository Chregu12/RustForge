# rf-socialite

This [beta extension](../../docs/TIERS.md#oauth-crate-landscape) handles
OAuth 2.0 client redirects, code exchange and provider profile requests.
Your application owns the HTTP routes, browser session and local accounts.

## Browser sign-in

Use the [session-bound helpers](src/routes.rs) as a pair. They bind a
one-time state value to the provider and a digest of the session identifier.
Each attempt has its own S256 PKCE verifier, including when one browser
starts two sign-ins.

### Configure once

Use the package from this checkout at `extensions/rf-socialite`. Register
your HTTPS callback address with the provider. For Google, configure
`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET` and `GOOGLE_REDIRECT_URI`.
Optional `GOOGLE_SCOPES` accepts comma-separated scopes.

Create `SocialiteManager::from_env()` at startup and keep the manager in
application state. Check `manager.driver("google")` for configuration
errors before accepting sign-ins. The [configuration](src/config.rs)
also recognizes the `GITHUB`, `FACEBOOK` and `TWITTER` prefixes.

### Handle two HTTP requests

On both routes, obtain the current browser's unpredictable session ID from
the server's session store. With [RF sessions](../../docs/SESSIONS.md),
attach `rf::session_scope`, read `Session::id()` and reject a missing ID.
Never take the session ID from a callback parameter.

| Request | Application action |
| --- | --- |
| Start | Call `rf_socialite::routes::redirect_to_provider_for_session(&manager, "google", &session_id)`. Redirect the browser to the returned URL. |
| Callback | Parse the query as `rf_socialite::routes::CallbackParams`. Call `rf_socialite::routes::handle_callback_for_session(&manager, "google", &session_id, params).await`. |

On success, identify the local account by provider and provider user ID
under your application's linking policy. Rotate the session ID after
login. The returned [`User`](src/user.rs) includes an access token. Keep
it out of logs and browser responses.

Missing, expired, reused or mismatched state stops the callback before
code exchange. A matching callback consumes the attempt even on denial or
failure. To retry, start a new sign-in.

## Limits and migration

- The [state store](src/state.rs) holds up to 4,096 entries per manager.
  Clones share the store within one process. Login state expires in ten
  minutes. New redirects return an error at capacity. A restart discards
  open attempts. Keep a login and its callback on the same replica.
- The previous `redirect_to_provider` and `handle_callback` helpers now
  require matching provider state and retain the verifier when PKCE is
  enabled. They lack browser binding. Migrate both routes together. The
  session-bound helpers reject state created by the older pair.
- Direct [driver](src/driver.rs) users handle state and session binding
  themselves. Preserve the driver that generated the PKCE challenge through
  the exchange. The [generic provider](src/providers/generic.rs) uses this
  lower-level interface. `Driver::refresh_token` requires an explicit call.
- [`AccountLinker`](src/account_linking.rs) describes a linking strategy.
  The application must persist account associations and protect tokens.
- Verify the configured provider's responses before release. The driver
  expects a JSON token response and a profile with a top-level string
  `id`. Provider presets alone do not establish compatibility with every
  response format.

## Verification

From the workspace root, `cargo test --locked -p rf-socialite --lib`
runs the package's unit tests. The [route tests](src/routes.rs) use
dummy credentials and inspect token form parameters before any HTTP
request. They cover parallel logins, session and provider mismatches,
retries and simultaneous callbacks. The [store tests](src/state.rs)
cover expiry and capacity.

See the [OAuth setup guide](../../docs/security/OAUTH_SETUP.md) for
deployment decisions and the [security policy](../../SECURITY.md) for
private reporting.

Licensed under MIT or Apache-2.0.
