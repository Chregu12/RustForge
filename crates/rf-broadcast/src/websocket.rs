//! WebSocket integration for broadcasting

use crate::{BroadcastError, Channel, ChannelAuthorizer, MemoryBroadcaster, WebSocketAuth};
#[cfg(feature = "redis-backend")]
use crate::{Broadcaster, RedisBroadcaster};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::Response,
    routing::get,
    Router,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::watch;

/// WebSocket state
#[derive(Clone)]
pub struct WsState {
    pub broadcaster: Arc<MemoryBroadcaster>,
}

/// WebSocket message types
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WsMessage {
    #[serde(rename = "subscribe")]
    Subscribe { channel: String },

    #[serde(rename = "unsubscribe")]
    Unsubscribe { channel: String },

    #[serde(rename = "event")]
    Event {
        channel: String,
        event: String,
        data: serde_json::Value,
    },

    #[serde(rename = "subscribed")]
    Subscribed { channel: String },

    #[serde(rename = "unsubscribed")]
    Unsubscribed { channel: String },

    #[serde(rename = "error")]
    Error { message: String },
}

const MAX_SUBSCRIPTIONS: usize = 128;
const MAX_CHANNEL_BYTES: usize = 200;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);

struct Identity {
    user_id: String,
    authorizer: Arc<dyn ChannelAuthorizer>,
}

#[derive(Clone)]
struct SocketBackend {
    local: Arc<MemoryBroadcaster>,
    #[cfg(feature = "redis-backend")]
    redis: Option<Arc<RedisSocketBackend>>,
}

impl From<Arc<MemoryBroadcaster>> for SocketBackend {
    fn from(local: Arc<MemoryBroadcaster>) -> Self {
        Self {
            local,
            #[cfg(feature = "redis-backend")]
            redis: None,
        }
    }
}

impl SocketBackend {
    fn availability(&self) -> Option<watch::Receiver<bool>> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = &self.redis {
            return Some(redis.available.clone());
        }
        None
    }

    async fn subscribe(
        &self,
        channel: &Channel,
        id: String,
        user_id: Option<String>,
    ) -> Result<(), BroadcastError> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = &self.redis {
            tokio::time::timeout(
                SOCKET_TIMEOUT,
                redis.broadcaster.subscribe_websocket(
                    channel,
                    &id,
                    user_id.as_ref().ok_or_else(|| {
                        BroadcastError::AuthorizationFailed("WebSocket requires a user ID".into())
                    })?,
                ),
            )
            .await
            .map_err(|_| BroadcastError::BackendError("Redis subscription timed out".into()))??;
        }
        self.local.subscribe_now(channel, id, user_id)
    }

    async fn unsubscribe(&self, channel: &Channel, id: &String) -> Result<(), BroadcastError> {
        self.local.unsubscribe_now(channel, id)?;
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = &self.redis {
            tokio::time::timeout(SOCKET_TIMEOUT, redis.broadcaster.unsubscribe(channel, id))
                .await
                .map_err(|_| {
                    BroadcastError::BackendError("Redis unsubscription timed out".into())
                })??;
        }
        Ok(())
    }
}

#[cfg(feature = "redis-backend")]
struct RedisSocketBackend {
    broadcaster: Arc<RedisBroadcaster>,
    available: watch::Receiver<bool>,
    forwarder: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "redis-backend")]
impl Drop for RedisSocketBackend {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

/// Mount a bearer-authenticated WebSocket endpoint backed by Redis Pub/Sub.
///
/// Use the same Redis server for the endpoint and event publishers. This router
/// opens one Pub/Sub connection and tracks its connected clients in Redis. The
/// channel policy is checked before each subscription.
/// A Pub/Sub disconnect closes local sockets so clients can reconnect and
/// resynchronize once the router has re-established the Redis subscription.
#[cfg(feature = "redis-backend")]
pub async fn authenticated_redis_websocket_router(
    broadcaster: Arc<RedisBroadcaster>,
    auth: Arc<dyn WebSocketAuth>,
    authorizer: Arc<dyn ChannelAuthorizer>,
) -> Result<Router, BroadcastError> {
    let open = |broadcaster: Arc<RedisBroadcaster>| async move {
        tokio::time::timeout(SOCKET_TIMEOUT, broadcaster.listen_for_websockets())
            .await
            .map_err(|_| BroadcastError::BackendError("Redis event stream timed out".into()))?
    };

    let mut source = open(broadcaster.clone()).await?;
    let local = Arc::new(MemoryBroadcaster::new());
    let (available, health) = watch::channel(true);
    let redis_source = broadcaster.clone();
    let heartbeat_interval = broadcaster.websocket_lease_timeout() / 3;
    let local_delivery = local.clone();
    let forwarder = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval(heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            loop {
                tokio::select! {
                    result = source.next() => {
                        let Some(event) = result else { break };
                        let result = event.and_then(|(channel, event)| {
                            if local_delivery.has_connections(&channel) {
                                local_delivery.broadcast_now(&channel, &event)?;
                            }
                            Ok(())
                        });
                        if let Err(error) = result {
                            tracing::warn!(%error, "Could not forward Redis broadcast event");
                        }
                    }
                    _ = heartbeat.tick() => {
                        let active = local_delivery.active_subscriptions();
                        let renewed = tokio::time::timeout(
                            SOCKET_TIMEOUT,
                            redis_source.renew_websocket_subscriptions(&active),
                        ).await;
                        match renewed {
                            Ok(Ok(missing)) => {
                                // A normal close can race with the snapshot. A
                                // lost lease for an open socket requires resync.
                                if missing.iter().any(|(channel, id)| {
                                    local_delivery.is_subscribed_now(channel, id).unwrap_or(false)
                                }) {
                                    tracing::warn!("Redis socket subscription expired before renewal");
                                    break;
                                }
                            }
                            other => {
                                tracing::warn!(?other, "Could not renew Redis socket subscriptions");
                                break;
                            }
                        }
                    }
                }
            }

            available.send_replace(false);
            source = loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                match open(redis_source.clone()).await {
                    Ok(source) => break source,
                    Err(error) => {
                        tracing::warn!(%error, "Could not reconnect Redis broadcast subscriber")
                    }
                }
            };
            heartbeat.reset();
            available.send_replace(true);
        }
    });
    let backend = SocketBackend {
        local,
        redis: Some(Arc::new(RedisSocketBackend {
            broadcaster,
            available: health,
            forwarder,
        })),
    };
    Ok(authenticated_router(backend, auth, authorizer))
}

/// Mount a bearer-authenticated WebSocket endpoint at `/ws`. Authentication
/// runs before the HTTP upgrade. The policy checks each requested channel,
/// including public channels. Tokens are accepted only via the request header.
pub fn authenticated_websocket_router(
    broadcaster: Arc<MemoryBroadcaster>,
    auth: Arc<dyn WebSocketAuth>,
    authorizer: Arc<dyn ChannelAuthorizer>,
) -> Router {
    authenticated_router(broadcaster.into(), auth, authorizer)
}

fn authenticated_router(
    broadcaster: SocketBackend,
    auth: Arc<dyn WebSocketAuth>,
    authorizer: Arc<dyn ChannelAuthorizer>,
) -> Router {
    Router::new().route(
        "/ws",
        get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
            let broadcaster = broadcaster.clone();
            let auth = auth.clone();
            let authorizer = authorizer.clone();
            async move {
                let mut credentials = headers.get_all(AUTHORIZATION).iter();
                let token = credentials
                    .next()
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.split_once(' '))
                    .filter(|(scheme, token)| {
                        scheme.eq_ignore_ascii_case("Bearer")
                            && !token.is_empty()
                            && !token.chars().any(char::is_whitespace)
                    })
                    .map(|(_, token)| token)
                    .filter(|_| credentials.next().is_none())
                    .ok_or(StatusCode::UNAUTHORIZED)?;
                let user_id = tokio::time::timeout(SOCKET_TIMEOUT, auth.authenticate(token))
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
                    .map_err(|_| StatusCode::UNAUTHORIZED)?;
                if user_id.trim().is_empty() {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                Ok(upgrade(
                    ws,
                    broadcaster,
                    Some(Identity {
                        user_id,
                        authorizer,
                    }),
                ))
            }
        }),
    )
}

/// The default router accepts only public channel names.
pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<WsState>) -> Response {
    upgrade(ws, state.broadcaster.into(), None)
}

fn upgrade(
    ws: WebSocketUpgrade,
    broadcaster: SocketBackend,
    identity: Option<Identity>,
) -> Response {
    ws.max_message_size(16 * 1024)
        .max_frame_size(16 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, broadcaster, identity))
}

struct Subscriptions {
    broadcaster: SocketBackend,
    id: String,
    // Retain pending or failed removals for the disconnect cleanup. Only true
    // entries may deliver events.
    channels: HashMap<Channel, bool>,
}

impl Drop for Subscriptions {
    fn drop(&mut self) {
        for channel in self.channels.keys() {
            let _ = self.broadcaster.local.unsubscribe_now(channel, &self.id);
        }

        #[cfg(feature = "redis-backend")]
        if let Some(redis) = &self.broadcaster.redis {
            if !self.channels.is_empty() {
                let channels = std::mem::take(&mut self.channels);
                let id = self.id.clone();
                let broadcaster = redis.broadcaster.clone();
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    runtime.spawn(async move {
                        let result = tokio::time::timeout(
                            SOCKET_TIMEOUT,
                            broadcaster.unsubscribe_websocket(channels.keys(), &id),
                        )
                        .await;
                        if !matches!(result, Ok(Ok(()))) {
                            tracing::warn!(%id, ?result, "Could not clear Redis socket subscriptions");
                        }
                    });
                }
            }
        }
    }
}

fn error(message: &str) -> WsMessage {
    WsMessage::Error {
        message: message.into(),
    }
}

impl Subscriptions {
    async fn remove(&mut self, channel: &Channel) -> Result<(), BroadcastError> {
        if let Some(active) = self.channels.get_mut(channel) {
            *active = false;
            self.broadcaster.unsubscribe(channel, &self.id).await?;
            self.channels.remove(channel);
        }
        Ok(())
    }

    async fn command(&mut self, text: &str, identity: Option<&Identity>) -> WsMessage {
        match serde_json::from_str::<WsMessage>(text) {
            Ok(WsMessage::Subscribe { channel }) => {
                if channel.is_empty()
                    || channel.len() > MAX_CHANNEL_BYTES
                    || channel.chars().any(char::is_control)
                {
                    return error("Invalid channel");
                }
                let ch = Channel::new(&channel);
                let allowed = match identity {
                    Some(identity) => tokio::time::timeout(
                        SOCKET_TIMEOUT,
                        identity.authorizer.can_subscribe(&identity.user_id, &ch),
                    )
                    .await
                    .unwrap_or(false),
                    None => ch.is_public(),
                };
                if !allowed {
                    if let Err(error) = self.remove(&ch).await {
                        tracing::warn!(%error, "Could not remove a revoked socket subscription");
                    }
                    return error("Channel access denied");
                }
                if self.channels.get(&ch) != Some(&true) {
                    if !self.channels.contains_key(&ch) && self.channels.len() >= MAX_SUBSCRIPTIONS
                    {
                        return error("Subscription limit reached");
                    }
                    self.channels.insert(ch.clone(), false);
                    let user_id = identity.map(|identity| identity.user_id.clone());
                    if let Err(error) = self
                        .broadcaster
                        .subscribe(&ch, self.id.clone(), user_id)
                        .await
                    {
                        tracing::warn!(%error, "Could not subscribe socket");
                        if let Err(error) = self.remove(&ch).await {
                            tracing::warn!(%error, "Could not clean up failed socket subscription");
                        }
                        return self::error("Subscription failed");
                    }
                    self.channels.insert(ch, true);
                }
                WsMessage::Subscribed { channel }
            }
            Ok(WsMessage::Unsubscribe { channel }) => {
                let ch = Channel::new(&channel);
                if let Err(error) = self.remove(&ch).await {
                    tracing::warn!(%error, "Could not unsubscribe socket");
                    return self::error("Unsubscription failed");
                }
                WsMessage::Unsubscribed { channel }
            }
            _ => error("Expected a subscribe or unsubscribe message"),
        }
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    broadcaster: SocketBackend,
    identity: Option<Identity>,
) {
    use tokio::sync::broadcast::error::RecvError;
    let mut availability = broadcaster.availability();
    if availability
        .as_mut()
        .is_some_and(|status| !*status.borrow_and_update())
    {
        return;
    }
    let mut events = broadcaster.local.subscribe_to_events();
    let mut subscriptions = Subscriptions {
        broadcaster,
        id: uuid::Uuid::new_v4().to_string(),
        channels: HashMap::new(),
    };

    // One writer orders acknowledgements before subsequent events. Backpressure
    // stays on the socket instead of growing an unbounded control-message queue.
    loop {
        let outbound = tokio::select! {
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => subscriptions.command(&text, identity.as_ref()).await,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => continue,
            },
            _ = wait_for_redis_disconnect(&mut availability) => {
                let _ = tokio::time::timeout(SOCKET_TIMEOUT, socket.send(Message::Close(None))).await;
                break;
            },
            event = events.recv() => match event {
                Ok(msg) if subscriptions.channels.get(&msg.channel) == Some(&true)
                    && msg.connections.contains(&subscriptions.id) => {
                    let Ok(data) = serde_json::from_str(&msg.data) else {continue};
                    WsMessage::Event {
                        channel: msg.channel.name().to_owned(),
                        event: msg.event_name,
                        data,
                    }
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(count)) => error(&format!("lagged: {count} event(s) skipped, please resync")),
                Err(RecvError::Closed) => break,
            }
        };
        let Ok(json) = serde_json::to_string(&outbound) else {
            break;
        };
        if !matches!(
            tokio::time::timeout(SOCKET_TIMEOUT, socket.send(Message::Text(json.into()))).await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
}

async fn wait_for_redis_disconnect(availability: &mut Option<watch::Receiver<bool>>) {
    if let Some(status) = availability {
        // Close even if a disconnect and reconnect happened before this poll.
        let _ = status.changed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Create WebSocket router
///
/// # Example
///
/// ```no_run
/// use rf_broadcast::{MemoryBroadcaster, websocket_router};
/// use std::sync::Arc;
///
/// # async fn example() {
/// let broadcaster = Arc::new(MemoryBroadcaster::new());
/// let router = websocket_router(broadcaster);
///
/// // Merge with your app router
/// // let app = Router::new().merge(router);
/// # }
/// ```
pub fn websocket_router(broadcaster: Arc<MemoryBroadcaster>) -> Router {
    let state = WsState { broadcaster };

    Router::new()
        .route("/ws", get(ws_handler))
        .with_state(state)
}

/// Create a WebSocket router bound to the **process-global default**
/// broadcaster (see [`crate::default_broadcaster`]).
///
/// This is the zero-wiring counterpart to [`websocket_router`]: the server and
/// any code that publishes through the [`Broadcast`](crate::Broadcast) facade —
/// including a background job dispatched anywhere in the process — share one
/// broadcaster automatically, so a job's `Broadcast::event(..)` is delivered to
/// clients connected here without threading an `Arc`.
///
/// ```no_run
/// use rf_broadcast::{websocket_router_default, Broadcast};
/// use serde_json::json;
///
/// # async fn example() {
/// // Mount the socket server on the global default broadcaster.
/// let app = websocket_router_default();
///
/// // Anywhere else (e.g. inside a Job::handle), publish with no handle:
/// let _ = Broadcast::event("orders", "order.created", json!({ "id": 1 }));
/// # let _ = app;
/// # }
/// ```
pub fn websocket_router_default() -> Router {
    websocket_router(crate::default_broadcaster())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ws_message_serialization() {
        let msg = WsMessage::Subscribe {
            channel: "test".to_string(),
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("subscribe"));
        assert!(json.contains("test"));
    }

    #[test]
    fn test_ws_message_deserialization() {
        let json = r#"{"type":"subscribe","channel":"test"}"#;
        let msg: WsMessage = serde_json::from_str(json).unwrap();

        match msg {
            WsMessage::Subscribe { channel } => assert_eq!(channel, "test"),
            _ => panic!("Wrong message type"),
        }
    }
}
