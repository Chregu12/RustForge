# rf-cache: Advanced Caching for RustForge

Production-ready caching with multiple backends and advanced features.

## Features

- **Multiple Backends**: Memory (development) and Redis (production)
- **Distributed Caching**: Redis backend supports multiple instances
- **Cache Tags**: Group related cache entries
- **Tag Invalidation**: Flush all entries with specific tags
- **Stampede Prevention**: Built-in locking to prevent cache stampedes
- **TTL Support**: Time-to-live for automatic expiration
- **Remember Pattern**: Laravel-style cache-or-compute pattern
- **Type-Safe**: Generic types with serde serialization

## Installation

```toml
[dependencies]
rf-cache = "0.2.0"

# For Redis backend (production)
rf-cache = { version = "0.2.0", features = ["redis-backend"] }
```

## Quick Start

### Memory Backend (Development)

```rust
use rf_cache::{MemoryCache, Cache};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cache = MemoryCache::new();

    // Set value
    cache.set("key", &"value", Duration::from_secs(60)).await?;

    // Get value
    let value: Option<String> = cache.get("key").await?;
    println!("Cached value: {:?}", value);

    // Delete value
    cache.delete("key").await?;

    Ok(())
}
```

### Redis Backend (Production)

Enable the `redis-tls` feature for a server reached over TLS. Pass a
`rediss://` URL to `RedisCache::new` and `RedisPubSub::new`. Both the
connection pool and the separate subscription connections verify the
certificate and hostname. Install private roots in the platform trust
store. RustForge rejects the `#insecure` mode. The `redis://` examples
below use an isolated local server.

```rust
use rf_cache::{RedisCache, Cache};
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create Redis cache
    let cache = RedisCache::new("redis://localhost:6379", "myapp").await?;

    // Or use config builder
    let cache = CacheConfig::redis("redis://localhost:6379", "myapp")
        .build()
        .await?;

    // Basic operations
    cache.set("user:123", &"John Doe", Duration::from_secs(3600)).await?;
    let name: Option<String> = cache.get("user:123").await?;

    Ok(())
}
```

### Named Redis stores from the Cache facade

Enable `redis-backend` to use Redis. The `redis-tls` feature remains a compatible alias. Register each store once during application boot. Registration checks connectivity before making the store available. Static calls on `CacheFacade` continue to use the in-memory cache.

```rust,no_run
use rf_cache::{CacheError, CacheFacade as Cache};
use std::time::Duration;

fn configure_cache(redis_url: &str) -> Result<(), CacheError> {
    Cache::register_redis_store("sessions", redis_url, "myapp-production")?;
    Cache::register_redis_store("reports", redis_url, "myapp-production")?;
    let sessions = Cache::store("sessions")?;
    sessions.put("user:123", vec!["editor"], 60)?;
    sessions.touch("user:123", Duration::from_secs(120))?;
    let roles = sessions.get::<Vec<String>>("user:123")?;
    assert_eq!(roles, Some(vec!["editor".into()]));
    Ok(())
}
```

Store names use ASCII letters, numbers, hyphens or underscores. Use the same name, namespace, and Redis database on every application replica that should share a store. Names are case-sensitive. Different names produce separate Redis prefixes even when they share a namespace and database. `store.redis_prefix()` gives an independent async `RedisCache` client the prefix it needs to access the same data.

The named handle supports typed `get` and `put`, `has`, `forget`, `touch`, scoped `flush`, and atomic `add` and `pull`. `pull` consumes the Redis value before decoding it. Flush scans and deletes keys under the selected prefix. Allow Redis ACL access to `SCAN` and `DEL` for flush, and script commands for atomic pull. Unknown or duplicate store names and Redis failures return errors. Connections and operations have a five-second deadline, and the synchronous calls block the calling thread.

## Memoize reads for a request or job

`rf::Application` opens a scope for each HTTP handler. The queue worker
opens a new scope for each attempt, including retries. Each job dispatched
after a response also gets a fresh scope. Read through `rf::Cache::memo()`
or use `rf::Cache::memo_async()` with the `rf::CacheBackend` trait in scope.
Subsequent reads share the result, including a missing key.

With a custom server or worker, use `with_memo_scope` around the work.

```rust
use rf_cache::{with_memo_scope, Cache, CacheError, CacheFacade};

async fn feature_flags() -> Result<Option<Vec<String>>, CacheError> {
    with_memo_scope(async {
        let memo = CacheFacade::memo_async()?;
        memo.get("feature-flags").await
    }).await
}
```

For a standalone Axum router, wrap `next.run(request)` in the middleware.
The handler scope ends when the handler returns its response. A streaming
body polled later needs to carry its data or open its own scope.
For synchronous work use
`with_memo_scope_sync(|| ...)` and the blocking `CacheFacade::memo()` handle.
The async and blocking handles share the same memo in that scope. With named
Redis stores, use `CacheFacade::store("reports")?.memo_async()` or
`CacheFacade::store("reports")?.memo()` to memoize the selected store.

Writes through a memo handle discard the affected memo entry and delegate to
the store. This includes operations such as `remember`, `touch`, and
`increment`. Flushing a memo handle discards that store's entire memo and
flushes the underlying store. The next read loads from the backend. Direct
store writes, external writes, or backend TTL expiry do not change a value
already memoized during the same execution. Backend read errors are
propagated. Concurrent cold reads may overlap. An older read cannot refill an
entry invalidated by a memo mutation.

Scopes start empty, including nested scopes. Tokio tasks created with
`spawn` do not inherit the scope. Await concurrent work in the current task
when it should share the memo. A handle used outside its originating scope
returns an error. The async adapter does not block a Tokio executor worker.
Its backend work runs through the existing blocking facade on Tokio's
blocking pool.

See [Laravel 13 cache memoization](https://laravel.com/docs/13.x/cache#cache-memoization).

## Configuration

### Using Config Builder

```rust
use rf_cache::CacheConfigBuilder;

let cache = CacheConfigBuilder::new()
    .backend("redis")
    .redis_url("redis://localhost:6379")
    .prefix("myapp")
    .build()
    .await?;
```

### From Environment Variables

```rust
use rf_cache::CacheConfig;

// Reads from REDIS_URL and CACHE_PREFIX env vars
let cache = CacheConfig::redis_from_env().build().await?;
```

Environment variables:
- `REDIS_URL`: Redis connection URL (default: "redis://localhost:6379")
- `CACHE_PREFIX`: Cache key prefix (default: "cache")

## Core Features

### Basic Operations

```rust
use rf_cache::{Cache, MemoryCache};
use std::time::Duration;

let cache = MemoryCache::new();

// Set with TTL
cache.set("key", &"value", Duration::from_secs(60)).await?;

// Get
let value: Option<String> = cache.get("key").await?;

// Exists
if cache.exists("key").await? {
    println!("Key exists!");
}

// Delete
cache.delete("key").await?;

// Flush all
cache.flush().await?;
```

### Cache Tags

Group related cache entries:

```rust
// Set with tags
cache.tags(&["users", "user:123"])
    .set("user:123:profile", &user_data, Duration::from_secs(3600))
    .await?;

cache.tags(&["users", "user:456"])
    .set("user:456:profile", &user_data, Duration::from_secs(3600))
    .await?;

// Invalidate all entries with "users" tag
cache.tags(&["users"]).flush().await?;
```

### Remember Pattern

Cache-or-compute pattern:

```rust
// If cached, return from cache
// If not cached, compute and cache
let user: User = cache.remember(
    "user:123",
    Duration::from_secs(3600),
    || async {
        // Expensive computation
        let user = fetch_user_from_db(123).await?;
        Ok(user)
    }
).await?;
```

### Stampede Prevention

Prevent cache stampede with distributed locks:

```rust
let cache = RedisCache::new("redis://localhost", "myapp").await?;

// Only one process will compute the value
// Others will wait and use the computed result
let value = cache.remember_with_lock(
    "expensive_computation",
    Duration::from_secs(3600),
    || async {
        // This will only run once, even with concurrent requests
        expensive_computation().await
    }
).await?;
```

## Advanced Features

### Complex Data Types

Cache any serializable type:

```rust
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize)]
struct User {
    id: u64,
    name: String,
    email: String,
    preferences: Vec<String>,
}

let user = User {
    id: 123,
    name: "John Doe".to_string(),
    email: "john@example.com".to_string(),
    preferences: vec!["dark_mode".to_string()],
};

// Cache complex type
cache.set("user:123", &user, Duration::from_secs(3600)).await?;

// Retrieve complex type
let cached_user: Option<User> = cache.get("user:123").await?;
```

### Multiple Tags

Invalidate by multiple tags:

```rust
// Cache with multiple tags
cache.tags(&["users", "premium", "verified"])
    .set("user:123", &user_data, Duration::from_secs(3600))
    .await?;

// Invalidate all premium users
cache.tags(&["premium"]).flush().await?;

// Invalidate all verified users
cache.tags(&["verified"]).flush().await?;
```

### Cache Hierarchies

Build cache key hierarchies:

```rust
// User profile cache
cache.set("user:123:profile", &profile, Duration::from_secs(3600)).await?;

// User settings cache
cache.set("user:123:settings", &settings, Duration::from_secs(3600)).await?;

// User posts cache
cache.set("user:123:posts", &posts, Duration::from_secs(600)).await?;

// Invalidate all user data
cache.tags(&["user:123"]).flush().await?;
```

## Redis Backend Features

### Distributed Caching

Share cache across multiple instances:

```rust
// Instance 1
let cache1 = RedisCache::new("redis://localhost", "myapp").await?;
cache1.set("shared_key", &"value", Duration::from_secs(60)).await?;

// Instance 2 (different process/machine)
let cache2 = RedisCache::new("redis://localhost", "myapp").await?;
let value: Option<String> = cache2.get("shared_key").await?;
// Returns: Some("value")
```

### Persistence

Cache data persists in Redis:

```rust
// Set value
cache.set("key", &"value", Duration::from_secs(3600)).await?;

// Application restarts...

// Value is still there
let value: Option<String> = cache.get("key").await?;
```

### Atomic Operations

Stampede prevention uses atomic Redis operations:

```rust
// Multiple processes trying to cache same key
// Only one will compute, others will wait
let cache = RedisCache::new("redis://localhost", "myapp").await?;

// Process 1, 2, 3... all call this simultaneously
let value = cache.remember_with_lock(
    "key",
    Duration::from_secs(60),
    || async {
        // Only executed once
        expensive_operation().await
    }
).await?;
```

## Performance

Redis backend performance:

- **Throughput**: 100,000+ ops/sec
- **Latency**: <1ms per operation
- **Persistence**: Optional (configure Redis)
- **Distributed**: Yes

Memory backend performance:

- **Throughput**: 1,000,000+ ops/sec
- **Latency**: <0.001ms per operation
- **Persistence**: No
- **Distributed**: No

## Examples

### User Profile Caching

```rust
use rf_cache::{Cache, CacheConfig};
use serde::{Serialize, Deserialize};

#[derive(Serialize, Deserialize)]
struct UserProfile {
    id: u64,
    name: String,
    email: String,
    avatar_url: String,
}

async fn get_user_profile(
    cache: &impl Cache,
    user_id: u64,
) -> Result<UserProfile, Box<dyn std::error::Error>> {
    let cache_key = format!("user:{}:profile", user_id);

    // Try cache first
    if let Some(profile) = cache.get(&cache_key).await? {
        return Ok(profile);
    }

    // Fetch from database
    let profile = fetch_from_db(user_id).await?;

    // Cache for 1 hour
    cache.set(&cache_key, &profile, Duration::from_secs(3600)).await?;

    Ok(profile)
}
```

### API Response Caching

```rust
async fn get_weather(
    cache: &impl Cache,
    city: &str,
) -> Result<WeatherData, Box<dyn std::error::Error>> {
    let cache_key = format!("weather:{}", city);

    cache.remember(
        &cache_key,
        Duration::from_secs(600), // Cache for 10 minutes
        || async {
            // Fetch from external API
            let response = reqwest::get(&format!(
                "https://api.weather.com/{}",
                city
            )).await?;

            let data: WeatherData = response.json().await?;
            Ok(data)
        }
    ).await
}
```

### Multi-Level Cache Invalidation

```rust
async fn update_user(
    cache: &RedisCache,
    user_id: u64,
    updates: UserUpdates,
) -> Result<(), Box<dyn std::error::Error>> {
    // Update database
    db.update_user(user_id, updates).await?;

    // Invalidate all user-related caches
    cache.tags(&[
        &format!("user:{}", user_id),
        "users",
        "user_list",
    ]).flush().await?;

    Ok(())
}
```

### Rate Limiting with Cache

```rust
async fn check_rate_limit(
    cache: &impl Cache,
    user_id: u64,
) -> Result<bool, Box<dyn std::error::Error>> {
    let key = format!("rate_limit:user:{}", user_id);

    let count: Option<u32> = cache.get(&key).await?;

    if let Some(count) = count {
        if count >= 100 {
            return Ok(false); // Rate limit exceeded
        }

        cache.set(&key, &(count + 1), Duration::from_secs(3600)).await?;
    } else {
        cache.set(&key, &1u32, Duration::from_secs(3600)).await?;
    }

    Ok(true)
}
```

## Testing

### Unit Tests

```rust
#[tokio::test]
async fn test_cache_operations() {
    let cache = MemoryCache::new();

    cache.set("key", &"value", Duration::from_secs(60)).await.unwrap();

    let value: Option<String> = cache.get("key").await.unwrap();
    assert_eq!(value, Some("value".to_string()));

    cache.delete("key").await.unwrap();

    let value: Option<String> = cache.get("key").await.unwrap();
    assert_eq!(value, None);
}
```

### Integration Tests (Redis)

```rust
#[tokio::test]
#[ignore] // Requires Redis
async fn test_distributed_cache() {
    let cache1 = RedisCache::new("redis://localhost", "test").await.unwrap();
    let cache2 = RedisCache::new("redis://localhost", "test").await.unwrap();

    // Set in cache1
    cache1.set("shared", &"value", Duration::from_secs(60)).await.unwrap();

    // Get from cache2
    let value: Option<String> = cache2.get("shared").await.unwrap();
    assert_eq!(value, Some("value".to_string()));
}
```

Run the Redis tests using a disposable backend and set `RF_CACHE_TEST_REDIS_URL` to its URL.

```bash
cargo test --locked -p rf-cache --features redis-backend --lib -- --include-ignored
cargo test --locked -p rf-cache --features redis-backend --test named_redis_stores -- --ignored
```

## Comparison: Memory vs Redis

| Feature | Memory Backend | Redis Backend |
|---------|---------------|---------------|
| **Use Case** | Development, Testing | Production |
| **Persistence** | No | Yes (optional) |
| **Distributed** | No | Yes |
| **Performance** | Very High (1M+ ops/sec) | High (100K+ ops/sec) |
| **Stampede Prevention** | Local locks | Distributed locks |
| **Setup** | None | Requires Redis |
| **Configuration** | `MemoryCache::new()` | `RedisCache::new(url, prefix)` |

## Best Practices

### 1. Use Redis in Production

Always use Redis backend in production:

```rust
let cache = if cfg!(debug_assertions) {
    CacheConfig::memory().build().await?
} else {
    CacheConfig::redis_from_env().build().await?
};
```

### 2. Set Appropriate TTLs

Choose TTL based on data volatility:

```rust
// Static data: long TTL
cache.set("config", &config, Duration::from_secs(86400)).await?; // 24 hours

// User data: medium TTL
cache.set("user:123", &user, Duration::from_secs(3600)).await?; // 1 hour

// Dynamic data: short TTL
cache.set("stats", &stats, Duration::from_secs(60)).await?; // 1 minute
```

### 3. Use Tags for Related Data

Group related cache entries:

```rust
// Tag by entity type and ID
cache.tags(&["users", &format!("user:{}", user_id)])
    .set(&key, &value, ttl)
    .await?;

// Invalidate all user-related caches
cache.tags(&[&format!("user:{}", user_id)]).flush().await?;
```

### 4. Prevent Cache Stampedes

Use `remember_with_lock` for expensive operations:

```rust
// Good: Uses lock
let value = cache.remember_with_lock(key, ttl, || async {
    expensive_operation().await
}).await?;

// Bad: No stampede prevention
if let Some(value) = cache.get(key).await? {
    return value;
}
let value = expensive_operation().await?;
cache.set(key, &value, ttl).await?;
```

### 5. Handle Cache Failures Gracefully

Always have fallback logic:

```rust
let value = match cache.get("key").await {
    Ok(Some(value)) => value,
    Ok(None) | Err(_) => {
        // Fallback to database
        fetch_from_db().await?
    }
};
```

## License

MIT OR Apache-2.0

## Failover and bounded local caches

Use `FailoverCache::new(("redis", primary), ("memory", fallback), timeout)`
with cache handles that implement the `Cache` trait. `RedisCache::connect_lazy`
lets the application start with its primary unavailable. Each attempt has a
deadline and `subscribe` reports which operation failed over. A primary cache
miss is authoritative. Values placed on the fallback during an outage remain
there after failback, and a timed-out write can have taken effect on both
backends. Use rebuildable data with independent stores. Distributed locks and
security limits require a shared authoritative backend.

`MemoryCache::with_capacity` applies a maximum entry count. A new entry evicts
expired values first, then the least recently used value. The cache cleans its
associated tags as entries are removed. The default constructor preserves an
unbounded entry count and ordinary expiration.

## Redis Cluster

Enable `redis-cluster` and use `RedisCache::connect_cluster(&seeds, namespace)`.
All keys for one namespace share a slot so its tags and locks remain colocated.
Different namespaces may be routed to different shards. The client reads from
the current primary. It re-routes when the cluster promotes a replica. The
namespace flush scans the current primary. Avoid running flushes during an
active slot migration, and keep Redis replication, persistence and eviction
policies under deployment control.

```sh
bash crates/rf-cache/tests/fixtures/redis-cluster.sh cargo test --locked \
  -p rf-cache -p rf-ratelimit --features redis-cluster \
  --test cluster --test redis_cluster -- --ignored
```

The fixture runs six disposable Redis processes on loopback. It verifies
replica lag, a primary promotion, and shared rate limits over the actual Redis
Cluster protocol. The standalone failover/eviction check accepts the address
of a separate disposable Redis instance using `RF_CACHE_FAILOVER_TEST_ADDR`.


Redis TLS uses a verified TLS 1.3 connection with pure ML-KEM768. Supply
`rediss://` and a CA from the platform trust store or `SSL_CERT_FILE`. An
explicit `redis://` URL is reserved for loopback services. Cluster seeds use
one transport mode throughout the deployment.

## Memcached transport

The `memcached` feature accepts explicit loopback endpoints such as
`memcache://127.0.0.1:11211`, or `memcache+unix:///run/memcached.sock` on Unix.
The upstream Memcached driver's TLS connector cannot restrict key agreement to
pure ML-KEM, so RustForge rejects `memcache+tls://` and remote plaintext URLs
before opening a connection.

For remote Memcached, point the driver at a local TCP sidecar that verifies the
upstream certificate and hostname and connects using TLS 1.3 with only pure
ML-KEM768 enabled. Bind its downstream listener to loopback and connect its
upstream to a server or TLS terminator that supports that same group. Configure
each Memcached server as a distinct sidecar listener when using client-side
sharding. The application-to-sidecar leg is explicitly local plaintext. For an
OpenSSL 3.5 or newer deployment, the TLS policy can be verified independently
with `openssl s_client -tls1_3 -groups MLKEM768 -verify_return_error
-verify_hostname <upstream-host> -CAfile <ca.pem> -connect <upstream-host>:11211`.
