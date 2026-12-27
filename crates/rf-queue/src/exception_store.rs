//! Attempt markers and counters for jobs with an explicit exception budget.

use crate::{QueueError, QueueResult};
use async_trait::async_trait;
use rf_cache::{Cache, MemoryCache};
use serde::{Deserialize, Serialize};
use std::{num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::sync::Mutex;

const DEFAULT_TTL: Duration = Duration::from_secs(86_400);

/// A transition in the lifetime of a job's processing attempt.
#[derive(Clone, Copy)]
pub enum ExceptionTransition {
    /// Record that execution started and, optionally, count a previous
    /// started attempt which never reported its outcome.
    Begin { count_crashes: bool },
    /// Close this attempt and count its error once, if applicable.
    Finish { exception: bool },
}

/// State shared by workers that enforce a job's maximum unhandled exceptions.
///
/// Each transition for a logical job must be atomic. Older attempt numbers
/// cannot override newer state or count twice if their acknowledgement failed.
#[async_trait]
pub trait ExceptionStore: Send + Sync {
    async fn record(
        &self,
        job_id: &str,
        attempt: u32,
        transition: ExceptionTransition,
    ) -> QueueResult<u32>;
}

#[derive(Deserialize, Serialize, Default)]
struct State {
    attempt: u32,
    finished: bool,
    exceptions: u32,
}

impl State {
    fn transition(&mut self, current: u32, transition: ExceptionTransition) {
        match transition {
            ExceptionTransition::Begin { count_crashes } if current > self.attempt => {
                if count_crashes && self.attempt != 0 && !self.finished {
                    self.exceptions = self.exceptions.saturating_add(1);
                }
                self.attempt = current;
                self.finished = false;
            }
            ExceptionTransition::Finish { exception }
                if current == self.attempt && !self.finished =>
            {
                self.finished = true;
                if exception {
                    self.exceptions = self.exceptions.saturating_add(1);
                }
            }
            _ => {}
        }
    }
}

/// The default process-local exception budget store with one-day retention.
pub struct MemoryExceptionStore {
    entries: MemoryCache,
    guard: Mutex<()>,
}

impl Default for MemoryExceptionStore {
    fn default() -> Self {
        Self {
            entries: MemoryCache::with_capacity(NonZeroUsize::new(10_000).unwrap()),
            guard: Mutex::new(()),
        }
    }
}

pub(crate) fn default_store() -> Arc<dyn ExceptionStore> {
    static STORE: std::sync::LazyLock<Arc<MemoryExceptionStore>> =
        std::sync::LazyLock::new(|| Arc::new(MemoryExceptionStore::default()));
    STORE.clone()
}

#[async_trait]
impl ExceptionStore for MemoryExceptionStore {
    async fn record(
        &self,
        job_id: &str,
        attempt: u32,
        transition: ExceptionTransition,
    ) -> QueueResult<u32> {
        let _guard = self.guard.lock().await;
        let mut state = self
            .entries
            .get::<State>(job_id)
            .await
            .map_err(store_failure)?
            .unwrap_or_default();
        state.transition(attempt, transition);
        self.entries
            .set(job_id, &state, DEFAULT_TTL)
            .await
            .map_err(store_failure)?;
        Ok(state.exceptions)
    }
}

fn store_failure(_: impl std::fmt::Display) -> QueueError {
    QueueError::Backend("Could not update queued job exception budget".into())
}

#[cfg(feature = "redis-backend")]
mod shared {
    use super::*;
    use deadpool_redis::{Config, Pool, Runtime};
    use redis::Script;

    /// Redis-backed exception budgets shared across worker processes.
    pub struct RedisExceptionStore {
        pool: Pool,
        prefix: String,
        ttl: Duration,
    }

    impl RedisExceptionStore {
        /// Prepare the Redis store with one-day retention. Share the prefix
        /// across workers of the same application and environment.
        pub fn new(redis_url: &str, prefix: &str) -> QueueResult<Self> {
            let info = rf_tls::redis::connection_info(redis_url).map_err(|_| {
                QueueError::ConfigError("Invalid Redis exception store URL or TLS policy".into())
            })?;
            if prefix.is_empty() {
                return Err(QueueError::ConfigError(
                    "Redis exception store requires a prefix".into(),
                ));
            }
            let pool = Config::from_connection_info(info)
                .create_pool(Some(Runtime::Tokio1))
                .map_err(store_failure)?;
            Ok(Self {
                pool,
                prefix: format!("{prefix}:job-exceptions:"),
                ttl: DEFAULT_TTL,
            })
        }

        /// Retain markers between retries for at least this duration.
        pub fn with_ttl(mut self, ttl: Duration) -> QueueResult<Self> {
            if !(1..=31_536_000).contains(&ttl.as_secs()) {
                return Err(QueueError::ConfigError(
                    "Queued job exception retention must be between one second and one year".into(),
                ));
            }
            self.ttl = ttl;
            Ok(self)
        }
    }

    #[async_trait]
    impl ExceptionStore for RedisExceptionStore {
        async fn record(
            &self,
            job_id: &str,
            attempt: u32,
            transition: ExceptionTransition,
        ) -> QueueResult<u32> {
            static SCRIPT: std::sync::LazyLock<Script> =
                std::sync::LazyLock::new(|| Script::new(include_str!("job_exceptions.lua")));
            let (phase, increment) = match transition {
                ExceptionTransition::Begin { count_crashes } => ("begin", count_crashes),
                ExceptionTransition::Finish { exception } => ("finish", exception),
            };
            let pool = self.pool.clone();
            let key = format!("{}{job_id}", self.prefix);
            let ttl = self.ttl.as_secs();
            crate::facade::shared_bridge()
                .run(async move {
                    tokio::time::timeout(Duration::from_secs(3), async move {
                        let mut connection = pool.get().await.map_err(store_failure)?;
                        SCRIPT
                            .key(key)
                            .arg(attempt)
                            .arg(phase)
                            .arg(increment)
                            .arg(ttl)
                            .invoke_async(&mut connection)
                            .await
                            .map_err(store_failure)
                    })
                    .await
                    .map_err(store_failure)?
                })
                .await
        }
    }
}

#[cfg(feature = "redis-backend")]
pub use shared::RedisExceptionStore;
