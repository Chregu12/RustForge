# WebSockets

The [`rf-api::websocket` module](../../extensions/rf-api/src/websocket/mod.rs)
provides an Axum router with `GET /ws` and `GET /ws/{channel}`. Merge
`websocket_routes()` into an Axum router with the application's
`rf_api::AppState`. The [handler](../../extensions/rf-api/src/websocket/handler.rs)
handles the upgrade and defines which client messages it accepts.

The [connection manager](../../extensions/rf-api/src/websocket/manager.rs)
tracks connections and channel membership in the server process. The
[chat example](../../extensions/rf-api/src/websocket/examples/chat.rs)
uses channel messages. The
[live updates example](../../extensions/rf-api/src/websocket/examples/live_updates.rs)
broadcasts resource changes. Apply your application's authentication and
channel authorization before accepting an upgrade or joining a private channel.

The [Redis broadcaster](../../crates/rf-broadcast/src/redis.rs) is a separate
backend for publishing application events through Redis. Its Rust tests
require an isolated Redis URL for live checks. See the
[service test harness](../../scripts/check-service-tests.py).
