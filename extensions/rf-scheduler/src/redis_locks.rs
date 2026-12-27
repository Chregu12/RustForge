//! Redis coordination for scheduler occurrences and overlap leases.

use crate::{SchedulerError, SchedulerResult};
use chrono::{DateTime, Utc};
use redis::{aio::ConnectionManager, Client, Script};
use std::{future::Future, sync::LazyLock, time::Duration};
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};
use uuid::Uuid;

const CLAIM_RETENTION_MS: u64 = 86_400_000;
const MAX_REDIS_WAIT: Duration = Duration::from_secs(2);

static CLAIM: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        "
        if ARGV[1] == '1' then
            local now = tonumber(redis.call('TIME')[1])
            local slot = tonumber(ARGV[6])
            if slot < now - 60 or slot > now + 3 then
                return 0
            end
            if not redis.call('SET', KEYS[1], ARGV[3], 'NX', 'PX', ARGV[4]) then
                return 0
            end
        end

        if ARGV[2] == '1' then
            if not redis.call('SET', KEYS[2], ARGV[3], 'NX', 'PX', ARGV[5]) then
                return 0
            end
        end
        return 1
        ",
    )
});

static RENEW: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        "
        if redis.call('GET', KEYS[1]) ~= ARGV[1] then
            return 0
        end
        return redis.call('PEXPIRE', KEYS[1], ARGV[2])
        ",
    )
});

static RELEASE: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        "
        if redis.call('GET', KEYS[1]) == ARGV[1] then
            redis.call('DEL', KEYS[1])
        end
        ",
    )
});

/// Redis settings for a scheduler deployment.
pub struct RedisLockConfig {
    namespace: String,
    lease_ttl: Duration,
}

impl RedisLockConfig {
    /// Choose a stable namespace shared by the workers in one deployment.
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            lease_ttl: Duration::from_secs(30),
        }
    }

    /// Set the overlap lease duration. The scheduler renews it every third of this period.
    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.lease_ttl = ttl;
        self
    }
}

pub(crate) struct RedisLocks {
    connection: ConnectionManager,
    namespace: String,
    lease_ttl: Duration,
}

impl RedisLocks {
    pub(crate) async fn connect(url: &str, config: RedisLockConfig) -> SchedulerResult<Self> {
        if config.namespace.trim().is_empty() || config.namespace.chars().any(char::is_control) {
            return Err(backend_error("Invalid scheduler Redis namespace"));
        }
        if config.lease_ttl < Duration::from_millis(300)
            || config.lease_ttl.as_millis() > i64::MAX as u128 / 2
        {
            return Err(backend_error("Invalid scheduler Redis lease duration"));
        }
        let info = rf_tls::redis::connection_info(url)
            .map_err(|_| backend_error("Invalid scheduler Redis URL or pure ML-KEM TLS policy"))?;
        let client =
            Client::open(info).map_err(|_| backend_error("Invalid scheduler Redis URL"))?;
        let connection = timeout(MAX_REDIS_WAIT, client.get_connection_manager())
            .await
            .map_err(|_| backend_error("Scheduler Redis connection timed out"))?
            .map_err(|_| backend_error("Could not connect to scheduler Redis"))?;
        Ok(Self {
            connection,
            namespace: config.namespace,
            lease_ttl: config.lease_ttl,
        })
    }

    pub(crate) async fn claim(
        &self,
        name: &str,
        slot: DateTime<Utc>,
        (without_overlap, one_server): (bool, bool),
    ) -> SchedulerResult<Option<Lease>> {
        if !without_overlap && !one_server {
            return Ok(Some(Lease { overlap: None }));
        }
        let task_key = format!(
            "rf-scheduler:{}:{}:{}:{}",
            self.namespace.len(),
            self.namespace,
            name.len(),
            name
        );
        let occurrence = format!("{task_key}:occurrence:{}", slot.timestamp());
        let overlap = format!("{task_key}:overlap");
        let token = Uuid::new_v4().to_string();
        let mut conn = self.connection.clone();
        let claimed: bool = timeout(
            redis_wait(self.lease_ttl),
            CLAIM
                .key(occurrence)
                .key(&overlap)
                .arg(if one_server { 1_u8 } else { 0 })
                .arg(if without_overlap { 1_u8 } else { 0 })
                .arg(&token)
                .arg(CLAIM_RETENTION_MS)
                .arg(self.lease_ttl.as_millis() as u64)
                .arg(slot.timestamp())
                .invoke_async(&mut conn),
        )
        .await
        .map_err(|_| backend_error("Scheduler Redis claim timed out"))?
        .map_err(|_| backend_error("Scheduler Redis claim failed"))?;
        Ok(claimed.then(|| Lease {
            overlap: without_overlap.then(|| OverlapLease {
                key: overlap,
                token,
                ttl: self.lease_ttl,
                connection: self.connection.clone(),
            }),
        }))
    }
}

pub(crate) struct Lease {
    overlap: Option<OverlapLease>,
}

struct OverlapLease {
    key: String,
    token: String,
    ttl: Duration,
    connection: ConnectionManager,
}

impl Lease {
    pub(crate) async fn release(self) -> SchedulerResult<()> {
        let Some(lease) = self.overlap else {
            return Ok(());
        };
        let mut conn = lease.connection;
        timeout(
            redis_wait(lease.ttl),
            RELEASE
                .key(lease.key)
                .arg(lease.token)
                .invoke_async::<()>(&mut conn),
        )
        .await
        .map_err(|_| backend_error("Scheduler Redis release timed out"))?
        .map_err(|_| backend_error("Scheduler Redis release failed"))
    }
}

pub(crate) async fn run_with_lease(
    lease: Option<&Lease>,
    work: impl Future<Output = SchedulerResult<()>>,
) -> SchedulerResult<()> {
    let Some(lease) = lease.and_then(|lease| lease.overlap.as_ref()) else {
        return work.await;
    };
    let mut run = std::pin::pin!(work);
    let period = lease.ttl / 3;
    let mut heartbeats = interval_at(Instant::now() + period, period);
    heartbeats.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut conn = lease.connection.clone();
    loop {
        tokio::select! {
            biased;
            _ = heartbeats.tick() => {
                let renewed: bool = timeout(
                    redis_wait(lease.ttl),
                    RENEW
                        .key(&lease.key)
                        .arg(&lease.token)
                        .arg(lease.ttl.as_millis() as u64)
                        .invoke_async(&mut conn),
                )
                .await
                .map_err(|_| backend_error("Scheduler Redis renewal timed out"))?
                .map_err(|_| backend_error("Scheduler Redis renewal failed"))?;
                if !renewed {
                    return Err(backend_error("Scheduled task lost its Redis lease"));
                }
            }
            result = &mut run => return result,
        }
    }
}

fn redis_wait(lease_ttl: Duration) -> Duration {
    MAX_REDIS_WAIT.min(lease_ttl / 3)
}

fn backend_error(message: &str) -> SchedulerError {
    SchedulerError::TaskFailed(message.into())
}
