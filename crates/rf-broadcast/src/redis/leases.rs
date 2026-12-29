use super::*;
use std::{sync::LazyLock, time::Duration};

pub(super) const DEFAULT_LEASE: Duration = Duration::from_secs(60);

static UPDATE_LEASES: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        "
        local t = redis.call('TIME')
        local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        local deadline = now + tonumber(ARGV[2])

        local function discard_expired(deadlines, records)
            local expired = redis.call('ZRANGEBYSCORE', deadlines, '-inf', now)
            for _, id in ipairs(expired) do
                redis.call('HDEL', records, id)
                redis.call('ZREM', deadlines, id)
            end
        end

        -- The latest live connection bounds both keys, even for subscriptions
        -- on channels that never receive another read after a process stops.
        local function expire_keys(deadlines, records)
            local last = redis.call('ZRANGE', deadlines, -1, -1, 'WITHSCORES')
            if last[2] then
                redis.call('PEXPIREAT', deadlines, last[2])
                redis.call('PEXPIREAT', records, last[2])
            end
        end

        if ARGV[1] == 'join' then
            discard_expired(KEYS[1], KEYS[2])
            redis.call('HSET', KEYS[2], ARGV[3], ARGV[4])
            redis.call('ZADD', KEYS[1], deadline, ARGV[3])
            expire_keys(KEYS[1], KEYS[2])
            return
        end

        local missing = {}
        local offset = 3
        for index = 1, #KEYS, 2 do
            local deadlines = KEYS[index]
            local records = KEYS[index + 1]
            discard_expired(deadlines, records)
            local count = tonumber(ARGV[offset])
            for i = offset + 1, offset + count do
                local id = ARGV[i]
                if redis.call('ZSCORE', deadlines, id) then
                    redis.call('ZADD', deadlines, 'XX', deadline, id)
                else
                    table.insert(missing, {(index + 1) / 2, id})
                end
            end
            expire_keys(deadlines, records)
            offset = offset + count + 1
        end
        return missing
        ",
    )
});

static READ_MEMBERS: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        "
        local t = redis.call('TIME')
        local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        local expired = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', now)
        for _, id in ipairs(expired) do
            redis.call('HDEL', KEYS[2], id)
            redis.call('ZREM', KEYS[1], id)
        end
        return redis.call(ARGV[1], KEYS[2])
        ",
    )
});

static IS_LEASED: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        "
        local score = redis.call('ZSCORE', KEYS[1], ARGV[1])
        if not score then
            return 0
        end
        local t = redis.call('TIME')
        local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        if tonumber(score) <= now then
            return 0
        end
        return redis.call('HEXISTS', KEYS[2], ARGV[1])
        ",
    )
});

impl RedisBroadcaster {
    /// Configure the lease for Redis-backed WebSocket subscriptions.
    ///
    /// The default is 60 seconds, and the router renews each live subscription
    /// every third of the interval. Allow time for scheduling delays and Redis
    /// round trips. Direct server-side `Broadcaster::subscribe` registrations
    /// keep their explicit subscribe/unsubscribe lifecycle.
    pub fn with_websocket_lease_timeout(
        mut self,
        duration: Duration,
    ) -> Result<Self, BroadcastError> {
        if !(3..=(1_u128 << 51)).contains(&duration.as_millis()) {
            return Err(BroadcastError::BackendError(
                "WebSocket lease timeout must be representable in Redis milliseconds and at least 3 ms".into(),
            ));
        }
        self.websocket_lease_timeout = duration;
        Ok(self)
    }

    pub(crate) fn websocket_lease_timeout(&self) -> Duration {
        self.websocket_lease_timeout
    }

    pub(super) fn lease_deadlines_key(channel: &Channel) -> String {
        format!(
            "broadcast:v2:websocket-expirations:{}:{}",
            Self::scope(channel),
            channel.name()
        )
    }

    pub(super) fn lease_records_key(channel: &Channel) -> String {
        format!(
            "broadcast:v2:websocket-subscriptions:{}:{}",
            Self::scope(channel),
            channel.name()
        )
    }

    pub(crate) async fn subscribe_websocket(
        &self,
        channel: &Channel,
        id: &ConnectionId,
        user_id: &UserId,
    ) -> Result<(), BroadcastError> {
        let record = if channel.is_presence() {
            serde_json::to_string(&PresenceInfo::new(user_id.clone()))
                .map_err(|error| BroadcastError::SerializationError(error.to_string()))?
        } else {
            String::new()
        };
        let mut conn = self.pool.get().await.map_err(backend_error)?;
        UPDATE_LEASES
            .key(Self::lease_deadlines_key(channel))
            .key(Self::lease_records_key(channel))
            .arg("join")
            .arg(self.websocket_lease_timeout.as_millis() as u64)
            .arg(id)
            .arg(record)
            .invoke_async::<()>(&mut conn)
            .await
            .map_err(backend_error)
    }

    pub(crate) async fn renew_websocket_subscriptions(
        &self,
        channels: &[(Channel, Vec<ConnectionId>)],
    ) -> Result<Vec<(Channel, ConnectionId)>, BroadcastError> {
        if channels.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.pool.get().await.map_err(backend_error)?;
        let mut missing = Vec::new();
        for batch in channels.chunks(64) {
            let mut command = UPDATE_LEASES.prepare_invoke();
            command
                .arg("renew")
                .arg(self.websocket_lease_timeout.as_millis() as u64);
            for (channel, connections) in batch {
                command
                    .key(Self::lease_deadlines_key(channel))
                    .key(Self::lease_records_key(channel))
                    .arg(connections.len())
                    .arg(connections.as_slice());
            }
            let removed: Vec<(usize, ConnectionId)> = command
                .invoke_async(&mut conn)
                .await
                .map_err(backend_error)?;
            for (index, id) in removed {
                missing.push((batch[index - 1].0.clone(), id));
            }
        }
        Ok(missing)
    }

    pub(super) async fn leased_members(
        conn: &mut deadpool_redis::Connection,
        channel: &Channel,
        read: &str,
    ) -> Result<Vec<String>, BroadcastError> {
        READ_MEMBERS
            .key(Self::lease_deadlines_key(channel))
            .key(Self::lease_records_key(channel))
            .arg(read)
            .invoke_async(conn)
            .await
            .map_err(backend_error)
    }

    pub(super) async fn is_leased(
        conn: &mut deadpool_redis::Connection,
        channel: &Channel,
        id: &ConnectionId,
    ) -> Result<bool, BroadcastError> {
        IS_LEASED
            .key(Self::lease_deadlines_key(channel))
            .key(Self::lease_records_key(channel))
            .arg(id)
            .invoke_async(conn)
            .await
            .map_err(backend_error)
    }
}

fn backend_error(error: impl std::fmt::Display) -> BroadcastError {
    BroadcastError::BackendError(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires RF_BROADCAST_TEST_REDIS_URL"]
    async fn test_redis_expired_websocket_keys_disappear_and_v2_members_survive() {
        let url = std::env::var("RF_BROADCAST_TEST_REDIS_URL")
            .expect("set RF_BROADCAST_TEST_REDIS_URL to a disposable Redis instance");
        let redis = RedisBroadcaster::new(&url)
            .await
            .unwrap()
            .with_websocket_lease_timeout(Duration::from_secs(2))
            .unwrap();
        let channel = Channel::presence(format!("rf-expiry-{}", uuid::Uuid::new_v4()));
        let persistent = "persistent-tab".to_owned();
        let expiring = "expiring-tab".to_owned();
        redis
            .subscribe(&channel, persistent.clone(), Some("existing".into()))
            .await
            .unwrap();
        redis
            .subscribe_websocket(&channel, &expiring, &"visitor".into())
            .await
            .unwrap();
        assert!(redis.is_subscribed(&channel, &expiring).await.unwrap());
        assert_eq!(
            redis.connections(&channel).await.unwrap(),
            [expiring.clone(), persistent.clone()]
        );
        assert_eq!(redis.presence(&channel).await.unwrap().len(), 2);

        let mut conn = redis.pool.get().await.unwrap();
        let keys = [
            RedisBroadcaster::lease_deadlines_key(&channel),
            RedisBroadcaster::lease_records_key(&channel),
        ];
        assert_eq!(conn.exists::<_, u64>(&keys).await.unwrap(), 2);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(conn.exists::<_, u64>(&keys).await.unwrap(), 0);
        assert!(!redis.is_subscribed(&channel, &expiring).await.unwrap());
        assert!(redis.is_subscribed(&channel, &persistent).await.unwrap());
        let members = redis.presence(&channel).await.unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].user_id, "existing");
        redis.unsubscribe(&channel, &persistent).await.unwrap();
    }
}
