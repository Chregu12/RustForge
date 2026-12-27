//! Request-gated HTTP routes for the legacy Horizon dashboard.

use crate::{metrics::JobHistoryEntry, telemetry, Horizon, LegacyGate};
use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        Path, Query, State,
    },
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rf_jobs::{FailedJob, JobPayload, QueueError, QueueManager};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub horizon: Horizon,
    pub queue_manager: QueueManager,
}

impl AppState {
    /// Create application state.
    pub fn new(horizon: Horizon, queue_manager: QueueManager) -> Self {
        Self {
            horizon,
            queue_manager,
        }
    }
}

/// Build legacy routes with access denied. Use [`routes_with_gate`] to authorize requests.
pub fn routes(state: AppState) -> Router {
    routes_with_gate(state, LegacyGate::new(|_| false))
}

/// Build legacy routes with an explicit application authorization gate.
pub fn routes_with_gate(state: AppState, gate: LegacyGate) -> Router {
    if !state.horizon.config.enable_dashboard {
        return Router::new();
    }

    let runtime = crate::runtime_history::controls(state.horizon.clone(), gate.clone());
    let router = Router::new()
        .route("/horizon", get(dashboard_handler))
        .route("/horizon/jobs", get(ready_jobs_handler))
        .route("/horizon/jobs/{id}", get(job_detail_page))
        .route("/horizon/failed", get(failed_jobs_handler))
        .route("/horizon/ws", get(crate::websocket::authorized_ws_handler))
        .route("/horizon/api/stats", get(stats_handler))
        .route("/horizon/api/workload", get(stats_handler))
        .route("/horizon/api/metrics", get(telemetry::metrics))
        .route("/horizon/api/metrics/{queue}", get(queue_metrics_handler))
        .route("/horizon/api/jobs", get(ready_jobs_api))
        .route("/horizon/api/jobs/recent", get(telemetry::recent_jobs))
        .route("/horizon/api/jobs/pending", get(ready_jobs_api))
        .route(
            "/horizon/api/jobs/completed",
            get(telemetry::completed_jobs),
        )
        .route(
            "/horizon/api/jobs/{id}",
            get(telemetry::job_details).delete(unsupported),
        )
        .route("/horizon/api/jobs/{id}/retry", post(retry_failed))
        .route("/horizon/api/jobs/tag/{tag}", get(unsupported))
        .route(
            "/horizon/api/failed",
            get(failed_jobs_api).delete(flush_failed),
        )
        .route(
            "/horizon/api/failed/{id}",
            get(failed_job_details).delete(forget_failed),
        )
        .route("/horizon/api/failed/{id}/retry", post(retry_failed))
        .route("/horizon/api/failed/retry-all", post(unsupported))
        .route("/horizon/api/failed/batch-retry", post(batch_retry))
        .route(
            "/horizon/api/failed/batch-delete",
            axum::routing::delete(batch_delete),
        )
        .route("/horizon/api/workers", get(telemetry::workers))
        .route("/horizon/api/masters", get(unsupported))
        .route("/horizon/api/supervisors", get(telemetry::supervisors))
        .route(
            "/horizon/api/supervisors/{name}",
            get(telemetry::supervisor),
        )
        .route("/horizon/api/monitoring", get(telemetry::monitoring))
        .with_state(Arc::new(state));

    gate.protect(router).merge(runtime)
}

async fn dashboard_handler() -> Html<&'static str> {
    Html(include_str!("../views/dashboard.html"))
}

async fn job_detail_page() -> Html<&'static str> {
    Html(include_str!("../views/job_detail.html"))
}

async fn failed_jobs_handler() -> Html<&'static str> {
    Html(include_str!("../views/failed_jobs.html"))
}

async fn ready_jobs_handler() -> Html<&'static str> {
    Html(include_str!("../views/jobs_list.html"))
}

async fn unsupported() -> RouteError {
    RouteError::new(
        StatusCode::NOT_IMPLEMENTED,
        "This operation is unavailable on the legacy Horizon dashboard",
    )
}

pub(crate) type RouteResult<T> = Result<T, RouteError>;

pub(crate) struct RouteError {
    status: StatusCode,
    message: &'static str,
}

impl RouteError {
    pub(crate) fn new(status: StatusCode, message: &'static str) -> Self {
        Self { status, message }
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn queue_status(error: &QueueError) -> StatusCode {
    match error {
        QueueError::JobNotFound(_) | QueueError::QueueNotFound(_) => StatusCode::NOT_FOUND,
        QueueError::ConnectionError(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn queue_error(error: QueueError) -> RouteError {
    let status = queue_status(&error);
    let message = match status {
        StatusCode::NOT_FOUND => "Horizon resource not found",
        StatusCode::SERVICE_UNAVAILABLE => "Queue backend unavailable",
        _ => "Horizon queue operation failed",
    };
    RouteError::new(status, message)
}

fn parse_job_id(id: &str) -> RouteResult<Uuid> {
    Uuid::parse_str(id)
        .map_err(|_| RouteError::new(StatusCode::BAD_REQUEST, "Invalid job identifier"))
}

/// Ready-list depth for one configured rf-jobs queue.
#[derive(Serialize)]
struct ReadyQueue {
    name: String,
    size: u64,
}

/// A snapshot containing only counts the legacy backend can measure.
#[derive(Serialize)]
pub(crate) struct QueueSnapshot {
    jobs_pending: u64,
    queues: Vec<ReadyQueue>,
}

pub(crate) async fn queue_snapshot(state: &AppState) -> Result<QueueSnapshot, QueueError> {
    let names: BTreeSet<_> = state.horizon.config.monitored_queues.iter().collect();
    let mut snapshot = QueueSnapshot {
        jobs_pending: 0,
        queues: Vec::with_capacity(names.len()),
    };
    for name in names {
        let size = state.queue_manager.size(name).await?;
        snapshot.jobs_pending = snapshot.jobs_pending.saturating_add(size);
        snapshot.queues.push(ReadyQueue {
            name: name.clone(),
            size,
        });
    }
    Ok(snapshot)
}

async fn stats_handler(State(state): State<Arc<AppState>>) -> RouteResult<Json<QueueSnapshot>> {
    queue_snapshot(&state).await.map(Json).map_err(queue_error)
}

async fn queue_metrics_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> RouteResult<Json<ReadyQueue>> {
    if !state.horizon.config.monitored_queues.contains(&name) {
        return Err(RouteError::new(
            StatusCode::NOT_FOUND,
            "Queue is not monitored",
        ));
    }
    let size = state.queue_manager.size(&name).await.map_err(queue_error)?;
    Ok(Json(ReadyQueue { name, size }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailedPageQuery {
    #[serde(default = "default_page")]
    page: usize,
    #[serde(default = "default_per_page")]
    per_page: usize,
}

struct PageBounds {
    number: usize,
    size: usize,
    offset: usize,
}

impl PageBounds {
    fn new(number: usize, size: usize) -> RouteResult<Self> {
        if number == 0 || !(1..=100).contains(&size) {
            return Err(RouteError::new(
                StatusCode::BAD_REQUEST,
                "Use page >= 1 and per_page between 1 and 100",
            ));
        }
        let offset = (number - 1)
            .checked_mul(size)
            .filter(|offset| {
                offset
                    .checked_add(size - 1)
                    .is_some_and(|end| i64::try_from(end).is_ok())
            })
            .ok_or_else(|| {
                RouteError::new(StatusCode::BAD_REQUEST, "Page offset is out of range")
            })?;
        Ok(Self {
            number,
            size,
            offset,
        })
    }

    fn response<T>(&self, total: u64, jobs: Vec<T>) -> Json<JobsPage<T>> {
        Json(JobsPage {
            jobs,
            total,
            page: self.number,
            per_page: self.size,
            total_pages: total.div_ceil(self.size as u64),
        })
    }
}

#[derive(Serialize)]
struct JobsPage<T> {
    jobs: Vec<T>,
    total: u64,
    page: usize,
    per_page: usize,
    total_pages: u64,
}

fn invalid_query(err: QueryRejection) -> RouteError {
    RouteError::new(err.status(), "Invalid job list query")
}

async fn ready_jobs_api(
    State(state): State<Arc<AppState>>,
    query: Result<Query<JobsQuery>, QueryRejection>,
) -> RouteResult<Json<JobsPage<JobInfo>>> {
    let Query(query) = query.map_err(invalid_query)?;
    let bounds = PageBounds::new(query.page, query.per_page)?;
    if query.search.is_some()
        || query
            .status
            .as_deref()
            .is_some_and(|status| !matches!(status, "ready" | "pending"))
    {
        return Err(RouteError::new(
            StatusCode::BAD_REQUEST,
            "This view lists ready jobs without search",
        ));
    }
    let monitored = &state.horizon.config.monitored_queues;
    let queue = match query.queue.as_ref() {
        Some(queue) if monitored.contains(queue) => queue,
        Some(_) => {
            return Err(RouteError::new(
                StatusCode::NOT_FOUND,
                "Queue is not monitored",
            ))
        }
        None => monitored.first().ok_or_else(|| {
            RouteError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "No ready queue is configured",
            )
        })?,
    };
    let (total, jobs) = state
        .queue_manager
        .ready_page(queue, bounds.offset, bounds.size)
        .await
        .map_err(queue_error)?;
    let jobs = jobs
        .iter()
        .map(|job| JobInfo {
            status: "ready".into(),
            ..JobInfo::from(job)
        })
        .collect();
    Ok(bounds.response(total, jobs))
}

async fn failed_jobs_api(
    State(state): State<Arc<AppState>>,
    query: Result<Query<FailedPageQuery>, QueryRejection>,
) -> RouteResult<Json<JobsPage<FailedJobInfo>>> {
    let Query(query) = query.map_err(invalid_query)?;
    let bounds = PageBounds::new(query.page, query.per_page)?;
    let (total, jobs) = state
        .queue_manager
        .failed_page(bounds.offset, bounds.size)
        .await
        .map_err(queue_error)?;
    let jobs = jobs.iter().map(FailedJobInfo::from).collect();
    Ok(bounds.response(total, jobs))
}

async fn failed_job_details(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> RouteResult<Json<FailedJobInfo>> {
    let id = parse_job_id(&id)?;
    let failed = state
        .queue_manager
        .failed_jobs()
        .await
        .map_err(queue_error)?;
    failed
        .iter()
        .find(|job| job.payload.id == id)
        .map(|job| Json(FailedJobInfo::from(job)))
        .ok_or_else(|| queue_error(QueueError::JobNotFound(id)))
}

async fn retry_failed(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> RouteResult<Json<Value>> {
    let id = parse_job_id(&id)?;
    state
        .queue_manager
        .retry_failed(id)
        .await
        .map_err(queue_error)?;
    Ok(Json(json!({ "success": true })))
}

async fn flush_failed(State(state): State<Arc<AppState>>) -> RouteResult<StatusCode> {
    state
        .queue_manager
        .clear_failed()
        .await
        .map_err(queue_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn forget_failed(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> RouteResult<StatusCode> {
    let id = parse_job_id(&id)?;
    state
        .queue_manager
        .forget_failed(id)
        .await
        .map_err(queue_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn batch_retry(
    State(state): State<Arc<AppState>>,
    request: Result<Json<BatchRetryRequest>, JsonRejection>,
) -> RouteResult<Response> {
    let Json(request) =
        request.map_err(|err| RouteError::new(err.status(), "Invalid batch request"))?;
    Ok(failed_batch(&state, request.job_ids, FailedOperation::Retry).await)
}

async fn batch_delete(
    State(state): State<Arc<AppState>>,
    request: Result<Json<BatchDeleteRequest>, JsonRejection>,
) -> RouteResult<Response> {
    let Json(request) =
        request.map_err(|err| RouteError::new(err.status(), "Invalid batch request"))?;
    Ok(failed_batch(&state, request.job_ids, FailedOperation::Forget).await)
}

#[derive(Clone, Copy)]
enum FailedOperation {
    Retry,
    Forget,
}

async fn failed_batch(state: &AppState, ids: Vec<Uuid>, operation: FailedOperation) -> Response {
    // Each operation looks up an ID in the backend's failed-job list.
    if ids.is_empty() || ids.len() > 100 {
        return RouteError::new(StatusCode::BAD_REQUEST, "Provide 1 to 100 failed job IDs")
            .into_response();
    }

    let mut applied = 0;
    let mut errors = 0;
    let mut status = StatusCode::OK;
    for id in ids {
        let result = match operation {
            FailedOperation::Retry => state.queue_manager.retry_failed(id).await,
            FailedOperation::Forget => state.queue_manager.forget_failed(id).await,
        };
        match result {
            Ok(()) => applied += 1,
            Err(error) => {
                errors += 1;
                let failure = queue_status(&error);
                if failure.as_u16() > status.as_u16() {
                    status = failure;
                }
            }
        }
    }
    let count = match operation {
        FailedOperation::Retry => "retried",
        FailedOperation::Forget => "deleted",
    };
    (
        status,
        Json(json!({ "success": errors == 0, (count): applied, "errors": errors })),
    )
        .into_response()
}

/// Query parameters for jobs list
#[derive(Debug, Deserialize)]
pub struct JobsQuery {
    #[serde(default)]
    pub queue: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default = "default_page")]
    pub page: usize,
    #[serde(default = "default_per_page")]
    pub per_page: usize,
    #[serde(default)]
    pub search: Option<String>,
}

fn default_page() -> usize {
    1
}

fn default_per_page() -> usize {
    20
}

/// Stats API response
#[derive(Debug, Serialize)]
pub struct StatsResponse {
    pub total_jobs: u64,
    pub jobs_pending: u64,
    pub jobs_processing: u64,
    pub jobs_completed: u64,
    pub jobs_failed: u64,
    pub jobs_per_minute: f64,
    pub queues: Vec<QueueStat>,
}

#[derive(Debug, Serialize)]
pub struct QueueStat {
    pub name: String,
    pub size: u64,
    pub throughput: f64,
}

/// Jobs list response
#[derive(Debug, Serialize)]
pub struct JobsResponse {
    pub jobs: Vec<JobInfo>,
    pub total: usize,
    pub page: usize,
    pub per_page: usize,
    pub total_pages: usize,
}

#[derive(Debug, Serialize)]
pub struct JobInfo {
    pub id: String,
    pub queue: String,
    pub job_type: String,
    pub status: String,
    pub attempt: u32,
    pub max_attempts: u32,
    pub dispatched_at: String,
    pub available_at: String,
}

impl From<&JobPayload> for JobInfo {
    fn from(payload: &JobPayload) -> Self {
        Self {
            id: payload.id.to_string(),
            queue: payload.queue.clone(),
            job_type: payload.job_type.clone(),
            status: if payload.attempt > 0 {
                "retrying".to_string()
            } else {
                "pending".to_string()
            },
            attempt: payload.attempt,
            max_attempts: payload.max_attempts,
            dispatched_at: payload.dispatched_at.to_rfc3339(),
            available_at: payload.available_at.to_rfc3339(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct JobDetailResponse {
    pub id: String,
    pub queue: String,
    pub job_type: String,
    pub status: String,
    pub payload: serde_json::Value,
    pub attempt: u32,
    pub max_attempts: u32,
    pub dispatched_at: String,
    pub available_at: String,
    pub history: Vec<JobHistoryEntry>,
}

/// Failed jobs response
#[derive(Debug, Serialize)]
pub struct FailedJobsResponse {
    pub jobs: Vec<FailedJobInfo>,
    pub total: usize,
}

#[derive(Debug, Serialize)]
pub struct FailedJobInfo {
    pub id: String,
    pub queue: String,
    pub job_type: String,
    #[serde(skip_serializing)]
    pub error: String,
    pub failed_at: String,
    #[serde(skip_serializing)]
    pub payload: serde_json::Value,
}

impl From<&FailedJob> for FailedJobInfo {
    fn from(failed: &FailedJob) -> Self {
        Self {
            id: failed.payload.id.to_string(),
            queue: failed.payload.queue.clone(),
            job_type: failed.payload.job_type.clone(),
            error: "Job failed".into(),
            failed_at: failed.failed_at.to_rfc3339(),
            payload: serde_json::Value::Null,
        }
    }
}

/// Batch retry request
#[derive(Debug, Deserialize)]
pub struct BatchRetryRequest {
    pub job_ids: Vec<Uuid>,
}

/// Batch delete request
#[derive(Debug, Deserialize)]
pub struct BatchDeleteRequest {
    pub job_ids: Vec<Uuid>,
}

/// Application error types
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Internal error: {0}")]
    Internal(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, error_message) = match self {
            AppError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            AppError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            AppError::Internal(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Horizon request failed".into(),
            ),
        };

        let body = Json(json!({
            "error": error_message
        }));

        (status, body).into_response()
    }
}
