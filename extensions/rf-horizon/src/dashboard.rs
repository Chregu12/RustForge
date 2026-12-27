//! Web dashboard for Horizon monitoring

use crate::{Horizon, LegacyGate};
use axum::{
    extract::State,
    response::{Html, IntoResponse},
    routing::get,
    Json, Router,
};
use serde_json::json;
use std::sync::Arc;

/// Dashboard state
#[derive(Clone)]
pub struct Dashboard {
    horizon: Horizon,
}

impl Dashboard {
    /// Create a new dashboard
    pub fn new(horizon: Horizon) -> Self {
        Self { horizon }
    }

    /// Build legacy dashboard routes with access denied.
    pub fn router(self) -> Router {
        self.router_with_gate(LegacyGate::new(|_| false))
    }

    /// Build routes for locally recorded dashboard state with an explicit gate.
    pub fn router_with_gate(self, gate: LegacyGate) -> Router {
        if !self.horizon.config.enable_dashboard {
            return Router::new();
        }
        let router = Router::new()
            .route("/", get(index_handler))
            .route("/api/status", get(status_handler))
            .route("/api/batches", get(batches_handler))
            .route("/api/failed-jobs", get(failed_jobs_handler))
            .route("/api/metrics", get(metrics_handler))
            .with_state(Arc::new(self));
        gate.protect(router)
    }
}

/// Starting the standalone legacy dashboard requires a request gate.
pub async fn serve(_horizon: Horizon, _addr: &str) -> anyhow::Result<()> {
    anyhow::bail!("The legacy Horizon dashboard requires an explicit request gate")
}

/// Serve the dashboard for locally recorded state with an explicit request gate.
pub async fn serve_with_gate(horizon: Horizon, addr: &str, gate: LegacyGate) -> anyhow::Result<()> {
    anyhow::ensure!(
        horizon.config.enable_dashboard,
        "The legacy Horizon dashboard is disabled"
    );
    serve_router(Dashboard::new(horizon).router_with_gate(gate), addr).await
}

pub(crate) async fn serve_router(app: Router, addr: &str) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!(
        "Horizon dashboard running on http://{}",
        listener.local_addr()?
    );
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index_handler() -> impl IntoResponse {
    Html(DASHBOARD_HTML)
}

async fn status_handler(State(dashboard): State<Arc<Dashboard>>) -> impl IntoResponse {
    let state = dashboard.horizon.state.read().await;
    Json(json!({
        "total_batches": state.batches.len(),
        "failed_jobs": state.failed_jobs.len(),
        "monitored_queues": dashboard.horizon.config.monitored_queues,
    }))
}

async fn batches_handler(State(dashboard): State<Arc<Dashboard>>) -> impl IntoResponse {
    let state = dashboard.horizon.state.read().await;
    Json(json!({ "batches": state.batches }))
}

async fn failed_jobs_handler(State(dashboard): State<Arc<Dashboard>>) -> impl IntoResponse {
    let state = dashboard.horizon.state.read().await;
    let jobs: Vec<_> = state
        .failed_jobs
        .iter()
        .map(|job| {
            json!({
                "id": job.id,
                "queue": job.queue,
                "job_name": job.job_name,
                "failed_at": job.failed_at,
            })
        })
        .collect();
    Json(json!({ "failed_jobs": jobs }))
}

async fn metrics_handler(State(dashboard): State<Arc<Dashboard>>) -> impl IntoResponse {
    let state = dashboard.horizon.state.read().await;
    let metrics: serde_json::Map<_, _> = state
        .metrics
        .iter()
        .map(|(queue, metric)| {
            (
                queue.clone(),
                json!({
                    "jobs_processed": metric.jobs_processed,
                    "jobs_failed": metric.jobs_failed,
                    "jobs_pending": metric.jobs_pending,
                    "updated_at": metric.updated_at,
                }),
            )
        })
        .collect();
    Json(json!({ "metrics": metrics }))
}

/// Dashboard HTML template
const DASHBOARD_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Horizon - Queue Dashboard</title>
    <style>
        * {
            margin: 0;
            padding: 0;
            box-sizing: border-box;
        }

        body {
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
            background: linear-gradient(135deg, #667eea 0%, #764ba2 100%);
            min-height: 100vh;
            padding: 2rem;
        }

        .container {
            max-width: 1200px;
            margin: 0 auto;
        }

        .header {
            color: white;
            margin-bottom: 2rem;
        }

        .header h1 {
            font-size: 2.5rem;
            margin-bottom: 0.5rem;
        }

        .header p {
            opacity: 0.9;
            font-size: 1.1rem;
        }

        .stats-grid {
            display: grid;
            grid-template-columns: repeat(auto-fit, minmax(250px, 1fr));
            gap: 1.5rem;
            margin-bottom: 2rem;
        }

        .stat-card {
            background: white;
            border-radius: 12px;
            padding: 1.5rem;
            box-shadow: 0 4px 6px rgba(0, 0, 0, 0.1);
        }

        .stat-card h3 {
            color: #667eea;
            font-size: 0.875rem;
            text-transform: uppercase;
            letter-spacing: 0.05em;
            margin-bottom: 0.5rem;
        }

        .stat-card .value {
            font-size: 2rem;
            font-weight: bold;
            color: #2d3748;
        }

        .panel {
            background: white;
            border-radius: 12px;
            padding: 2rem;
            box-shadow: 0 4px 6px rgba(0, 0, 0, 0.1);
            margin-bottom: 2rem;
        }

        .panel h2 {
            color: #2d3748;
            margin-bottom: 1.5rem;
            font-size: 1.5rem;
        }

        .batch-list, .job-list {
            list-style: none;
        }

        .batch-item, .job-item {
            padding: 1rem;
            border-bottom: 1px solid #e2e8f0;
            display: flex;
            justify-content: space-between;
            align-items: center;
        }

        .batch-item:last-child, .job-item:last-child {
            border-bottom: none;
        }

        .batch-name, .job-name {
            font-weight: 600;
            color: #2d3748;
        }

        .batch-progress {
            flex: 1;
            margin: 0 1rem;
        }

        .progress-bar {
            background: #e2e8f0;
            height: 8px;
            border-radius: 4px;
            overflow: hidden;
            margin-bottom: 0.25rem;
        }

        .progress-fill {
            background: linear-gradient(90deg, #667eea, #764ba2);
            height: 100%;
            transition: width 0.3s ease;
        }

        .progress-text {
            font-size: 0.75rem;
            color: #718096;
        }

        .status {
            padding: 0.25rem 0.75rem;
            border-radius: 12px;
            font-size: 0.75rem;
            font-weight: 600;
            text-transform: uppercase;
        }

        .status.completed {
            background: #c6f6d5;
            color: #22543d;
        }

        .status.processing {
            background: #bee3f8;
            color: #2c5282;
        }

        .status.failed {
            background: #fed7d7;
            color: #742a2a;
        }

        .status.pending {
            background: #feebc8;
            color: #7c2d12;
        }

        .empty-state {
            text-align: center;
            padding: 3rem;
            color: #718096;
        }

        .empty-state svg {
            width: 64px;
            height: 64px;
            margin-bottom: 1rem;
            opacity: 0.5;
        }

        .refresh-btn {
            background: #667eea;
            color: white;
            border: none;
            padding: 0.5rem 1rem;
            border-radius: 6px;
            cursor: pointer;
            font-size: 0.875rem;
            font-weight: 600;
            transition: background 0.2s;
        }

        .refresh-btn:hover {
            background: #5a67d8;
        }

        .metric-row {
            display: flex;
            justify-content: space-between;
            padding: 0.75rem 0;
            border-bottom: 1px solid #e2e8f0;
        }

        .metric-row:last-child {
            border-bottom: none;
        }

        .metric-label {
            color: #718096;
        }

        .metric-value {
            font-weight: 600;
            color: #2d3748;
        }
    </style>
</head>
<body>
    <div class="container">
        <div class="header">
            <h1>Horizon</h1>
            <p>Locally recorded queue state</p>
        </div>

        <div class="stats-grid">
            <div class="stat-card">
                <h3>Total Batches</h3>
                <div class="value" id="total-batches">0</div>
            </div>
            <div class="stat-card">
                <h3>Failed Jobs</h3>
                <div class="value" id="failed-jobs">0</div>
            </div>
            <div class="stat-card">
                <h3>Monitored Queues</h3>
                <div class="value" id="monitored-queues">0</div>
            </div>
        </div>

        <div class="panel">
            <div style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 1.5rem;">
                <h2>Active Batches</h2>
                <button class="refresh-btn" onclick="loadData()">Refresh</button>
            </div>
            <ul class="batch-list" id="batch-list">
                <li class="empty-state">
                    <div>No active batches</div>
                </li>
            </ul>
        </div>

        <div class="panel">
            <h2>Failed Jobs</h2>
            <ul class="job-list" id="job-list">
                <li class="empty-state">
                    <div>No failed jobs</div>
                </li>
            </ul>
        </div>

        <div class="panel">
            <h2>Queue Metrics</h2>
            <div id="metrics-container">
                <div class="empty-state">No metrics available</div>
            </div>
        </div>
    </div>

    <script>
        async function getJson(path) {
            const response = await fetch(path);
            if (!response.ok) throw new Error('Horizon status unavailable');
            return response.json();
        }

        function render(id, items, empty, tag) {
            const rows = (items.length ? items : [empty]).map(text => {
                const row = document.createElement(tag);
                row.textContent = text;
                return row;
            });
            document.getElementById(id).replaceChildren(...rows);
        }

        async function loadData() {
            try {
                const [status, batches, failures, metrics] = await Promise.all(
                    ['/api/status', '/api/batches', '/api/failed-jobs', '/api/metrics'].map(getJson)
                );
                document.getElementById('total-batches').textContent = status.total_batches;
                document.getElementById('failed-jobs').textContent = status.failed_jobs;
                document.getElementById('monitored-queues').textContent = status.monitored_queues.length;
                render('batch-list', Object.values(batches.batches).map(batch =>
                    `${batch.name} · ${batch.status} · ${batch.pending_jobs} pending`
                ), 'No recorded batches', 'li');
                render('job-list', failures.failed_jobs.map(job =>
                    `${job.job_name} · ${job.queue} · ${job.failed_at}`
                ), 'No recorded failed jobs', 'li');
                render('metrics-container', Object.entries(metrics.metrics).map(([queue, metric]) =>
                    `${queue} · ${metric.jobs_pending} pending · ${metric.jobs_processed} processed · ${metric.jobs_failed} failed`
                ), 'No recorded metrics', 'p');
            } catch {
                for (const id of ['total-batches', 'failed-jobs', 'monitored-queues']) {
                    document.getElementById(id).textContent = '—';
                }
                render('batch-list', [], 'Horizon status unavailable', 'li');
                render('job-list', [], 'Horizon status unavailable', 'li');
                render('metrics-container', [], 'Horizon status unavailable', 'p');
            }
        }

        loadData();
        setInterval(loadData, 10000);
    </script>
</body>
</html>
"#;
