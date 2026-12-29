//! Redis-backed broadcaster for distributed deployments

use crate::{
    BroadcastError, Broadcaster, Channel, ConnectionId, Event, PresenceInfo, SimpleEvent, UserId,
};
use async_trait::async_trait;
use deadpool_redis::{Config, Pool, Runtime};
use futures::{Stream, StreamExt};
use redis::AsyncCommands;

mod leases;

const EVENT_PREFIX: &str = "broadcast:v2:events:";

/// Redis-backed broadcaster
///
/// Uses Redis Pub/Sub to broadcast events across multiple servers.
/// Each channel keeps one Redis hash keyed by connection ID. Workers can
/// remove each other's subscriptions, including after a reconnect. The v2
/// namespace separates public, private and presence channels. Upgrade workers
/// together and reconnect active clients when switching from the old keys.
/// Callers must authorize private and presence access before subscribing.
///
/// # Example
///
/// ```no_run
/// use rf_broadcast::{RedisBroadcaster, Broadcaster, Channel, SimpleEvent};
/// use serde_json::json;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let broadcaster = RedisBroadcaster::new("redis://localhost").await?;
///
/// broadcaster.subscribe(
///     &Channel::public("users"),
///     "conn-123".to_string(),
///     None,
/// ).await?;
///
/// let event = SimpleEvent::new(
///     "user.created",
///     json!({"id": 123}),
///     vec![Channel::public("users")],
/// );
///
/// broadcaster.broadcast(&Channel::public("users"), &event).await?;
/// # Ok(())
/// # }
/// ```
pub struct RedisBroadcaster {
    pool: Pool,
    client: redis::Client,
    websocket_lease_timeout: std::time::Duration,
}

impl RedisBroadcaster {
    /// Create new Redis broadcaster
    ///
    /// # Arguments
    ///
    /// * `redis_url` - Redis connection URL (e.g., "redis://localhost:6379")
    pub async fn new(redis_url: &str) -> Result<Self, BroadcastError> {
        let info = rf_tls::redis::connection_info(redis_url).map_err(|_| {
            BroadcastError::BackendError("Invalid Redis URL or ML-KEM policy".into())
        })?;
        let cfg = Config::from_connection_info(info.clone());
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        // Test connection
        let mut conn = pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        Ok(Self {
            pool,
            websocket_lease_timeout: leases::DEFAULT_LEASE,
            client: redis::Client::open(info)
                .map_err(|e| BroadcastError::BackendError(e.to_string()))?,
        })
    }

    fn scope(channel: &Channel) -> &'static str {
        match channel {
            Channel::Public(_) => "public",
            Channel::Private(_) => "private",
            Channel::Presence(_) => "presence",
        }
    }

    fn subscriptions_key(channel: &Channel) -> String {
        format!(
            "broadcast:v2:subscriptions:{}:{}",
            Self::scope(channel),
            channel.name()
        )
    }

    fn pubsub_channel(channel: &Channel) -> String {
        format!("{EVENT_PREFIX}{}:{}", Self::scope(channel), channel.name())
    }

    /// Open a dedicated Redis subscription for a trusted server-side consumer.
    /// The subscription is active when this returns. Dropping the stream closes
    /// its connection. Redis Pub/Sub does not replay events missed offline.
    pub async fn listen(
        &self,
        channel: &Channel,
    ) -> Result<
        impl Stream<Item = Result<SimpleEvent, BroadcastError>> + Send + Unpin + 'static,
        BroadcastError,
    > {
        let mut subscriber = self
            .client
            .get_async_pubsub()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        subscriber
            .subscribe(Self::pubsub_channel(channel))
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        let channel = channel.clone();
        Ok(subscriber
            .into_on_message()
            .map(move |message| decode_event(message.get_payload_bytes(), &channel)))
    }

    pub(crate) async fn listen_for_websockets(
        &self,
    ) -> Result<
        impl Stream<Item = Result<(Channel, SimpleEvent), BroadcastError>> + Send + Unpin + 'static,
        BroadcastError,
    > {
        let mut subscriber = self
            .client
            .get_async_pubsub()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        subscriber
            .psubscribe(format!("{EVENT_PREFIX}*"))
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        Ok(subscriber.into_on_message().map(|message| {
            let topic = message.get_channel_name();
            let (scope, name) = topic
                .strip_prefix(EVENT_PREFIX)
                .and_then(|topic| topic.split_once(':'))
                .ok_or_else(|| BroadcastError::InvalidChannel(topic.into()))?;
            let channel = match scope {
                "public" => Channel::public(name),
                "private" => Channel::private(name),
                "presence" => Channel::presence(name),
                _ => return Err(BroadcastError::InvalidChannel(topic.into())),
            };
            let event = decode_event(message.get_payload_bytes(), &channel)?;
            Ok((channel, event))
        }))
    }

    pub(crate) async fn unsubscribe_websocket<'a>(
        &self,
        channels: impl Iterator<Item = &'a Channel>,
        connection_id: &ConnectionId,
    ) -> Result<(), BroadcastError> {
        let mut commands = redis::pipe();
        commands.atomic();
        for channel in channels {
            Self::remove_websocket_commands(&mut commands, channel, connection_id);
        }
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        commands
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))
    }

    fn remove_websocket_commands(
        commands: &mut redis::Pipeline,
        channel: &Channel,
        connection_id: &ConnectionId,
    ) {
        commands
            .cmd("HDEL")
            .arg(Self::lease_records_key(channel))
            .arg(connection_id)
            .ignore()
            .cmd("ZREM")
            .arg(Self::lease_deadlines_key(channel))
            .arg(connection_id)
            .ignore();
    }
}

fn decode_event(payload: &[u8], channel: &Channel) -> Result<SimpleEvent, BroadcastError> {
    let event: WireEvent = serde_json::from_slice(payload)
        .map_err(|e| BroadcastError::SerializationError(e.to_string()))?;
    Ok(SimpleEvent::new(
        event.event,
        event.data,
        vec![channel.clone()],
    ))
}

#[derive(serde::Deserialize, serde::Serialize)]
struct WireEvent {
    event: String,
    data: serde_json::Value,
}

#[async_trait]
impl Broadcaster for RedisBroadcaster {
    async fn broadcast(&self, channel: &Channel, event: &dyn Event) -> Result<(), BroadcastError> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        let event_data = WireEvent {
            event: event.event_name().to_owned(),
            data: serde_json::from_str(&event.to_json()?)
                .map_err(|e| BroadcastError::SerializationError(e.to_string()))?,
        };
        let event_json = serde_json::to_string(&event_data)
            .map_err(|e| BroadcastError::SerializationError(e.to_string()))?;

        // Publish to Redis Pub/Sub
        let _: () = conn
            .publish(Self::pubsub_channel(channel), event_json)
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        tracing::debug!(
            channel = %channel.name(),
            event = %event.event_name(),
            "Event published to Redis"
        );

        Ok(())
    }

    async fn subscribe(
        &self,
        channel: &Channel,
        connection_id: ConnectionId,
        user_id: Option<UserId>,
    ) -> Result<(), BroadcastError> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        // A single write updates both membership and presence. Track each tab
        // independently so disconnecting one does not remove the other tabs.
        let record = if channel.is_presence() {
            let user_id = user_id.as_ref().ok_or_else(|| {
                BroadcastError::AuthorizationFailed("Presence requires a user ID".into())
            })?;
            serde_json::to_string(&PresenceInfo::new(user_id.clone()))
                .map_err(|e| BroadcastError::SerializationError(e.to_string()))?
        } else {
            String::new()
        };
        let _: usize = conn
            .hset(
                Self::subscriptions_key(channel),
                connection_id.as_str(),
                record,
            )
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        tracing::debug!(
            channel = %channel.name(),
            connection_id = %connection_id,
            user_id = ?user_id,
            "Connection subscribed (Redis)"
        );

        Ok(())
    }

    async fn unsubscribe(
        &self,
        channel: &Channel,
        connection_id: &ConnectionId,
    ) -> Result<(), BroadcastError> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        let mut commands = redis::pipe();
        commands
            .atomic()
            .cmd("HDEL")
            .arg(Self::subscriptions_key(channel))
            .arg(connection_id)
            .ignore();
        Self::remove_websocket_commands(&mut commands, channel, connection_id);
        commands
            .query_async::<()>(&mut conn)
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        tracing::debug!(
            channel = %channel.name(),
            connection_id = %connection_id,
            "Connection unsubscribed (Redis)"
        );

        Ok(())
    }

    async fn connections(&self, channel: &Channel) -> Result<Vec<ConnectionId>, BroadcastError> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        let mut connections: Vec<String> = conn
            .hkeys(Self::subscriptions_key(channel))
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        connections.extend(Self::leased_members(&mut conn, channel, "HKEYS").await?);
        connections.sort_unstable();
        connections.dedup();
        Ok(connections)
    }

    async fn presence(&self, channel: &Channel) -> Result<Vec<PresenceInfo>, BroadcastError> {
        if !channel.is_presence() {
            return Err(BroadcastError::InvalidChannel(
                "Not a presence channel".into(),
            ));
        }

        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        let mut records: Vec<String> = conn
            .hvals(Self::subscriptions_key(channel))
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;
        records.extend(Self::leased_members(&mut conn, channel, "HVALS").await?);
        let presence = records
            .iter()
            .map(|record| serde_json::from_str::<PresenceInfo>(record))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| BroadcastError::SerializationError(e.to_string()))?;
        Ok(crate::broadcaster::distinct_users(presence))
    }

    async fn is_subscribed(
        &self,
        channel: &Channel,
        connection_id: &ConnectionId,
    ) -> Result<bool, BroadcastError> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        let is_member: bool = conn
            .hexists(Self::subscriptions_key(channel), connection_id.as_str())
            .await
            .map_err(|e| BroadcastError::BackendError(e.to_string()))?;

        if is_member {
            return Ok(true);
        }
        Self::is_leased(&mut conn, channel, connection_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::time::{timeout, Duration};

    async fn broadcaster() -> RedisBroadcaster {
        let url = std::env::var("RF_BROADCAST_TEST_REDIS_URL")
            .expect("set RF_BROADCAST_TEST_REDIS_URL to a disposable Redis instance");
        RedisBroadcaster::new(&url).await.unwrap()
    }

    fn unique_name() -> String {
        format!("rf-test-{}", uuid::Uuid::new_v4())
    }

    #[test]
    fn channel_types_do_not_share_redis_keys_or_topics() {
        let channels = [
            Channel::public("news"),
            Channel::private("news"),
            Channel::presence("news"),
        ];
        for (index, left) in channels.iter().enumerate() {
            for right in &channels[index + 1..] {
                assert_ne!(
                    RedisBroadcaster::subscriptions_key(left),
                    RedisBroadcaster::subscriptions_key(right)
                );
                assert_ne!(
                    RedisBroadcaster::pubsub_channel(left),
                    RedisBroadcaster::pubsub_channel(right)
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn test_redis_subscribe_unsubscribe() {
        let first = broadcaster().await;
        let second = broadcaster().await;
        let public = Channel::public(unique_name());
        let private = Channel::private(public.name());
        let id = "conn-1".to_owned();
        first.subscribe(&public, id.clone(), None).await.unwrap();
        assert!(second.is_subscribed(&public, &id).await.unwrap());
        assert!(!second.is_subscribed(&private, &id).await.unwrap());
        second.unsubscribe(&public, &id).await.unwrap();
        assert!(!first.is_subscribed(&public, &id).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn test_redis_presence_channel() {
        let first = broadcaster().await;
        let second = broadcaster().await;
        let room = Channel::presence(unique_name());
        let tab = "browser".to_owned();
        let phone = "phone".to_owned();
        assert!(first.subscribe(&room, tab.clone(), None).await.is_err());
        assert!(first.connections(&room).await.unwrap().is_empty());
        first
            .subscribe(&room, tab.clone(), Some("user".into()))
            .await
            .unwrap();
        second
            .subscribe(&room, phone.clone(), Some("user".into()))
            .await
            .unwrap();
        assert_eq!(first.presence(&room).await.unwrap().len(), 1);
        second.unsubscribe(&room, &tab).await.unwrap();
        let members = first.presence(&room).await.unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].user_id, "user");
        first.unsubscribe(&room, &phone).await.unwrap();
        assert!(second.presence(&room).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn test_redis_broadcast() {
        let sender = broadcaster().await;
        let receiver = broadcaster().await;
        let channel = Channel::public(unique_name());
        let private = Channel::private(channel.name());
        let mut stream = receiver.listen(&channel).await.unwrap();
        let hidden = SimpleEvent::new("internal", json!({}), vec![private.clone()]);
        sender.broadcast(&private, &hidden).await.unwrap();
        let event = SimpleEvent::new("user.created", json!({"id": 123}), vec![channel.clone()]);
        sender.broadcast(&channel, &event).await.unwrap();
        let received = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(received.name, "user.created");
        assert_eq!(received.data, json!({"id": 123}));
        assert_eq!(received.channels, vec![channel]);
    }

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn test_redis_connections() {
        let broadcaster = broadcaster().await;
        let channel = Channel::public(unique_name());
        let a = "a".to_owned();
        let b = "b".to_owned();
        for id in [&a, &a, &b] {
            broadcaster
                .subscribe(&channel, id.clone(), None)
                .await
                .unwrap();
        }
        assert_eq!(broadcaster.connections(&channel).await.unwrap().len(), 2);
        broadcaster.unsubscribe(&channel, &a).await.unwrap();
        assert_eq!(
            broadcaster.connections(&channel).await.unwrap(),
            std::slice::from_ref(&b)
        );
        broadcaster.unsubscribe(&channel, &b).await.unwrap();
    }
}
