# Sessions and redirect messages

Use a session for browser routes that need state between requests. Register
`rf::session_scope` on both the submission and the redirect destination.
The middleware sets an `rf_session` cookie. The server holds the values.

## Follow a redirect

This example stores a preference and flashes a success message. Try it in a
local application with `rf` as its only dependency.

```rust
use rf::prelude::*;

async fn save() -> impl IntoResponse {
    Session::put("language", "de".into());
    redirect("/settings").with_success("Saved")
}

async fn settings() -> impl IntoResponse {
    json(serde_json::json!({
        "language": Session::get("language"),
        "message": Session::get("success"),
    }))
}

fn main() -> std::io::Result<()> {
    Route::post("/settings", save).middleware(rf::session_scope);
    Route::get("/settings", settings).middleware(rf::session_scope);
    rf::run("127.0.0.1:3000")
}
```

POST to `/settings` and follow the 303 redirect with the same cookie. The
first GET returns `{"language":"de","message":"Saved"}`. Refreshing keeps
the language and returns `null` for the message. A second visitor starts
with both values empty. Use [the HTTP guide check](../scripts/check-guide-examples.py)
to repeat these requests with two cookie jars.

## Flash data

| Action | Effect |
| --- | --- |
| `Session::flash("notice", "Done".into())` | Available now and during the next request in the same session. |
| `redirect("/edit").with("notice", "Done")` | Flashes the value when the redirect becomes an HTTP response. |
| `.with_input(fields)` | Supply a `HashMap<String, String>` of safe values to redisplay. Read `Session::old("name")` on the next request. |
| `.with_errors(vec![("email", vec!["Check address"])])` | Read the field-to-message-list map with `Session::get("errors")`. |
| `Session::keep("notice")` or `Session::reflash()` | Extend one or all messages by one request, for example during another redirect. |
| `Session::clear_flash()` | Remove temporary values while preserving durable session keys. |
| `Session::put("notice", value)` | Replace a flash value with a durable value. |

Reserve `_old_input` and `errors` for input and field messages. Pass only
fields you intend to redisplay. Exclude passwords, tokens and sensitive
form contents. Every request with the middleware ages flash data, including
background requests. Keep asset and polling routes outside the session group.

## Deployment boundaries

- The store lives in one process. A restart loses sessions. Replicas do
  not share the store. The reference JSON API uses bearer tokens.
- The default idle lifetime is 24 hours. Set `SESSION_LIFETIME_SECS` to
  override it. Cookies use `HttpOnly`, `SameSite=Lax` and `Path=/`.
  `APP_ENV=production` or `SESSION_SECURE=true` enables `Secure`. Serve
  these cookies over HTTPS.
- Call `Session::regenerate()` after authentication. To discard session
  data, call `Session::flush()` and then `Session::regenerate()`.
  Add authentication, authorization and CSRF checks to state-changing
  browser endpoints. This local example only demonstrates session behavior.
- Session data access requires the middleware. Without it, a redirect can
  still carry a `FlashData` extension for custom Axum middleware, but no
  helper cookie or server-side flash record is created.
