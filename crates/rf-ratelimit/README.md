# Rate limits in Axum

Use `MemoryRateLimiter` for a single process. Cloning it shares the same
quota. Enable the `redis-backend` feature and create a
`RedisRateLimiter::new(url, config).await?` for multiple instances.
Use a distinct `RateLimitConfig::with_prefix` for each policy sharing Redis.

```rust
use axum::{middleware::from_fn, routing::get, Router};
use rf_ratelimit::{MemoryRateLimiter, RateLimitConfig, RateLimitLayer};
use std::sync::Arc;

let quota = Arc::new(MemoryRateLimiter::new(RateLimitConfig::per_minute(60)));
let limit = RateLimitLayer::new(quota).fail_closed();
let app: Router = Router::new()
    .route("/users", get(|| async { "users" }))
    .layer(from_fn(move |req, next| limit.clone().handle(req, next)));
```

The default key uses the TCP peer address. `rf::Application::serve` supplies
`ConnectInfo<SocketAddr>`. When serving Axum directly, use
`router.into_make_service_with_connect_info::<std::net::SocketAddr>()`.
Without peer information all requests share the same fallback bucket.

Only use `with_trusted_proxies` with the explicit IP addresses of proxies
you control. Each proxy must replace an untrusted `X-Forwarded-For` header
or append its own peer. The middleware walks the chain from the transport
peer toward the first untrusted address. Forwarded headers have no effect
on a direct request from an untrusted address. For a user-based quota,
install authentication first and supply `with_key_extractor`.

The default behavior on a backend error is to log it and continue. On
sensitive endpoints use `fail_closed()` to return 503. A denied request
returns 429. See the [middleware](src/middleware.rs) and the
[Redis integration job](../../.github/workflows/ci.yml).

Run `cargo test --locked -p rf-ratelimit` for the local checks. Set
`RF_RATELIMIT_TEST_REDIS_URL` to an isolated test database and run
`cargo test --locked -p rf-ratelimit --features redis-backend -- --include-ignored`
for the Redis checks.

Enable `redis-cluster` for `RedisRateLimiter::connect_cluster(&seeds, config)`.
Each check and counter update is a single script on the key's primary. Keep
rate-limit keys on a dedicated Redis instance or choose a deployment policy
that protects counters from eviction. Redis can lose recently acknowledged
updates during failover if replication was incomplete. The middleware's
existing backend-failure policy still governs unavailable Redis requests.


## TLS transport

The Redis rate limiter accepts `rediss://` with verified TLS 1.3 and
pure ML-KEM768. Use the platform trust store or `SSL_CERT_FILE` for private
roots. Cluster seeds must select the same transport mode. Plain Redis is
available on local loopback URLs.

Use `rf_ratelimit::attempt(&limiter, key, action)` to protect application work
outside HTTP middleware. Admission uses the backend's atomic `check` before
running the callback. Denied callbacks are skipped, and an admitted callback
consumes one attempt even if its own work returns an error.
