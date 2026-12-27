# rf-broadcast

rf uroadcast for RustForge

## Overview

This crate is part of the RustForge framework, providing essential functionality for building modern web applications in Rust.

## Features

- Type-safe and performant
- Async/await support with Tokio
- Seamless integration with other RustForge components
- Production-ready implementations

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
rf-broadcast = { path = "../rf-broadcast" }
```

## Usage

```rust
use rf-broadcast::*;

// Example usage here
```

## WebSockets across Redis-backed instances

Enable the `redis-backend` feature and mount `authenticated_redis_websocket_router`
with a `RedisBroadcaster`, a `WebSocketAuth` implementation, and a
`ChannelAuthorizer` implementation. It serves `/ws` and checks the bearer token
before upgrading the connection. The policy is applied before adding each
subscription.

Use the same Redis service and channel names on publishers and WebSocket
instances. For example, construct `Channel::new("private-orders")` when
publishing to WebSocket clients subscribed to `private-orders`. Call
`Broadcaster::presence` on a presence channel to obtain its current users,
deduplicated across their open connections.

The router uses one Redis Pub/Sub connection to receive events for its local
clients. Clients reconnect and resynchronize if that connection goes down.
Redis Pub/Sub delivers live events without replay.

### Membership expiry and upgrades

WebSocket subscriptions use a 60-second Redis lease by default. The router
renews leases for its active connections every third of the interval. A normal
socket disconnect removes its memberships immediately. If the app process
stops, its remaining memberships become invisible after their leases expire.
Abandoned channel keys expire in Redis even when the application never reads
them again. Set a different interval with
`RedisBroadcaster::with_websocket_lease_timeout` if the application needs a
longer allowance for scheduling or Redis delays.

Pub/Sub topics and event payloads keep their v2 format. Existing
`broadcast:v2:subscriptions:*` records remain readable, and direct
`Broadcaster::subscribe` calls retain their explicit lifecycle. Upgraded readers
also see the new WebSocket lease records. Upgrade the instances that read
presence together with the WebSocket routers, since older readers see only
the earlier subscription hashes. Let existing sockets on old routers
disconnect before retiring those routers. Registrations already left behind
in the old hashes have no expiry and need explicit removal by connection ID.

Redis ACLs for WebSocket routers and presence readers must permit the v2 lease
keys and Redis scripts. The leases use sorted sets, hashes, and key expiration.

Run the Redis/WebSocket checks with a disposable Redis service:

```sh
RF_BROADCAST_TEST_REDIS_URL=redis://127.0.0.1:6379 \
  cargo test -p rf-broadcast --features redis-backend --test websocket_http -- --include-ignored
```

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-broadcast --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Pusher Channels and self-hosted Reverb protocol

Enable `pusher` for `PusherBroadcaster` and the Axum router in `reverb`.
`PusherBroadcaster` can publish to hosted Pusher Channels, Laravel Reverb,
or the RustForge Reverb router. Configure the service's app ID, key and secret,
and opt into a custom host for a self-hosted endpoint. Use HTTPS in production.

The router serves the Pusher v7 WebSocket at `/app/{key}`, accepts signed
single and batched events under `/apps/{app}/events` and
`/apps/{app}/batch_events`, and provides signed occupancy and presence-user
queries. It supports separate application keys on one listener, explicit
browser origin allowlists, channel authorization, public/private/presence joins,
member events across a user's sessions, and optional client events.
`ReverbApp::disconnect_clients` asks current clients to reauthenticate on a new
socket.

Mount `reverb_auth_router` for bearer authentication, or call
`ReverbApp::authorize` from your session-authenticated route after evaluating
a channel policy. That route signs the authenticated user identity. Clients
send the signed auth result and preserve the exact `channel_data` bytes.
Set origin allowlists and connection limits for each app, and terminate TLS
at your trusted ingress with the pure ML-KEM profile. Exact origins include
scheme and port. A bare hostname such as `app.example.com` accepts HTTPS
origins on that hostname. The `*` entry accepts HTTPS origins. For a local
browser over HTTP, explicitly configure the full loopback origin including
its port. Native clients may omit the Origin header. Duplicate headers, opaque
origins and values containing paths are rejected.
[Reverb origin configuration](https://laravel.com/docs/13.x/reverb#allowed-origins)

### Multi-node RustForge Reverb

Enable `pusher,redis-backend` and create each app with
`ReverbApp::with_redis(config, ReverbRedisConfig::direct(redis_url)).await`.
Mount the same app ID, key, secret, policies, and lease duration on each node.
Use `publish_async` for in-process publishing through the selected backplane.
Redis supplies live fan-out and the shared socket and presence indexes, including the app-wide socket
limit. Presence
users with multiple sockets are counted once across nodes. A dead node's
memberships expire after the configured lease, which defaults to 30 seconds.
The WebSocket service asks clients to reconnect and reauthorize when its Redis
subscription or primary is lost.

Enable `redis-sentinel` and configure `ReverbRedisSource::Sentinel` with the
Sentinel endpoints and monitored service for primary promotion. Redis
asynchronous replication can lose its latest writes during a promotion, and
Pub/Sub provides live delivery with no replay. Rejoining clients obtain a fresh
presence snapshot. Direct mode takes a writable primary endpoint.

Scope Redis credentials and ACLs to the app's prefix
`rf-reverb:v1:{app_id}:{key}:`, its event and probe topics, and the Redis
commands used for role validation, subscriptions and leases. Scale tests use
two independent Rust server processes per scenario.

```sh
bash crates/rf-broadcast/tests/fixtures/reverb-redis.sh
```

### Pusher REST and encrypted private channels

`PusherBroadcaster::channel_list` queries occupied channels with optional name
prefix and count attributes. `channel_info` returns occupancy and counts
advertised by the endpoint, and `Broadcaster::presence` reads provider-side
presence identities. `connection_count` uses the Reverb aggregate endpoint.
Socket IDs and subscription checks use the signed RustForge
`/apps/{app}/channels/{channel}/sockets` extension. Ordinary hosted Pusher and
upstream Reverb will return an error for that extension. Membership changes go
through the WebSocket subscriptions.

Enable `encrypted-channels` with `pusher` to publish to
`private-encrypted-*` channels. Give the trusted publisher a base64-encoded
32-byte application key with `PusherBroadcaster::with_encryption_key`, and
supply the same key to the Reverb authorization configuration through
`EncryptedChannelsKey::from_base64`. Use TLS for the authorization endpoint.
It returns only the authorized channel's shared secret. Subscribers receive a
Pusher-compatible XSalsa20-Poly1305 SecretBox payload. Send each encrypted event
to one channel, and use ordinary private or presence channels for whispers.

See [the Echo interoperability tests](../../extensions/rf-echo/README.md)
for the official JavaScript client and upstream PHP Reverb fixtures.


## TLS transport

The built-in Pusher REST transport uses verified TLS 1.3 with pure ML-KEM768.
For self-hosted Reverb with private trust roots, use
`PusherBroadcaster::with_private_roots`. TLS connections to the Redis
backplane use the same group. Redis Sentinel TLS deployments configure
verified TLS for both discovery and primary connections. Plain HTTP and
Redis URLs are available for local loopback fixtures.
