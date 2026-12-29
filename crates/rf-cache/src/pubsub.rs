//! Redis Pub/Sub for event-driven communication between services.
//!
//! This module is separate from the key-value [`Cache`](crate::Cache) layer.
//! Use it to publish and subscribe to domain events across microservices.
//!
//! # Example
//!
//! ```rust,no_run
//! use rf_cache::pubsub::RedisPubSub;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let pubsub = RedisPubSub::new("redis://localhost:6379").await?;
//!
//! // Publish a domain event
//! pubsub.publish("myapp:orders:created", r#"{"id":"abc","total":42}"#).await?;
//!
//! // Subscribe to a channel
//! let mut rx = pubsub.subscribe("myapp:orders:created").await?;
//! while let Some(msg) = rx.recv().await {
//!     println!("[{}] {}", msg.channel, msg.payload);
//! }
//! # Ok(())
//! # }
//! ```

use crate::CacheError;
use futures::StreamExt;
use redis::{aio::ConnectionManager, AsyncCommands};
use tokio::sync::mpsc;

/// A message received from a Redis Pub/Sub channel.
#[derive(Debug, Clone)]
pub struct PubSubMessage {
    /// The channel the message was published to.
    pub channel: String,
    /// The message payload (typically serialised JSON).
    pub payload: String,
}

/// Redis-backed Pub/Sub client.
///
/// Clone-cheap: the internal [`ConnectionManager`] is already `Arc`-wrapped.
#[derive(Clone)]
pub struct RedisPubSub {
    client: redis::Client,
    publisher: ConnectionManager,
}

impl RedisPubSub {
    /// Connect to Redis and return a new `RedisPubSub`.
    pub async fn new(redis_url: &str) -> Result<Self, CacheError> {
        let client = redis::Client::open(crate::redis::connection_info(redis_url)?)
            .map_err(|e| CacheError::Backend(format!("Redis connect: {e}")))?;
        let publisher = client
            .get_connection_manager()
            .await
            .map_err(|e| CacheError::Backend(format!("Redis manager: {e}")))?;
        Ok(Self { client, publisher })
    }

    /// Publish `message` to `channel`.
    ///
    /// The message is broadcast to every active subscriber of that channel.
    pub async fn publish(&self, channel: &str, message: &str) -> Result<(), CacheError> {
        let mut conn = self.publisher.clone();
        conn.publish::<_, _, ()>(channel, message)
            .await
            .map_err(|e| CacheError::Backend(format!("Redis publish: {e}")))?;
        Ok(())
    }

    /// Subscribe to an exact channel name.
    ///
    /// Returns an [`mpsc::UnboundedReceiver`] that yields [`PubSubMessage`]s
    /// as they arrive. The background listener is dropped when the receiver
    /// is dropped.
    pub async fn subscribe(
        &self,
        channel: &str,
    ) -> Result<mpsc::UnboundedReceiver<PubSubMessage>, CacheError> {
        let mut pubsub = self
            .client
            .get_async_pubsub()
            .await
            .map_err(|e| CacheError::Backend(format!("Redis subscribe conn: {e}")))?;

        pubsub
            .subscribe(channel)
            .await
            .map_err(|e| CacheError::Backend(format!("Redis subscribe: {e}")))?;

        Ok(Self::forward(pubsub))
    }

    /// Subscribe to a Redis glob pattern (e.g. `"myapp:orders:*"`).
    ///
    /// Every message whose channel matches the pattern is forwarded.
    /// The [`PubSubMessage::channel`] field contains the actual channel name.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_cache::pubsub::RedisPubSub;
    /// # async fn example(pubsub: RedisPubSub) -> Result<(), Box<dyn std::error::Error>> {
    /// let mut rx = pubsub.psubscribe("wedding_quest:session:*").await?;
    /// while let Some(msg) = rx.recv().await {
    ///     println!("room {} → {}", msg.channel, msg.payload);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn psubscribe(
        &self,
        pattern: &str,
    ) -> Result<mpsc::UnboundedReceiver<PubSubMessage>, CacheError> {
        let mut pubsub = self
            .client
            .get_async_pubsub()
            .await
            .map_err(|e| CacheError::Backend(format!("Redis psubscribe conn: {e}")))?;

        pubsub
            .psubscribe(pattern)
            .await
            .map_err(|e| CacheError::Backend(format!("Redis psubscribe: {e}")))?;

        Ok(Self::forward(pubsub))
    }

    fn forward(pubsub: redis::aio::PubSub) -> mpsc::UnboundedReceiver<PubSubMessage> {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut stream = pubsub.into_on_message();
            loop {
                let msg = tokio::select! {
                    _ = tx.closed() => break,
                    msg = stream.next() => match msg {
                        Some(msg) => msg,
                        None => break,
                    },
                };
                let channel = msg.get_channel_name().to_string();
                if let Ok(payload) = msg.get_payload::<String>() {
                    if tx.send(PubSubMessage { channel, payload }).is_err() {
                        break;
                    }
                }
            }
        });
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL or REDIS_URL"]
    async fn test_pubsub_publish_subscribe_roundtrip() {
        let url = std::env::var("RF_CACHE_TEST_REDIS_URL")
            .or_else(|_| std::env::var("REDIS_URL"))
            .expect("point this test at a dedicated Redis instance");
        let pubsub = RedisPubSub::new(&url).await.expect("connect to live redis");

        // Unique channel so parallel test runs never cross-talk.
        let channel = format!("rf_cache:test:pubsub:{}", rand::random::<u128>());
        let mut rx = pubsub.subscribe(&channel).await.expect("subscribe");

        let mut pattern_rx = pubsub
            .psubscribe(&format!("{channel}*"))
            .await
            .expect("pattern subscribe");
        let payload = r#"{"id":"abc","total":42}"#;
        pubsub.publish(&channel, payload).await.expect("publish");

        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for a pubsub message over live redis")
            .expect("pubsub channel closed before a message arrived");

        assert_eq!(msg.channel, channel);
        assert_eq!(msg.payload, payload);
        let pattern_msg = tokio::time::timeout(Duration::from_secs(5), pattern_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pattern_msg.channel, channel);
        assert_eq!(pattern_msg.payload, payload);

        // Dropping an idle subscriber must tear down its Redis connection even
        // if no publisher ever sends another message on this channel.
        drop(rx);
        drop(pattern_rx);
        let mut conn = pubsub.publisher.clone();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let counts: Vec<(String, u64)> = redis::cmd("PUBSUB")
                    .arg("NUMSUB")
                    .arg(&channel)
                    .query_async(&mut conn)
                    .await
                    .unwrap();
                if counts[0].1 == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("subscriber stayed connected after receiver was dropped");
    }
}
