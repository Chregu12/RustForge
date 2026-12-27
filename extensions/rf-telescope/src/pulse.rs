//! Shared Pulse telemetry with sampled event counters and server gauges.

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use jiff::Timestamp;
#[cfg(feature = "redis-pulse")]
use serde::Deserialize;
use serde::Serialize;
use sqlx::PgPool;

pub(crate) mod dashboard;

#[cfg(feature = "redis-pulse")]
mod redis_ingest;
#[cfg(feature = "redis-pulse")]
pub use redis_ingest::{IngestReport, RedisIngest, RedisIngestOptions, RedisPulseWorker};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(
    feature = "redis-pulse",
    derive(Serialize, Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Recorder {
    Requests,
    Jobs,
    QueuedJobs,
    ProcessingJobs,
    ReleasedJobs,
    SlowJobs,
    UsageRequests,
    UsageJobs,
    Queries,
    Cache,
    Exceptions,
    OutboundRequests,
}

impl Recorder {
    fn name(self) -> &'static str {
        match self {
            Self::Requests => "requests",
            Self::Jobs => "jobs",
            Self::QueuedJobs => "queued_jobs",
            Self::ProcessingJobs => "processing_jobs",
            Self::ReleasedJobs => "released_jobs",
            Self::SlowJobs => "slow_jobs",
            Self::UsageRequests => "usage_requests",
            Self::UsageJobs => "usage_jobs",
            Self::Queries => "queries",
            Self::Cache => "cache",
            Self::Exceptions => "exceptions",
            Self::OutboundRequests => "outbound_requests",
        }
    }
}

#[derive(Debug, Clone, Default)]
#[cfg_attr(
    feature = "redis-pulse",
    derive(Serialize, Deserialize),
    serde(default)
)]
pub struct Measurement {
    pub duration_ms: Option<f64>,
    pub failed: bool,
    pub slow: bool,
    pub cache_miss: bool,
    pub cache_hit: bool,
}

type RecordFilter = dyn Fn(Recorder, &str, &Measurement) -> bool + Send + Sync;

#[derive(Clone)]
pub struct Pulse {
    pool: PgPool,
    node: String,
    rates: BTreeMap<Recorder, f64>,
    slow_thresholds: BTreeMap<Recorder, f64>,
    route_thresholds: Vec<(String, f64)>,
    filter: Option<Arc<RecordFilter>>,
    excluded_routes: Vec<String>,
    disk_paths: BTreeMap<String, PathBuf>,
    retention_hours: u32,
    write_errors: Arc<AtomicU64>,
    #[cfg(feature = "redis-pulse")]
    ingest: Option<RedisIngest>,
}

#[cfg_attr(feature = "redis-pulse", derive(Serialize, Deserialize))]
struct Sample {
    bucket: i64,
    node: String,
    recorder: Recorder,
    label: String,
    rate: f64,
    measurement: Measurement,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Aggregate {
    pub count: f64,
    pub observed: i64,
    pub estimated: bool,
    pub failures: f64,
    pub slow: f64,
    pub measured: f64,
    pub total_duration_ms: f64,
    pub cache_misses: f64,
    pub cache_hits: f64,
}

#[derive(Debug, Serialize)]
pub struct ServerSample {
    pub node: String,
    pub recorded_at: i64,
    pub cpu_percent: f64,
    pub used_memory_bytes: i64,
    pub total_memory_bytes: i64,
}

#[derive(Debug, Serialize)]
pub struct DiskSample {
    pub node: String,
    pub disk: String,
    pub recorded_at: i64,
    pub used_bytes: i64,
    pub total_bytes: i64,
}

pub type PulseCards = BTreeMap<String, Vec<(String, Aggregate)>>;

#[derive(Debug, Serialize)]
pub struct PulseSnapshot {
    pub hours: i64,
    pub groups: BTreeMap<String, Aggregate>,
    pub top_requests: Vec<(String, Aggregate)>,
    pub cards: PulseCards,
    pub queues: Vec<QueueActivity>,
    pub servers: Vec<ServerSample>,
    pub disks: Vec<DiskSample>,
    pub local_write_errors: u64,
}

#[derive(Debug, Serialize)]
pub struct QueueActivity {
    pub queue: String,
    pub queued: f64,
    pub processing: f64,
    pub completed: f64,
    pub released: f64,
    pub failed: f64,
    pub estimated: bool,
}

impl Pulse {
    /// Have each application instance use the same PostgreSQL telemetry pool
    /// and a distinct stable, application-assigned node name.
    pub async fn connect(pool: PgPool, node: impl Into<String>) -> anyhow::Result<Self> {
        let node = node.into();
        anyhow::ensure!(valid_label(&node, 64), "invalid Pulse node name");
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('rf_pulse_schema'))")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_pulse_minutes (
            bucket BIGINT NOT NULL, node TEXT NOT NULL, recorder TEXT NOT NULL, label TEXT NOT NULL,
            observed BIGINT NOT NULL, estimated BOOLEAN NOT NULL, count DOUBLE PRECISION NOT NULL,
            failures DOUBLE PRECISION NOT NULL, slow DOUBLE PRECISION NOT NULL,
            measured DOUBLE PRECISION NOT NULL, duration_ms DOUBLE PRECISION NOT NULL,
            cache_misses DOUBLE PRECISION NOT NULL, cache_hits DOUBLE PRECISION NOT NULL DEFAULT 0,
            PRIMARY KEY(bucket, node, recorder, label)
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "ALTER TABLE rf_pulse_minutes ADD COLUMN IF NOT EXISTS cache_hits DOUBLE PRECISION NOT NULL DEFAULT 0",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_pulse_servers (
            bucket BIGINT NOT NULL, node TEXT NOT NULL, cpu DOUBLE PRECISION NOT NULL,
            used_memory BIGINT NOT NULL, total_memory BIGINT NOT NULL,
            PRIMARY KEY(bucket,node)
        )",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_pulse_disks (
                bucket BIGINT NOT NULL, node TEXT NOT NULL, disk TEXT NOT NULL,
                used_bytes BIGINT NOT NULL, total_bytes BIGINT NOT NULL,
                PRIMARY KEY (bucket, node, disk)
            )",
        )
        .execute(&mut *tx)
        .await?;
        #[cfg(feature = "redis-pulse")]
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_pulse_ingest_receipts (
                id UUID PRIMARY KEY, bucket BIGINT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        #[cfg(feature = "redis-pulse")]
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_pulse_receipt_bucket ON rf_pulse_ingest_receipts(bucket)",
        )
        .execute(&mut *tx)
        .await?;
        #[cfg(feature = "redis-pulse")]
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_pulse_ingest_retention (
                singleton BOOLEAN PRIMARY KEY CHECK (singleton), cutoff BIGINT NOT NULL
            )",
        )
        .execute(&mut *tx)
        .await?;
        #[cfg(feature = "redis-pulse")]
        sqlx::query(
            "INSERT INTO rf_pulse_ingest_retention VALUES (true, '-9223372036854775808')
             ON CONFLICT DO NOTHING",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Self {
            pool,
            node,
            rates: BTreeMap::new(),
            slow_thresholds: BTreeMap::new(),
            route_thresholds: Vec::new(),
            filter: None,
            excluded_routes: Vec::new(),
            disk_paths: BTreeMap::new(),
            retention_hours: 168,
            write_errors: Arc::default(),
            #[cfg(feature = "redis-pulse")]
            ingest: None,
        })
    }

    /// Send sampled metrics to a bounded Redis stream for asynchronous ingestion.
    #[cfg(feature = "redis-pulse")]
    pub fn with_redis_ingest(mut self, ingest: RedisIngest) -> Self {
        self.ingest = Some(ingest);
        self
    }

    /// Accept rates from zero (disabled) to one (record every event).
    pub fn sample_rate(mut self, kind: Recorder, rate: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            rate.is_finite() && (rate == 0.0 || (0.0001..=1.0).contains(&rate)),
            "invalid Pulse sampling rate"
        );
        self.rates.insert(kind, rate);
        Ok(self)
    }

    /// Ignore prefixes of application route templates, such as /health.
    pub fn ignore_route_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.excluded_routes = prefixes
            .into_iter()
            .filter(|prefix| !prefix.is_empty())
            .collect();
        self
    }

    /// Filter bounded metric labels and measurements before sampling or persistence.
    pub fn filter(
        mut self,
        filter: impl Fn(Recorder, &str, &Measurement) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.filter = Some(Arc::new(filter));
        self
    }

    /// Set the threshold in milliseconds for automatic slow event classification.
    pub fn slow_threshold(mut self, kind: Recorder, millis: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(valid_threshold(millis), "invalid Pulse slow threshold");
        self.slow_thresholds.insert(kind, millis);
        Ok(self)
    }

    /// Override request thresholds for matching route template prefixes.
    /// When multiple prefixes match, the most specific prefix takes precedence.
    pub fn slow_route_threshold(
        mut self,
        prefix: impl Into<String>,
        millis: f64,
    ) -> anyhow::Result<Self> {
        let prefix = prefix.into();
        anyhow::ensure!(
            valid_label(&prefix, 120) && valid_threshold(millis),
            "invalid Pulse route threshold"
        );
        self.route_thresholds.push((prefix, millis));
        Ok(self)
    }

    fn is_slow(&self, kind: Recorder, label: &str, duration_ms: f64) -> bool {
        if kind == Recorder::Requests {
            if let Some((_, threshold)) = self
                .route_thresholds
                .iter()
                .filter(|(prefix, _)| label.starts_with(prefix))
                .max_by_key(|(prefix, _)| prefix.len())
            {
                return duration_ms >= *threshold;
            }
        }
        let base = if kind == Recorder::SlowJobs {
            Recorder::Jobs
        } else {
            kind
        };
        duration_ms
            >= self
                .slow_thresholds
                .get(&kind)
                .or_else(|| self.slow_thresholds.get(&base))
                .copied()
                .unwrap_or(1000.0)
    }

    /// Record application usage for an explicitly assigned opaque actor UUID.
    /// Call after authenticating the actor and obtaining any application-specific consent.
    pub async fn record_request_usage(&self, actor: uuid::Uuid, route: &str, duration_ms: f64) {
        if !self
            .excluded_routes
            .iter()
            .any(|prefix| route.starts_with(prefix))
        {
            self.record(
                Recorder::UsageRequests,
                &actor.to_string(),
                Measurement {
                    duration_ms: Some(duration_ms),
                    slow: self.is_slow(Recorder::Requests, route, duration_ms),
                    ..Default::default()
                },
            )
            .await;
        }
    }

    /// Record a committed job dispatch for an explicitly assigned opaque actor UUID.
    pub async fn record_job_usage(&self, actor: uuid::Uuid) {
        self.record(
            Recorder::UsageJobs,
            &actor.to_string(),
            Measurement::default(),
        )
        .await;
    }

    /// Monitor the volume containing an application-configured absolute path.
    /// Metrics expose the chosen disk name instead of the filesystem path.
    pub fn monitor_disk(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
    ) -> anyhow::Result<Self> {
        let name = name.into();
        let path = path.into();
        anyhow::ensure!(
            valid_label(&name, 64) && path.is_absolute(),
            "invalid Pulse disk target"
        );
        self.disk_paths.insert(name, path);
        Ok(self)
    }

    /// Set the shared telemetry retention independently of Telescope entries.
    pub fn with_retention_hours(mut self, hours: u32) -> anyhow::Result<Self> {
        anyhow::ensure!(hours > 0, "Pulse retention must be positive");
        self.retention_hours = hours;
        Ok(self)
    }

    pub(crate) async fn prune_configured(&self) -> anyhow::Result<u64> {
        self.prune(self.retention_hours).await
    }

    /// Record a metric without disrupting the application on storage failure.
    pub async fn record(&self, kind: Recorder, label: &str, measurement: Measurement) {
        if self.try_record(kind, label, measurement).await.is_err() {
            self.write_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record sampled statistics. Labels must be bounded application names
    /// such as a route template or queue name. Do not put user IDs or URLs here.
    pub async fn try_record(
        &self,
        kind: Recorder,
        label: &str,
        measurement: Measurement,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            valid_metric_label(kind, label),
            "invalid Pulse metric label"
        );
        if self
            .filter
            .as_ref()
            .is_some_and(|filter| !filter(kind, label, &measurement))
        {
            return Ok(());
        }
        let base = match kind {
            Recorder::QueuedJobs
            | Recorder::ProcessingJobs
            | Recorder::ReleasedJobs
            | Recorder::SlowJobs => Recorder::Jobs,
            _ => kind,
        };
        let rate = self
            .rates
            .get(&kind)
            .or_else(|| self.rates.get(&base))
            .copied()
            .unwrap_or(1.0);
        if rate == 0.0
            || rate < 1.0 && (uuid::Uuid::new_v4().as_u128() >> 64) as f64 / u64::MAX as f64 >= rate
        {
            return Ok(());
        }
        let sample = Sample {
            bucket: bucket(),
            node: self.node.clone(),
            recorder: kind,
            label: label.to_owned(),
            rate,
            measurement,
        };
        #[cfg(feature = "redis-pulse")]
        if let Some(ingest) = &self.ingest {
            return tokio::time::timeout(Duration::from_millis(250), ingest.enqueue(sample))
                .await?;
        }
        tokio::time::timeout(Duration::from_millis(250), sample.persist(&self.pool)).await??;
        Ok(())
    }

    /// Measure an outbound service call using a bounded service name.
    /// Return the result unchanged so callers keep their retry and error handling.
    pub async fn measure_outbound<T, E>(
        &self,
        service: &str,
        call: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let start = std::time::Instant::now();
        let outcome = call.await;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        self.record(
            Recorder::OutboundRequests,
            service,
            Measurement {
                duration_ms: Some(duration_ms),
                failed: outcome.is_err(),
                slow: self.is_slow(Recorder::OutboundRequests, service, duration_ms),
                ..Default::default()
            },
        )
        .await;
        outcome
    }

    pub(crate) async fn request(&self, route: &str, duration: f64, status: u16) {
        if !self
            .excluded_routes
            .iter()
            .any(|prefix| route.starts_with(prefix))
        {
            self.record(
                Recorder::Requests,
                route,
                Measurement {
                    duration_ms: Some(duration),
                    failed: status >= 500,
                    slow: self.is_slow(Recorder::Requests, route, duration),
                    ..Default::default()
                },
            )
            .await;
        }
    }

    pub(crate) async fn watcher_entry(&self, entry: &crate::Entry) {
        use crate::EntryType;
        let (recorder, label) = match entry.entry_type {
            EntryType::Request
            | EntryType::Mail
            | EntryType::Gate
            | EntryType::Command
            | EntryType::Schedule
            | EntryType::Redis => return,
            EntryType::Batch
            | EntryType::Dump
            | EntryType::Event
            | EntryType::Log
            | EntryType::Model
            | EntryType::Notification
            | EntryType::View => return,
            EntryType::HttpClient => (
                Recorder::OutboundRequests,
                entry.content["label"].as_str().unwrap_or("application"),
            ),
            EntryType::Job => (
                match entry.content["status"].as_str() {
                    Some("pending") => Recorder::QueuedJobs,
                    Some("processing") => Recorder::ProcessingJobs,
                    Some("released") => Recorder::ReleasedJobs,
                    _ => Recorder::Jobs,
                },
                entry.content["queue"].as_str().unwrap_or("default"),
            ),
            EntryType::Query => (
                Recorder::Queries,
                entry.content["connection"].as_str().unwrap_or("default"),
            ),
            EntryType::Cache => (
                Recorder::Cache,
                entry.content["driver"].as_str().unwrap_or("default"),
            ),
            EntryType::Exception => (
                Recorder::Exceptions,
                entry.content["exception_type"]
                    .as_str()
                    .filter(|label| valid_label(label, 120))
                    .unwrap_or("application"),
            ),
        };
        let duration = entry.content["duration_ms"].as_f64();
        let measurement = Measurement {
            duration_ms: duration,
            failed: entry.entry_type == EntryType::Exception || entry.content["status"] == "failed",
            slow: entry.content["is_slow"] == true
                || duration.is_some_and(|value| self.is_slow(recorder, label, value)),
            cache_miss: entry.content["operation"] == "miss" || entry.content["hit"] == false,
            cache_hit: entry.content["operation"] == "hit" || entry.content["hit"] == true,
        };
        if matches!(recorder, Recorder::Jobs | Recorder::ReleasedJobs) {
            if let Some(job) = entry.content["job_name"].as_str() {
                if duration.is_some_and(|value| self.is_slow(Recorder::SlowJobs, job, value)) {
                    let mut slow_job = measurement.clone();
                    slow_job.slow = true;
                    self.record(Recorder::SlowJobs, job, slow_job).await;
                }
            }
        }
        self.record(recorder, label, measurement).await;
    }

    pub async fn snapshot(&self, hours: i64) -> anyhow::Result<PulseSnapshot> {
        anyhow::ensure!(
            matches!(hours, 1 | 6 | 24 | 168),
            "invalid Pulse time window"
        );
        let since = bucket() - hours * 3600;
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *transaction)
            .await?;
        let groups = sqlx::query_as::<_, AggregateRow>("SELECT recorder, sum(count), sum(observed)::bigint,
            bool_or(estimated), sum(failures), sum(slow), sum(measured), sum(duration_ms), sum(cache_misses), sum(cache_hits)
            FROM rf_pulse_minutes WHERE bucket >= $1 GROUP BY recorder")
            .bind(since).fetch_all(&mut *transaction).await?.into_iter().map(convert).collect();
        let cards = snapshot_cards(&mut transaction, since).await?;
        let top_requests = cards.get("top_requests").cloned().unwrap_or_default();
        let queues = snapshot_queues(&mut transaction, since).await?;
        let servers = sqlx::query_as::<_, (String, i64, f64, i64, i64)>(
            "SELECT DISTINCT ON (node)
            node,bucket,cpu,used_memory,total_memory FROM rf_pulse_servers
            WHERE bucket >= $1 ORDER BY node,bucket DESC LIMIT 128",
        )
        .bind(since)
        .fetch_all(&mut *transaction)
        .await?
        .into_iter()
        .map(
            |(node, recorded_at, cpu_percent, used_memory_bytes, total_memory_bytes)| {
                ServerSample {
                    node,
                    recorded_at,
                    cpu_percent,
                    used_memory_bytes,
                    total_memory_bytes,
                }
            },
        )
        .collect();
        let disks = sqlx::query_as::<_, (String, String, i64, i64, i64)>(
            "SELECT DISTINCT ON (node,disk) node,disk,bucket,used_bytes,total_bytes
             FROM rf_pulse_disks WHERE bucket >= $1 ORDER BY node,disk,bucket DESC LIMIT 256",
        )
        .bind(since)
        .fetch_all(&mut *transaction)
        .await?
        .into_iter()
        .map(
            |(node, disk, recorded_at, used_bytes, total_bytes)| DiskSample {
                node,
                disk,
                recorded_at,
                used_bytes,
                total_bytes,
            },
        )
        .collect();
        transaction.commit().await?;
        Ok(PulseSnapshot {
            hours,
            groups,
            top_requests,
            cards,
            queues,
            servers,
            disks,
            local_write_errors: self.write_errors.load(Ordering::Relaxed),
        })
    }

    pub async fn prune(&self, retention_hours: u32) -> anyhow::Result<u64> {
        anyhow::ensure!(retention_hours > 0, "Pulse retention must be positive");
        let cutoff = bucket() - i64::from(retention_hours) * 3600;
        let mut tx = self.pool.begin().await?;
        #[cfg(feature = "redis-pulse")]
        let cutoff: i64 = sqlx::query_scalar(
            "UPDATE rf_pulse_ingest_retention
             SET cutoff = GREATEST(cutoff, $1)
             WHERE singleton RETURNING cutoff",
        )
        .bind(cutoff)
        .fetch_one(&mut *tx)
        .await?;
        let rows = sqlx::query("DELETE FROM rf_pulse_minutes WHERE bucket < $1")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        #[cfg(feature = "redis-pulse")]
        sqlx::query("DELETE FROM rf_pulse_ingest_receipts WHERE bucket < $1")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        let rows = rows
            + sqlx::query("DELETE FROM rf_pulse_servers WHERE bucket < $1")
                .bind(cutoff)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        let rows = rows
            + sqlx::query("DELETE FROM rf_pulse_disks WHERE bucket < $1")
                .bind(cutoff)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        tx.commit().await?;
        Ok(rows)
    }

    /// Sample this node's CPU and system memory until shutdown.
    pub async fn run_server_sampler(
        &self,
        every: Duration,
        shutdown: impl Future<Output = ()>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            every >= Duration::from_secs(1),
            "Pulse server sampler interval must be at least a second"
        );
        let mut system = sysinfo::System::new();
        system.refresh_cpu_usage();
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                _ = ticks.tick() => {}
            }
            system.refresh_cpu_usage();
            system.refresh_memory();
            let result = tokio::time::timeout(Duration::from_secs(3), sqlx::query(
                "INSERT INTO rf_pulse_servers (bucket,node,cpu,used_memory,total_memory) VALUES ($1,$2,$3,$4,$5)
                 ON CONFLICT (bucket,node) DO UPDATE SET cpu=excluded.cpu,
                  used_memory=excluded.used_memory,total_memory=excluded.total_memory",
            ).bind(bucket()).bind(&self.node).bind(f64::from(system.global_cpu_usage()))
                .bind(system.used_memory().min(i64::MAX as u64) as i64)
                .bind(system.total_memory().min(i64::MAX as u64) as i64).execute(&self.pool)).await;
            if !matches!(result, Ok(Ok(_))) {
                self.write_errors.fetch_add(1, Ordering::Relaxed);
            }
            if !self.disk_paths.is_empty() {
                let sampled =
                    tokio::time::timeout(Duration::from_secs(3), self.sample_disks()).await;
                if !matches!(sampled, Ok(Ok(_))) {
                    self.write_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    async fn sample_disks(&self) -> anyhow::Result<()> {
        let disks = sysinfo::Disks::new_with_refreshed_list();
        let stamp = bucket();
        for (label, path) in &self.disk_paths {
            let Some(disk) = disks
                .list()
                .iter()
                .filter(|disk| path.starts_with(disk.mount_point()))
                .max_by_key(|disk| disk.mount_point().components().count())
            else {
                continue;
            };
            let total = disk.total_space();
            let used = total.saturating_sub(disk.available_space());
            sqlx::query(
                "INSERT INTO rf_pulse_disks(bucket,node,disk,used_bytes,total_bytes)
                 VALUES ($1,$2,$3,$4,$5) ON CONFLICT (bucket,node,disk) DO UPDATE SET
                 used_bytes=excluded.used_bytes,total_bytes=excluded.total_bytes",
            )
            .bind(stamp)
            .bind(&self.node)
            .bind(label)
            .bind(used.min(i64::MAX as u64) as i64)
            .bind(total.min(i64::MAX as u64) as i64)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }
}

impl Sample {
    async fn persist<'a>(&self, db: impl sqlx::PgExecutor<'a>) -> anyhow::Result<()> {
        let weight = 1.0 / self.rate;
        let duration = self
            .measurement
            .duration_ms
            .filter(|value| value.is_finite() && (0.0..=86_400_000.0).contains(value));
        let metric = |enabled| if enabled { weight } else { 0.0 };
        sqlx::query(
            "INSERT INTO rf_pulse_minutes AS stored
                (bucket,node,recorder,label,observed,estimated,count,failures,slow,measured,duration_ms,cache_misses,cache_hits)
             VALUES ($1,$2,$3,$4,1,$5,$6,$7,$8,$9,$10,$11,$12)
             ON CONFLICT (bucket,node,recorder,label) DO UPDATE SET
                observed = stored.observed + 1, estimated = stored.estimated OR excluded.estimated,
                count = stored.count + excluded.count, failures = stored.failures + excluded.failures,
                slow = stored.slow + excluded.slow, measured = stored.measured + excluded.measured,
                duration_ms = stored.duration_ms + excluded.duration_ms,
                cache_misses = stored.cache_misses + excluded.cache_misses,
                cache_hits = stored.cache_hits + excluded.cache_hits",
        )
        .bind(self.bucket)
        .bind(&self.node)
        .bind(self.recorder.name())
        .bind(&self.label)
        .bind(self.rate < 1.0)
        .bind(weight)
        .bind(metric(self.measurement.failed))
        .bind(metric(self.measurement.slow))
        .bind(metric(duration.is_some()))
        .bind(duration.unwrap_or_default() * weight)
        .bind(metric(self.measurement.cache_miss))
        .bind(metric(self.measurement.cache_hit && !self.measurement.cache_miss))
        .execute(db)
        .await?;
        Ok(())
    }
}

type AggregateRow = (String, f64, i64, bool, f64, f64, f64, f64, f64, f64);
type CardRow = (String, String, f64, i64, bool, f64, f64, f64, f64, f64, f64);

async fn snapshot_cards(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    since: i64,
) -> anyhow::Result<PulseCards> {
    let rows = sqlx::query_as::<_, CardRow>(
        "WITH labels AS (
            SELECT recorder,label,sum(count) AS count,sum(observed)::bigint AS observed,
                   bool_or(estimated) AS estimated,sum(failures) AS failures,sum(slow) AS slow,
                   sum(measured) AS measured,sum(duration_ms) AS duration_ms,
                   sum(cache_misses) AS cache_misses,sum(cache_hits) AS cache_hits
            FROM rf_pulse_minutes WHERE bucket >= $1 GROUP BY recorder,label
        ), scored AS (
            SELECT card, labels.*,
                CASE metric WHEN 'slow' THEN slow WHEN 'failures' THEN failures ELSE count END AS score
            FROM labels JOIN (VALUES
                ('top_requests','requests','count'),
                ('slow_requests','requests','slow'),
                ('slow_queries','queries','slow'),
                ('slow_jobs','slow_jobs','slow'),
                ('slow_outbound_requests','outbound_requests','slow'),
                ('exceptions','exceptions','failures'),
                ('cache','cache','count'),
                ('usage_requests','usage_requests','count'),
                ('usage_slow_requests','usage_requests','slow'),
                ('usage_jobs','usage_jobs','count')
            ) AS cards(card,recorder,metric) USING (recorder)
        ), ranked AS (
            SELECT scored.*,row_number() OVER (PARTITION BY card ORDER BY score DESC,label) AS rank
            FROM scored WHERE score > 0
        )
        SELECT card,label,count,observed,estimated,failures,slow,measured,duration_ms,cache_misses,cache_hits
        FROM ranked WHERE rank <= CASE WHEN card LIKE 'usage_%' THEN 10 ELSE 20 END ORDER BY card,rank",
    )
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;
    let mut cards = BTreeMap::<String, Vec<(String, Aggregate)>>::new();
    for (
        card,
        label,
        count,
        observed,
        estimated,
        failures,
        slow,
        measured,
        duration,
        misses,
        hits,
    ) in rows
    {
        cards.entry(card).or_default().push(convert((
            label, count, observed, estimated, failures, slow, measured, duration, misses, hits,
        )));
    }
    Ok(cards)
}

async fn snapshot_queues(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    since: i64,
) -> anyhow::Result<Vec<QueueActivity>> {
    let rows = sqlx::query_as::<_, (String, f64, f64, f64, f64, f64, bool)>(
        "SELECT label,
            COALESCE(sum(count) FILTER (WHERE recorder = 'queued_jobs'), 0),
            COALESCE(sum(count) FILTER (WHERE recorder = 'processing_jobs'), 0),
            COALESCE(sum(count-failures) FILTER (WHERE recorder = 'jobs'), 0),
            COALESCE(sum(count) FILTER (WHERE recorder = 'released_jobs'), 0),
            COALESCE(sum(failures) FILTER (WHERE recorder = 'jobs'), 0),
            bool_or(estimated)
         FROM rf_pulse_minutes WHERE bucket >= $1
           AND recorder IN ('jobs','queued_jobs','processing_jobs','released_jobs')
         GROUP BY label ORDER BY sum(count) DESC,label LIMIT 20",
    )
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(queue, queued, processing, completed, released, failed, estimated)| QueueActivity {
                queue,
                queued,
                processing,
                completed,
                released,
                failed,
                estimated,
            },
        )
        .collect())
}

fn convert(
    (
        name,
        count,
        observed,
        estimated,
        failures,
        slow,
        measured,
        total_duration_ms,
        cache_misses,
        cache_hits,
    ): AggregateRow,
) -> (String, Aggregate) {
    (
        name,
        Aggregate {
            count,
            observed,
            estimated,
            failures,
            slow,
            measured,
            total_duration_ms,
            cache_misses,
            cache_hits,
        },
    )
}

fn valid_threshold(value: f64) -> bool {
    (0.0..=86_400_000.0).contains(&value)
}

fn valid_metric_label(kind: Recorder, label: &str) -> bool {
    match kind {
        Recorder::UsageRequests | Recorder::UsageJobs => uuid::Uuid::parse_str(label).is_ok(),
        _ => valid_label(label, 120),
    }
}

fn valid_label(label: &str, limit: usize) -> bool {
    !label.is_empty()
        && label.len() <= limit
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./{}* :<>".contains(&byte))
}

fn bucket() -> i64 {
    Timestamp::now().as_second().div_euclid(60) * 60
}
