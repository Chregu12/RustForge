//! Redis stream ingestion with PostgreSQL receipts committed alongside aggregates.

use super::{bucket, valid_label, valid_metric_label, Pulse, Sample};
use anyhow::{ensure, Context, Result};
use redis::{
    aio::{ConnectionManager, ConnectionManagerConfig},
    streams::{StreamAutoClaimReply, StreamId, StreamReadReply},
};
use serde::{Deserialize, Serialize};
use std::{future::Future, time::Duration};
use uuid::Uuid;

const GROUP: &str = "rf-pulse-v1";
const START: &str = "0-0";

#[derive(Debug, Clone)]
pub struct RedisIngestOptions {
    /// Reject new samples when this many unacknowledged entries are buffered.
    pub capacity: u64,
    /// Maximum number of events per PostgreSQL transaction.
    pub batch_size: usize,
    /// Minimum idle time before another worker can recover a pending entry.
    pub reclaim_after: Duration,
    /// Delay between empty polls and recoverable backend errors.
    pub idle_poll: Duration,
}

impl Default for RedisIngestOptions {
    fn default() -> Self {
        Self {
            capacity: 25_000,
            batch_size: 128,
            reclaim_after: Duration::from_secs(30),
            idle_poll: Duration::from_millis(250),
        }
    }
}

/// One application's Redis stream and restart signal.
#[derive(Clone)]
pub struct RedisIngest {
    connection: ConnectionManager,
    stream: String,
    restart_key: String,
    options: RedisIngestOptions,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    id: Uuid,
    sample: Sample,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IngestReport {
    pub committed: usize,
    pub duplicates: usize,
    pub expired: usize,
    pub malformed: usize,
    /// Redis reported pending IDs whose stream entries were removed externally.
    pub missing: usize,
}

impl RedisIngest {
    /// Use a stable namespace and an application-dedicated Redis connection.
    /// Redis 6.2 or newer is required for reclaiming pending entries.
    pub async fn connect(url: &str, namespace: &str, options: RedisIngestOptions) -> Result<Self> {
        ensure!(
            !namespace.is_empty()
                && namespace.len() <= 80
                && namespace
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "invalid Pulse Redis namespace"
        );
        ensure!(
            (1..=1_000_000).contains(&options.capacity)
                && (1..=512).contains(&options.batch_size)
                && (Duration::from_millis(10)..=Duration::from_secs(300))
                    .contains(&options.reclaim_after)
                && (Duration::from_millis(10)..=Duration::from_secs(60))
                    .contains(&options.idle_poll),
            "invalid Pulse Redis ingestion options"
        );
        let info = rf_tls::redis::connection_info(url)?;
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Duration::from_secs(3))
            .set_response_timeout(Duration::from_secs(3));
        let ingest = Self {
            connection: redis::Client::open(info)?
                .get_connection_manager_with_config(config)
                .await?,
            stream: format!("rf_pulse:{namespace}:ingest"),
            restart_key: format!("rf_pulse:{namespace}:restart"),
            options,
        };
        ingest.ensure_group().await?;
        Ok(ingest)
    }

    pub(super) async fn enqueue(&self, sample: Sample) -> Result<()> {
        let payload = serde_json::to_vec(&Envelope {
            id: Uuid::new_v4(),
            sample,
        })?;
        let mut connection = self.connection.clone();
        let id: Option<String> = redis::cmd("EVAL")
            .arg(
                "if redis.call('XLEN', KEYS[1]) >= tonumber(ARGV[1]) then return false end
                 return redis.call('XADD', KEYS[1], '*', 'event', ARGV[2])",
            )
            .arg(1)
            .arg(&self.stream)
            .arg(self.options.capacity)
            .arg(payload)
            .query_async(&mut connection)
            .await?;
        ensure!(id.is_some(), "Pulse Redis ingestion buffer is full");
        Ok(())
    }

    async fn ensure_group(&self) -> Result<()> {
        let mut connection = self.connection.clone();
        let result = redis::cmd("XGROUP")
            .arg("CREATE")
            .arg(&self.stream)
            .arg(GROUP)
            .arg(START)
            .arg("MKSTREAM")
            .query_async::<()>(&mut connection)
            .await;
        match result {
            Err(error) if error.code() == Some("BUSYGROUP") => Ok(()),
            result => Ok(result?),
        }
    }

    /// Ask running workers in this namespace to stop after the active batch.
    /// Their process monitor can then start workers with the new deployment.
    pub async fn request_restart(&self) -> Result<()> {
        let mut connection = self.connection.clone();
        redis::cmd("INCR")
            .arg(&self.restart_key)
            .query_async::<i64>(&mut connection)
            .await?;
        Ok(())
    }

    async fn generation(&self) -> Result<i64> {
        let mut connection = self.connection.clone();
        Ok(redis::cmd("GET")
            .arg(&self.restart_key)
            .query_async::<Option<i64>>(&mut connection)
            .await?
            .unwrap_or_default())
    }

    pub fn worker(&self, sink: Pulse) -> RedisPulseWorker {
        RedisPulseWorker {
            ingest: self.clone(),
            sink,
            consumer: Uuid::new_v4().to_string(),
            cursor: START.into(),
        }
    }
}

/// A standalone ingest consumer. Each worker has its own Redis group identity.
pub struct RedisPulseWorker {
    ingest: RedisIngest,
    sink: Pulse,
    consumer: String,
    cursor: String,
}

impl RedisPulseWorker {
    /// Recover idle pending entries, then consume fresh events up to the batch limit.
    pub async fn drain_once(&mut self) -> Result<IngestReport> {
        let mut connection = self.ingest.connection.clone();
        let limit = self.ingest.options.batch_size;
        let claimed = redis::cmd("XAUTOCLAIM")
            .arg(&self.ingest.stream)
            .arg(GROUP)
            .arg(&self.consumer)
            .arg(self.ingest.options.reclaim_after.as_millis() as u64)
            .arg(&self.cursor)
            .arg("COUNT")
            .arg(limit)
            .query_async::<StreamAutoClaimReply>(&mut connection)
            .await;
        let claimed = match claimed {
            Err(error) if error.code() == Some("NOGROUP") => {
                self.ingest.ensure_group().await?;
                self.cursor = START.into();
                return Ok(IngestReport::default());
            }
            result => result?,
        };
        self.cursor = claimed.next_stream_id;
        let mut events = claimed.claimed;
        let remaining = limit - events.len();
        if remaining > 0 {
            let fresh = redis::cmd("XREADGROUP")
                .arg("GROUP")
                .arg(GROUP)
                .arg(&self.consumer)
                .arg("COUNT")
                .arg(remaining)
                .arg("STREAMS")
                .arg(&self.ingest.stream)
                .arg(">")
                .query_async::<StreamReadReply>(&mut connection)
                .await?;
            events.extend(fresh.keys.into_iter().flat_map(|key| key.ids));
        }
        let mut report = IngestReport {
            missing: claimed.deleted_ids.len(),
            ..Default::default()
        };
        if events.is_empty() {
            return Ok(report);
        }

        tokio::time::timeout(Duration::from_secs(5), self.persist(&events, &mut report))
            .await
            .context("Pulse ingest database transaction timed out")??;
        redis::cmd("EVAL")
            .arg(
                "for i = 2, #ARGV do
                    if redis.call('XACK', KEYS[1], ARGV[1], ARGV[i]) == 1 then
                        redis.call('XDEL', KEYS[1], ARGV[i])
                    end
                end
                return 1",
            )
            .arg(1)
            .arg(&self.ingest.stream)
            .arg(GROUP)
            .arg(events.iter().map(|event| &event.id).collect::<Vec<_>>())
            .query_async::<()>(&mut connection)
            .await?;
        Ok(report)
    }

    async fn persist(&self, events: &[StreamId], report: &mut IngestReport) -> Result<()> {
        let now = bucket();
        let cutoff = now - i64::from(self.sink.retention_hours) * 3600;
        let mut valid = Vec::with_capacity(events.len());
        for event in events {
            let Some(envelope) = decode(event, now) else {
                report.malformed += 1;
                continue;
            };
            if envelope.sample.bucket < cutoff {
                report.expired += 1;
                continue;
            }
            valid.push(envelope);
        }
        if valid.is_empty() {
            return Ok(());
        }
        let mut tx = self.sink.pool.begin().await?;
        let watermark: i64 = sqlx::query_scalar(
            "SELECT cutoff FROM rf_pulse_ingest_retention WHERE singleton FOR SHARE",
        )
        .fetch_one(&mut *tx)
        .await?;
        valid.retain(|envelope| {
            if envelope.sample.bucket < watermark {
                report.expired += 1;
                false
            } else {
                true
            }
        });
        valid.sort_unstable_by_key(|envelope| envelope.id);
        let ids: Vec<String> = valid
            .iter()
            .map(|envelope| envelope.id.to_string())
            .collect();
        let buckets: Vec<i64> = valid
            .iter()
            .map(|envelope| envelope.sample.bucket)
            .collect();
        let mut inserted: std::collections::HashSet<String> = sqlx::query_scalar(
            "INSERT INTO rf_pulse_ingest_receipts(id,bucket)
             SELECT id::uuid, bucket FROM UNNEST($1::text[],$2::bigint[]) AS sample(id,bucket)
             ON CONFLICT DO NOTHING RETURNING id::text",
        )
        .bind(&ids)
        .bind(&buckets)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        let mut pending = valid
            .into_iter()
            .zip(ids)
            .filter_map(|(envelope, id)| {
                if inserted.remove(&id) {
                    Some(envelope.sample)
                } else {
                    report.duplicates += 1;
                    None
                }
            })
            .collect::<Vec<_>>();
        pending.sort_unstable_by(|left, right| {
            (left.bucket, &left.node, left.recorder, &left.label).cmp(&(
                right.bucket,
                &right.node,
                right.recorder,
                &right.label,
            ))
        });
        for sample in pending {
            sample.persist(&mut *tx).await?;
            report.committed += 1;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Poll until shutdown or a shared Redis restart signal is observed.
    /// Backend failures leave entries recoverable and are reported to the caller's
    /// callback before polling resumes.
    pub async fn run_until(
        &mut self,
        shutdown: impl Future<Output = ()>,
        mut on_error: impl FnMut(anyhow::Error),
    ) -> Result<()> {
        tokio::pin!(shutdown);
        let generation = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            result = self.ingest.generation() => result?,
        };
        loop {
            if let Some(result) = tokio::select! {
                biased;
                () = &mut shutdown => None,
                result = self.ingest.generation() => Some(result),
            } {
                match result {
                    Ok(current) if current != generation => break,
                    Ok(_) => match self.drain_once().await {
                        Ok(report) => {
                            if report.malformed + report.missing > 0 {
                                on_error(anyhow::anyhow!(
                                    "Pulse ingest found {} malformed events and {} missing pending entries",
                                    report.malformed,
                                    report.missing
                                ));
                            }
                            if report.committed
                                + report.duplicates
                                + report.expired
                                + report.malformed
                                > 0
                            {
                                continue;
                            }
                        }
                        Err(error) => on_error(error),
                    },
                    Err(error) => on_error(error),
                }
            } else {
                break;
            }
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                () = tokio::time::sleep(self.ingest.options.idle_poll) => {}
            }
        }
        if let Err(error) = self.release_consumer().await {
            on_error(error);
        }
        Ok(())
    }

    async fn release_consumer(&self) -> Result<()> {
        let mut connection = self.ingest.connection.clone();
        redis::cmd("EVAL")
            .arg(
                "if #redis.call('XPENDING', KEYS[1], ARGV[1], '-', '+', 1, ARGV[2]) == 0 then
                    return redis.call('XGROUP', 'DELCONSUMER', KEYS[1], ARGV[1], ARGV[2])
                end
                return 0",
            )
            .arg(1)
            .arg(&self.ingest.stream)
            .arg(GROUP)
            .arg(&self.consumer)
            .query_async::<()>(&mut connection)
            .await?;
        Ok(())
    }
}

fn decode(event: &StreamId, now: i64) -> Option<Envelope> {
    let raw: Vec<u8> = event.get("event")?;
    if raw.len() > 4096 {
        return None;
    }
    let envelope: Envelope = serde_json::from_slice(&raw).ok()?;
    let sample = &envelope.sample;
    (valid_label(&sample.node, 64)
        && valid_metric_label(sample.recorder, &sample.label)
        && (0.0001..=1.0).contains(&sample.rate)
        && sample.bucket.rem_euclid(60) == 0
        && sample.bucket <= now + 60)
        .then_some(envelope)
}
