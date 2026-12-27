# Rate limiting

The `rf-ratelimit` crate counts accepted requests in a sliding window for
each key. Choose the key, storage and behavior on failure before applying
a limit to a route.

## Configure a limit

1. Choose a [`RateLimitConfig`](../../crates/rf-ratelimit/src/config.rs).
   `RateLimitConfig::per_minute(60)` allows 60 accepted requests per key
   in a minute. `per_second`, `per_hour` and `custom` set other windows.
   Use `with_prefix` to separate independent quotas in shared storage.
2. Share a limiter across requests. The
   [`RateLimiter` trait](../../crates/rf-ratelimit/src/limiter.rs) exposes
   `check` to decide and record an allowed request, `info` to inspect
   remaining quota and `reset` to clear one key.
3. For Axum, `RateLimitLayer::new` takes an `Arc<dyn RateLimiter>`.
   Use `axum::middleware::from_fn` to call `layer.clone().handle(req, next)`
   on the selected routes. The [middleware](../../crates/rf-ratelimit/src/middleware.rs)
   cannot be passed directly to `Router::layer`.

## Choose a trusted key

The default extractor uses the first nonempty value it finds in this order.

1. The leftmost entry in `X-Forwarded-For`.
2. `X-Real-IP`.
3. The peer IP from Axum's `ConnectInfo<SocketAddr>` extension.
4. A shared `unknown` key, with a warning.

The extractor does not verify the proxy. At the ingress, overwrite
client-supplied forwarding headers and restrict direct access to the app.
See [MDN on trusted forwarding headers](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/X-Forwarded-For).

For signed-in users, run the [authentication guard](AUTHORIZATION.md)
first and use `with_key_extractor` to derive a key from the verified
identity. Keep raw tokens out of keys. The limiters can log keys at debug
level.

## Interpret the response

The middleware adds `X-RateLimit-Limit`, `X-RateLimit-Remaining` and
`X-RateLimit-Reset` after a successful check. An over-limit request gets
HTTP 429 with a JSON body and, when supplied by the limiter, `Retry-After`
in seconds. The built-in backends report the full window as the retry
delay. The first available slot can occur earlier.

**A backend error allows the request through.** The handler logs the error
and runs the next service. If an operation must stop when quota cannot be
checked, handle the `RateLimiter::check` error explicitly in your application.

## Storage and tests

- [`MemoryRateLimiter`](../../crates/rf-ratelimit/src/memory.rs) keeps keys
  in one process. A restart clears them. The
  [integration test](../../tests/probe-sweep/tests/rate_limiting.rs)
  shows the first denied request and reset. Unit tests also cover separate
  keys and repeated `info` calls without consuming quota.
- [`RedisRateLimiter`](../../crates/rf-ratelimit/src/redis.rs) requires the
  `redis-backend` feature. Replicas can share keys. Counting and inserting
  are separate operations, and entries use millisecond timestamps as
  members. Concurrent requests can be undercounted. Avoid relying on this
  backend for a strict distributed quota. Redis tests return early when
  the service is unavailable.
- [Middleware tests](../../crates/rf-ratelimit/src/middleware.rs) cover
  key extraction, response headers and JSON errors. Test the actual
  ingress settings, two independent clients and backend outages before
  deployment.
