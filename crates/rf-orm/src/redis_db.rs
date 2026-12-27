//! Direct Redis database commands, pipelines and transactions.

pub use redis::{cmd, pipe, Cmd, FromRedisValue, Pipeline, RedisError, RedisResult};

use redis::{aio::ConnectionManager, Client, IntoConnectionInfo};

/// A reconnecting Redis connection to the logical database in its connection
/// information. Clone the handle to share it between request handlers.
#[derive(Clone)]
pub struct RedisDatabase {
    client: Client,
    connection: ConnectionManager,
}

impl RedisDatabase {
    /// Use a Redis URI with the intended database index, such as
    /// `redis://127.0.0.1:6379/2`.
    pub async fn connect(info: impl IntoConnectionInfo) -> RedisResult<Self> {
        let info = info.into_connection_info()?;
        rf_tls::redis::validate(&info)?;
        let client = Client::open(info)?;
        let connection = client.get_connection_manager().await?;
        Ok(Self { client, connection })
    }

    /// Execute a request-independent Redis command and decode its result.
    ///
    /// Commands that change connection state, such as SELECT or WATCH, belong
    /// on a dedicated connection. Blocking commands need a dedicated connection
    /// so they do not delay other requests sharing the handle.
    pub async fn command<T: FromRedisValue>(&self, command: &Cmd) -> RedisResult<T> {
        command.query_async(&mut self.connection.clone()).await
    }

    /// Execute commands in one round trip. Apply the same connection-state
    /// rules as for a single command.
    pub async fn pipeline<T: FromRedisValue>(&self, pipeline: &Pipeline) -> RedisResult<T> {
        pipeline.query_async(&mut self.connection.clone()).await
    }

    /// Execute a batch using Redis MULTI/EXEC. Redis reports command errors
    /// independently and does not roll back other commands in the batch.
    pub async fn transaction<T: FromRedisValue>(&self, mut pipeline: Pipeline) -> RedisResult<T> {
        pipeline.atomic();
        self.pipeline(&pipeline).await
    }

    /// Open a separate connection for stateful or blocking operations.
    pub async fn dedicated_connection(&self) -> RedisResult<redis::aio::MultiplexedConnection> {
        self.client.get_multiplexed_async_connection().await
    }

    /// Subscribe on a separate connection, leaving shared commands available.
    pub async fn pubsub(&self) -> RedisResult<redis::aio::PubSub> {
        self.client.get_async_pubsub().await
    }
}
