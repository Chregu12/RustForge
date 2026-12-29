//! Redacted, locally observed data for the gated legacy routes.

use crate::{
    collector::HISTORY_LIMIT,
    routes::{queue_error, queue_snapshot, AppState, RouteError, RouteResult},
    Horizon, JobHistoryEntry, JobHistoryStatus, MetricsCollector, RedisSupervisorSnapshot,
    WorkerInfo, WorkerProcess, WorkerStatus,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Map, Value};
use std::sync::Arc;

const JOB_LIST_LIMIT: usize = 100;

fn collector(state: &AppState) -> RouteResult<&MetricsCollector> {
    state.horizon.collector().ok_or_else(|| {
        RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Horizon metrics collector is not configured",
        )
    })
}

async fn recorded_metrics(state: &AppState, collector: &MetricsCollector) -> Map<String, Value> {
    collector
        .get_metrics()
        .await
        .into_iter()
        .filter(|(queue, _)| state.horizon.config.monitored_queues.contains(queue))
        .map(|(queue, metric)| {
            (
                queue,
                json!({
                    "jobs_processed": metric.jobs_processed,
                    "jobs_failed": metric.jobs_failed,
                    "jobs_processing": metric.jobs_processing,
                    "average_processing_time_ms": metric.average_processing_time_ms,
                    "throughput_per_minute": metric.throughput_per_minute,
                    "updated_at": metric.updated_at,
                }),
            )
        })
        .collect()
}

pub(crate) async fn metrics(State(state): State<Arc<AppState>>) -> RouteResult<Json<Value>> {
    let metrics = recorded_metrics(&state, collector(&state)?).await;
    Ok(Json(json!({ "metrics": metrics })))
}

fn job_view(entry: &JobHistoryEntry) -> Value {
    json!({
        "id": entry.id,
        "queue": entry.queue,
        "job_type": entry.job_name,
        "status": entry.status,
        "started_at": entry.started_at,
        "completed_at": entry.completed_at,
    })
}

async fn history(state: &AppState, completed_only: bool) -> RouteResult<Json<Value>> {
    let history = collector(state)?.get_job_history(HISTORY_LIMIT).await;
    let jobs: Vec<_> = history
        .iter()
        .filter(|entry| state.horizon.config.monitored_queues.contains(&entry.queue))
        .filter(|entry| !completed_only || entry.status == JobHistoryStatus::Completed)
        .take(JOB_LIST_LIMIT)
        .map(job_view)
        .collect();
    Ok(Json(json!({ "jobs": jobs })))
}

pub(crate) async fn recent_jobs(State(state): State<Arc<AppState>>) -> RouteResult<Json<Value>> {
    history(&state, false).await
}

pub(crate) async fn completed_jobs(State(state): State<Arc<AppState>>) -> RouteResult<Json<Value>> {
    history(&state, true).await
}

pub(crate) async fn job_details(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> RouteResult<Json<Value>> {
    let job = collector(&state)?
        .get_job(&id, &state.horizon.config.monitored_queues)
        .await
        .ok_or_else(|| {
            RouteError::new(StatusCode::NOT_FOUND, "Job not found in recorded history")
        })?;
    Ok(Json(job_view(&job)))
}

async fn monitored_supervisors(horizon: &Horizon) -> Vec<RedisSupervisorSnapshot> {
    horizon
        .redis_supervisor_statuses()
        .await
        .into_iter()
        .filter(|supervisor| horizon.config.monitored_queues.contains(&supervisor.queue))
        .collect()
}

fn redis_worker_view(worker: &WorkerProcess) -> Value {
    json!({
        "source": "redis_supervisor",
        "id": worker.id,
        "name": worker.name,
        "supervisor": worker.supervisor,
        "queue": worker.queue,
        "status": worker.status,
        "jobs_processed": worker.jobs_processed,
        "jobs_failed": worker.jobs_failed,
        "started_at": worker.started_at,
        "current_job": worker.current_job.as_ref().map(|job| json!({
            "id": job.id,
            "job_type": job.name,
            "started_at": job.started_at,
        })),
    })
}

fn collector_worker_view(worker: &WorkerInfo) -> Value {
    let status = match worker.status {
        WorkerStatus::Idle => "idle",
        WorkerStatus::Processing { .. } => "processing",
        WorkerStatus::Paused => "paused",
        WorkerStatus::Stopped => "stopped",
    };
    json!({
        "source": "collector",
        "id": worker.id,
        "queue": worker.queue,
        "status": status,
        "jobs_processed": worker.jobs_processed,
        "started_at": worker.started_at,
        "last_activity": worker.last_activity,
    })
}

async fn worker_views(
    state: &AppState,
    supervisors: &[RedisSupervisorSnapshot],
) -> RouteResult<Vec<Value>> {
    let mut workers: Vec<_> = supervisors
        .iter()
        .flat_map(|supervisor| supervisor.workers.iter().map(redis_worker_view))
        .collect();
    if let Some(collector) = state.horizon.collector() {
        workers.extend(
            collector
                .get_workers()
                .await
                .iter()
                .filter(|worker| {
                    state
                        .horizon
                        .config
                        .monitored_queues
                        .contains(&worker.queue)
                })
                .map(collector_worker_view),
        );
    } else if supervisors.is_empty() {
        return Err(RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "No Horizon collector or monitored Redis supervisor is configured",
        ));
    }
    Ok(workers)
}

pub(crate) async fn workers(State(state): State<Arc<AppState>>) -> RouteResult<Json<Value>> {
    let supervisors = monitored_supervisors(&state.horizon).await;
    let workers = worker_views(&state, &supervisors).await?;
    Ok(Json(json!({ "workers": workers })))
}

fn supervisor_view(supervisor: &RedisSupervisorSnapshot) -> Value {
    json!({
        "name": supervisor.name,
        "queue": supervisor.queue,
        "phase": supervisor.phase,
        "min_processes": supervisor.min_processes,
        "max_processes": supervisor.max_processes,
        "max_attempts": supervisor.max_attempts,
        "timeout_seconds": supervisor.timeout_seconds,
        "history_error": supervisor.history_error,
        "maintenance": supervisor.maintenance,
        "scaling_error": supervisor.scaling_error,
        "queues": supervisor.queues,
        "started_at": supervisor.started_at,
        "workers": supervisor.workers.iter().map(redis_worker_view).collect::<Vec<_>>(),
    })
}

pub(crate) async fn supervisors(State(state): State<Arc<AppState>>) -> Json<Value> {
    let supervisors = monitored_supervisors(&state.horizon).await;
    Json(json!({ "supervisors": supervisors.iter().map(supervisor_view).collect::<Vec<_>>() }))
}

pub(crate) async fn supervisor(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> RouteResult<Json<Value>> {
    let supervisors = monitored_supervisors(&state.horizon).await;
    supervisors
        .iter()
        .find(|supervisor| supervisor.name == name)
        .map(|supervisor| Json(supervisor_view(supervisor)))
        .ok_or_else(|| RouteError::new(StatusCode::NOT_FOUND, "Redis supervisor not found"))
}

pub(crate) async fn monitoring(State(state): State<Arc<AppState>>) -> RouteResult<Json<Value>> {
    let supervisors = monitored_supervisors(&state.horizon).await;
    let workers = worker_views(&state, &supervisors).await?;
    let ready = queue_snapshot(&state).await.map_err(queue_error)?;
    let mut response = json!({
        "ready": ready,
        "workers": workers,
        "supervisors": supervisors.iter().map(supervisor_view).collect::<Vec<_>>(),
    });
    if let Some(collector) = state.horizon.collector() {
        response["metrics"] = Value::Object(recorded_metrics(&state, collector).await);
    }
    Ok(Json(response))
}
