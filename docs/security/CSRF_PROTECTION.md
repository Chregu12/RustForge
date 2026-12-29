# Request forgery protection

Use `CsrfLayer` on routes that use browser session cookies. Put
`session_scope` outside the CSRF layer so the token can be validated against
the caller's session. Use a separate router for stateless APIs and webhooks.

In an HTTPS deployment, configure the public origin with `CsrfOriginPolicy`.
When the request carries a matching `Origin` and `Sec-Fetch-Site: same-origin`,
the browser check passes. Behind a TLS proxy, configure the HTTPS origin
seen by the browser. [Laravel 13 origin verification](https://laravel.com/php/docs/13.x/csrf#origin-verification).

```rust
use axum::{
    http::{header, StatusCode},
    middleware,
    routing::{get, post},
    Router,
};
use rf::{session_scope, web::{CsrfLayer, CsrfOriginPolicy, InvalidCsrfOrigin}};

fn browser_routes() -> Result<Router, InvalidCsrfOrigin> {
    let policy = CsrfOriginPolicy::new("https://app.example.com")?;
    let protection = CsrfLayer::new().with_origin_policy(policy);
    let token_source = protection.clone();

    Ok(Router::new()
        .route("/csrf-token", get(move || {
            let token_source = token_source.clone();
            async move {
                let token = token_source.session_token()
                    .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                Ok::<_, StatusCode>(([(header::CACHE_CONTROL, "no-store")], token.to_string()))
            }
        }))
        .route("/save", post(|| async { StatusCode::NO_CONTENT }))
        .layer(protection)
        .layer(middleware::from_fn(session_scope)))
}
```

For local HTTP development, use `CsrfLayer::new().bind_to_session()`. For
a trusted frontend on a sibling origin, call
`policy.allow_same_site("https://dashboard.example.com")?` to register that
specific origin. The request must carry both the configured origin and
`Sec-Fetch-Site: same-site`.

Requests without verified origin metadata use a session token by default.
Submit it in the `X-CSRF-TOKEN` header or use the `_token` field in a
URL-encoded or multipart form. Use `policy.origin_only()` when supported
clients always send the required browser metadata. Failed verification
returns HTTP 403.

Inside a handler covered by the layer, the `rf::prelude` helpers
`csrf_token()` and `csrf_field()` use the current session token.

The session token can be reused until expiry. It rotates when
`Session::regenerate()` changes the session ID and is discarded by
`Session::flush()`. Use `CsrfConfig::lifetime_hours` to change the lifetime
from two hours. The standalone `CsrfTokenStore` supports explicitly
registered one-use tokens.

Run the loopback HTTP verification with
`cargo test --locked -p rf-web --test request_forgery`.
