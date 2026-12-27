use crate::{CacheError, CacheResult};
use deadpool_redis::{Connection, Pool};
use redis::{aio::ConnectionLike, Cmd, Pipeline, RedisFuture, Value};

#[derive(Clone)]
pub(crate) enum RedisTransport {
    Standalone(Pool),
    #[cfg(feature = "redis-cluster")]
    Cluster(rf_tls::redis::ClusterConnection),
}

pub(crate) enum RedisConnection {
    Standalone(Connection),
    #[cfg(feature = "redis-cluster")]
    Cluster(rf_tls::redis::ClusterConnection),
}

impl RedisTransport {
    pub(crate) async fn get(&self) -> CacheResult<RedisConnection> {
        match self {
            Self::Standalone(pool) => pool
                .get()
                .await
                .map(RedisConnection::Standalone)
                .map_err(|error| CacheError::Backend(error.to_string())),
            #[cfg(feature = "redis-cluster")]
            Self::Cluster(connection) => Ok(RedisConnection::Cluster(connection.clone())),
        }
    }
}

impl ConnectionLike for RedisConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        match self {
            Self::Standalone(connection) => connection.req_packed_command(cmd),
            #[cfg(feature = "redis-cluster")]
            Self::Cluster(connection) => connection.req_packed_command(cmd),
        }
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        match self {
            Self::Standalone(connection) => connection.req_packed_commands(pipeline, offset, count),
            #[cfg(feature = "redis-cluster")]
            Self::Cluster(connection) => connection.req_packed_commands(pipeline, offset, count),
        }
    }

    fn get_db(&self) -> i64 {
        match self {
            Self::Standalone(connection) => connection.get_db(),
            #[cfg(feature = "redis-cluster")]
            Self::Cluster(connection) => connection.get_db(),
        }
    }
}

impl RedisConnection {
    /// A clustered cache namespace always uses one hash slot so tagged
    /// operations and locks stay colocated. Route its scan to that primary.
    pub(crate) async fn scan(
        &mut self,
        cursor: u64,
        pattern: &str,
        _prefix: &str,
    ) -> redis::RedisResult<(u64, Vec<String>)> {
        let mut command = redis::cmd("SCAN");
        command
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(256);
        #[cfg(feature = "redis-cluster")]
        if let Self::Cluster(connection) = self {
            use redis::cluster_routing::{Route, RoutingInfo, SingleNodeRoutingInfo, SlotAddr};

            let tag = _prefix
                .strip_prefix("rf-cache:{")
                .and_then(|prefix| prefix.strip_suffix('}'))
                .filter(|tag| !tag.is_empty())
                .unwrap_or(_prefix);
            let slot = crc16::State::<crc16::XMODEM>::calculate(tag.as_bytes()) % 16_384;
            let routing = RoutingInfo::SingleNode(SingleNodeRoutingInfo::SpecificNode(Route::new(
                slot,
                SlotAddr::Master,
            )));
            let value = connection.route_command(&command, routing).await?;
            return redis::from_redis_value(&value);
        }
        command.query_async(self).await
    }
}
