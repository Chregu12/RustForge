# HTTP helpers

`rf::Application` scopes the route snapshot, request URL and memoization
cache to each request. Set `with_public_origin("https://app.example.org")`
to generate absolute links. The application ignores arbitrary Host headers
when selecting the public origin. Browser forms can opt into PATCH, PUT and
DELETE with `with_method_override(rf::MethodOverride::default())` and the
hidden field returned by `rf::method_field`. Configure `with_web_sessions`
to enforce per-session CSRF checks.

## Redirects and flash data

`rf::redirect("/done").with_success("Saved")` returns a local redirect with
a one-request message. `rf::helpers::back()` can chain flash operations,
while `rf::back()` builds an ordinary response. Successful HTML GET requests
record the path without its query. `rf::old("title")` reads old input from
this session. Pass a short allowlist of non-sensitive fields to `with_input`.
Common password, token, authorization and payment keys are also filtered.

The redirect no longer creates an independent `session_id` cookie. Use the
application session middleware. Without a session, flash data is available in
the response extensions for adapters. It does not survive the next request.
Paths that refer to another host are rejected.

## Memoization

`once` and `once_async` memoize by caller location and result type.
Use `once_by` or `once_async_by` with a distinct record key inside a loop.
A command or job can explicitly wrap its future with `memo::scope`. A spawned
Tokio task has its own execution context. Outside a scope, the callable runs on
every invocation. Use `Arc<T>` as the result for a shared, expensive value.

## Hashing

`Hash::check` verifies the stored bcrypt or Argon2 representation.
After successful verification, use `Hash::needs_rehash` to detect outdated
parameters and replace the hash with the application's current settings.

```sh
cargo test --locked -p rf-global-helpers
cargo test --locked -p rf --features helpers --test helpers_http --test application_web_http
```
