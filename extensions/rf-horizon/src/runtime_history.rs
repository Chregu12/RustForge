//! Durable metadata for acknowledged Redis job attempts.

use crate::{JobMetricsSnapshot, MetricSnapshot};
use jiff::Timestamp;
use rf_queue::{JobOutcome, JobReservation};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::num::NonZeroUsize;

const LIMIT: isize = 500;
const RETENTION_SECONDS: i64 = 86_400;
const MAX_SNAPSHOTS: usize = 10_000;

#[derive(Clone)]
pub(crate) struct RuntimeHistory {
    connection: redis::aio::MultiplexedConnection,
    key: String,
    namespace: String,
    queue_namespace: String,
}

#[derive(Clone, Copy)]
pub(crate) enum SnapshotKind {
    Queue,
    Job,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobAttempt {
    pub id: String,
    pub job_type: String,
    pub queue: String,
    pub attempt: u32,
    pub outcome: AttemptOutcome,
    pub recorded_at: Timestamp,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Completed,
    Retrying,
    Failed,
}

impl JobAttempt {
    pub(crate) fn new(
        reservation: &JobReservation,
        outcome: &JobOutcome,
        duration_ms: u64,
        wait_ms: Option<u64>,
    ) -> Self {
        let job = reservation.metadata();
        Self {
            id: job.id.clone(),
            job_type: job.job_type.clone(),
            queue: job.queue.clone(),
            attempt: reservation.attempt_number(),
            outcome: match outcome {
                JobOutcome::Completed => AttemptOutcome::Completed,
                JobOutcome::Retry(_) => AttemptOutcome::Retrying,
                JobOutcome::Failed(_) => AttemptOutcome::Failed,
            },
            recorded_at: Timestamp::now(),
            duration_ms,
            wait_ms,
        }
    }
}

impl RuntimeHistory {
    pub(crate) async fn connect(url: &str, prefix: &str, supervisor: &str) -> anyhow::Result<Self> {
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(std::time::Duration::from_secs(3))
            .set_response_timeout(std::time::Duration::from_secs(3));
        let info = rf_tls::redis::connection_info(url)?;
        let connection = redis::Client::open(info)?
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        let namespace = format!("rf_horizon:{prefix}:{}:{supervisor}", supervisor.len());
        Ok(Self {
            connection,
            key: format!("{namespace}:history"),
            namespace,
            queue_namespace: format!("rf_horizon:wait:{}:{prefix}", prefix.len()),
        })
    }

    /// One notification slot per physical Redis queue across all supervisors.
    pub(crate) async fn claim_wait_alert(
        &self,
        queue: &str,
        cooldown_ms: u64,
    ) -> anyhow::Result<bool> {
        let mut connection = self.connection.clone();
        let claimed: Option<String> = redis::cmd("SET")
            .arg(format!("{}:{queue}", self.queue_namespace))
            .arg("1")
            .arg("NX")
            .arg("PX")
            .arg(cooldown_ms)
            .query_async(&mut connection)
            .await?;
        Ok(claimed.is_some())
    }

    pub(crate) async fn append(&self, attempt: JobAttempt) -> anyhow::Result<()> {
        let mut connection = self.connection.clone();
        let captured = attempt.recorded_at.as_microsecond();
        let cutoff = captured - RETENTION_SECONDS * 1_000_000;
        let payload = serde_json::to_string(&attempt)?;
        redis::pipe()
            .atomic()
            .cmd("ZADD")
            .arg(&self.key)
            .arg(captured)
            .arg(payload)
            .ignore()
            .cmd("ZREMRANGEBYSCORE")
            .arg(&self.key)
            .arg("-inf")
            .arg(cutoff)
            .ignore()
            .cmd("ZREMRANGEBYRANK")
            .arg(&self.key)
            .arg(0)
            .arg(-LIMIT - 1)
            .ignore()
            .cmd("EXPIRE")
            .arg(&self.key)
            .arg(RETENTION_SECONDS)
            .ignore()
            .query_async::<()>(&mut connection)
            .await?;
        Ok(())
    }

    fn snapshots_key(&self, kind: SnapshotKind) -> String {
        let suffix = match kind {
            SnapshotKind::Queue => "queue-snapshots",
            SnapshotKind::Job => "job-snapshots",
        };
        format!("{}:{suffix}", self.namespace)
    }

    pub(crate) async fn append_snapshot<T: Serialize>(
        &self,
        kind: SnapshotKind,
        snapshot: &T,
        retain: NonZeroUsize,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            retain.get() <= MAX_SNAPSHOTS,
            "Snapshot retention exceeds {MAX_SNAPSHOTS}"
        );
        let key = self.snapshots_key(kind);
        let payload = serde_json::to_string(snapshot)?;
        let mut connection = self.connection.clone();
        redis::pipe()
            .atomic()
            .cmd("LPUSH")
            .arg(&key)
            .arg(payload)
            .ignore()
            .cmd("LTRIM")
            .arg(&key)
            .arg(0)
            .arg(retain.get() - 1)
            .ignore()
            .query_async::<()>(&mut connection)
            .await?;
        Ok(())
    }

    pub(crate) async fn list_snapshots<T: DeserializeOwned>(
        &self,
        kind: SnapshotKind,
        limit: NonZeroUsize,
    ) -> anyhow::Result<Vec<T>> {
        let mut connection = self.connection.clone();
        let values: Vec<String> = redis::cmd("LRANGE")
            .arg(self.snapshots_key(kind))
            .arg(0)
            .arg(limit.get().min(MAX_SNAPSHOTS) - 1)
            .query_async(&mut connection)
            .await?;
        values
            .iter()
            .map(|value| serde_json::from_str(value).map_err(Into::into))
            .collect()
    }

    pub(crate) async fn clear_snapshots(&self, kind: SnapshotKind) -> anyhow::Result<()> {
        let mut connection = self.connection.clone();
        redis::cmd("DEL")
            .arg(self.snapshots_key(kind))
            .query_async::<()>(&mut connection)
            .await?;
        Ok(())
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<JobAttempt>> {
        let mut connection = self.connection.clone();
        let values: Vec<String> = redis::cmd("ZREVRANGE")
            .arg(&self.key)
            .arg(0)
            .arg(LIMIT - 1)
            .query_async(&mut connection)
            .await?;
        let now = Timestamp::now();
        let attempts = values
            .iter()
            .map(|value| serde_json::from_str::<JobAttempt>(value))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(attempts
            .into_iter()
            .filter(|item| now.duration_since(item.recorded_at).as_secs() < RETENTION_SECONDS)
            .collect())
    }
}

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};

use crate::{Horizon, LegacyGate, RedisSupervisor};

pub(crate) fn routes(horizon: Horizon, gate: LegacyGate) -> Router {
    controls(horizon.clone(), gate.clone()).merge(
        gate.protect(
            Router::new()
                .route("/horizon/api/runtime/supervisors", get(status))
                .with_state(horizon),
        ),
    )
}

pub(crate) fn controls(horizon: Horizon, gate: LegacyGate) -> Router {
    gate.protect(
        Router::new()
            .route("/horizon/api/runtime/history/{name}", get(history))
            .route("/horizon/api/runtime/history/{name}/{id}", get(detail))
            .route("/horizon/api/runtime/metrics/{name}", get(metrics))
            .route(
                "/horizon/api/runtime/queue-metrics/{name}",
                get(queue_metrics),
            )
            .route(
                "/horizon/api/runtime/queue-snapshots/{name}",
                get(queue_snapshots),
            )
            .route("/horizon/api/runtime/job-metrics/{name}", get(job_metrics))
            .route(
                "/horizon/api/runtime/job-snapshots/{name}",
                get(job_snapshots),
            )
            .route(
                "/horizon/api/runtime/supervisors/{name}/{action}",
                post(control),
            )
            .with_state(horizon),
    )
}

fn find<'a>(horizon: &'a Horizon, name: &str) -> Result<&'a RedisSupervisor, StatusCode> {
    horizon
        .redis_supervisors
        .iter()
        .find(|supervisor| supervisor.name() == name)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn status(State(horizon): State<Horizon>) -> Json<Vec<crate::RedisSupervisorSnapshot>> {
    Json(horizon.redis_supervisor_statuses().await)
}

#[derive(Deserialize)]
struct HistoryOptions {
    outcome: Option<AttemptOutcome>,
    limit: Option<usize>,
}

async fn recorded(horizon: &Horizon, name: &str) -> Result<Vec<JobAttempt>, StatusCode> {
    find(horizon, name)?
        .history()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn history(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
    Query(options): Query<HistoryOptions>,
) -> Result<Json<Vec<JobAttempt>>, StatusCode> {
    let limit = options
        .limit
        .unwrap_or(LIMIT as usize)
        .clamp(1, LIMIT as usize);
    let attempts = recorded(&horizon, &name)
        .await?
        .into_iter()
        .filter(|item| {
            options
                .outcome
                .is_none_or(|outcome| outcome == item.outcome)
        })
        .take(limit)
        .collect();
    Ok(Json(attempts))
}

async fn detail(
    State(horizon): State<Horizon>,
    Path((name, id)): Path<(String, String)>,
) -> Result<Json<Vec<JobAttempt>>, StatusCode> {
    let attempts = recorded(&horizon, &name)
        .await?
        .into_iter()
        .filter(|item| item.id == id)
        .collect::<Vec<_>>();
    if attempts.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(attempts))
}

async fn metrics(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let attempts = recorded(&horizon, &name).await?;
    let completed = attempts
        .iter()
        .filter(|item| item.outcome == AttemptOutcome::Completed)
        .count();
    let failed = attempts
        .iter()
        .filter(|item| item.outcome == AttemptOutcome::Failed)
        .count();
    let duration_sum = attempts
        .iter()
        .map(|item| item.duration_ms as f64)
        .sum::<f64>();
    let average = (!attempts.is_empty()).then(|| duration_sum / attempts.len() as f64);
    Ok(Json(serde_json::json!({
        "completed": completed,
        "failed": failed,
        "retrying": attempts.len() - completed - failed,
        "average_duration_ms": average,
    })))
}

async fn queue_metrics(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
) -> Result<Json<std::collections::HashMap<String, crate::QueueMetrics>>, StatusCode> {
    find(&horizon, &name)?
        .queue_metrics()
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

#[derive(Deserialize)]
struct SnapshotOptions {
    limit: Option<NonZeroUsize>,
}

impl SnapshotOptions {
    fn limit(self) -> Result<NonZeroUsize, StatusCode> {
        let limit = self.limit.unwrap_or(NonZeroUsize::new(24).unwrap());
        if limit.get() > 200 {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(limit)
    }
}

async fn queue_snapshots(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
    Query(options): Query<SnapshotOptions>,
) -> Result<Json<Vec<MetricSnapshot>>, StatusCode> {
    find(&horizon, &name)?
        .queue_snapshots(options.limit()?)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn job_metrics(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
) -> Result<Json<JobMetricsSnapshot>, StatusCode> {
    find(&horizon, &name)?
        .job_metrics()
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn job_snapshots(
    State(horizon): State<Horizon>,
    Path(name): Path<String>,
    Query(options): Query<SnapshotOptions>,
) -> Result<Json<Vec<JobMetricsSnapshot>>, StatusCode> {
    find(&horizon, &name)?
        .job_snapshots(options.limit()?)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn control(
    State(horizon): State<Horizon>,
    Path((name, action)): Path<(String, String)>,
) -> Result<StatusCode, StatusCode> {
    let supervisor = find(&horizon, &name)?;
    let accepted = match action.as_str() {
        "pause" => supervisor.set_paused(true).await,
        "resume" => supervisor.set_paused(false).await,
        "terminate" => supervisor.request_stop(),
        "rebalance" => supervisor.request_rebalance(),
        "maintenance-on" | "maintenance-off" => {
            supervisor.set_maintenance(action == "maintenance-on").await;
            true
        }
        _ => return Err(StatusCode::NOT_FOUND),
    };
    if accepted {
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(StatusCode::CONFLICT)
    }
}
