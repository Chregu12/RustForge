# OAuth provider setup

Use the beta [`rf-socialite` extension](../../extensions/rf-socialite/src/lib.rs)
when your app signs users in through an external provider. If your app
issues OAuth tokens to clients, see the separate beta
[`rf-passport` extension](../../extensions/rf-passport/src/lib.rs).
The [package guide](../TIERS.md#oauth-crate-landscape) explains the split.

For browser sign-in, choose the [session-bound route helpers](../../extensions/rf-socialite/src/routes.rs).
They require a server-validated session identifier, use S256 PKCE and keep
one verifier per login attempt.

## Configure a provider

1. Register your web application with the provider. Use an exact HTTPS
   callback URL for each deployed environment. For example, the
   [route helper](../../extensions/rf-socialite/src/routes.rs) builds
   `/auth/github/callback` for GitHub. Register your own HTTP handlers
   for the redirect and callback paths.
2. Supply credentials through the host's secret manager. For GitHub,
   [`ProviderConfig::from_env("GITHUB")`](../../extensions/rf-socialite/src/config.rs)
   reads `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET` and
   `GITHUB_REDIRECT_URI`. The optional `GITHUB_SCOPES` is a comma-separated
   list. Request only the permissions your application needs.
3. [`SocialiteManager::from_env()`](../../extensions/rf-socialite/src/manager.rs)
   recognizes the prefixes `GITHUB`, `GOOGLE`, `FACEBOOK` and `TWITTER`.
   Missing settings can leave a provider unconfigured. Check
   `manager.driver("github")` at startup for each required provider.

## Handle browser sign-in

Keep one `SocialiteManager` in application state. Clones share the pending
logins. A new manager created inside the callback handler starts empty.

1. Read the current browser's opaque, unpredictable session identifier
   from the server-side session. With [RF sessions](../SESSIONS.md), install
   `rf::session_scope` on both routes and get `Session::id()` on each request.
   Reject a missing session. Never accept a session identifier from callback
   parameters.
2. Call `redirect_to_provider_for_session(&manager, "github", &session_id)`
   from `rf_socialite::routes` and redirect the browser to the returned URL.
   The manager stores a digest of the session identifier alongside the
   provider and the pending PKCE material.
3. Deserialize the response into `CallbackParams`. Call
   `handle_callback_for_session(&manager, "github", &session_id, params).await`
   with the provider expected by the callback route. Missing, expired,
   mismatched and previously used state are rejected before code exchange.
   Matching state is consumed even if the provider denies access or the
   exchange fails. Start a fresh login after failure.
4. Map the returned provider identity to a local account according to your
   application's linking rules. Rotate the session ID after login. Keep
   credentials, codes, tokens and provider responses out of logs.

## Compatibility and deployment

The older `redirect_to_provider` and `handle_callback` helpers keep their
signatures. They now require matching provider state and preserve the
verifier when PKCE is enabled. They have no browser-session argument.
Migrate both routes together for session binding. The two helper pairs
reject each other's state. The standalone `generate_state` and
`verify_state` methods are separate from the route flow.

The [in-memory store](../../extensions/rf-socialite/src/state.rs) allows
4,096 pending entries per manager. Login attempts expire after ten
minutes. A new redirect removes expired entries and returns an error if
the store is still full. Standalone state generation shares the capacity
and can evict the oldest entry. Use a separate `StateManager` for unrelated
flows. Apply [rate limits](RATE_LIMITING.md) to login initiation. Restarts
discard pending logins. Route both requests to the same process when using
multiple replicas.

## Verify the integration

The [offline route tests](../../extensions/rf-socialite/src/routes.rs)
check concurrent callbacks, provider and browser binding, denials and
the verifier in the token request parameters. The
[store tests](../../extensions/rf-socialite/src/state.rs) check expiry
and capacity. Neither suite contacts a provider. Test the configured
provider's token and user response formats separately before deployment.

See [RFC 7636 on PKCE](https://www.rfc-editor.org/rfc/rfc7636.html)
and [RFC 9700 on OAuth security](https://www.rfc-editor.org/rfc/rfc9700.html).
