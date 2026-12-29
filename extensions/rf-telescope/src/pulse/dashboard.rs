use axum::{
    extract::{OriginalUri, Query, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};

use crate::dashboard::{authorize, dashboard_page, javascript, no_cache, PulseQuery};

use super::Pulse;

impl Pulse {
    /// Mount the Pulse dashboard and its metrics API behind an explicit operator gate.
    /// This router can be served independently of Telescope debugging history.
    pub fn authorized_dashboard(
        &self,
        check: impl Fn(&Request) -> bool + Clone + Send + Sync + 'static,
    ) -> Router {
        authorize(
            Router::new()
                .route("/", get(index))
                .route(
                    "/dashboard.js",
                    get(|| async { javascript(include_str!("dashboard.js")) }),
                )
                .route(
                    "/pulse-panel.js",
                    get(|| async { javascript(include_str!("panel.js")) }),
                )
                .route("/api/pulse", get(snapshot))
                .layer(axum::middleware::map_response(no_cache))
                .with_state(self.clone()),
            check,
        )
    }
}

async fn index(OriginalUri(uri): OriginalUri) -> impl IntoResponse {
    dashboard_page(uri.path(), include_str!("dashboard.html"))
}

async fn snapshot(State(pulse): State<Pulse>, Query(query): Query<PulseQuery>) -> Response {
    match query.hours() {
        Ok(hours) => snapshot_response(&pulse, hours).await,
        Err(status) => status.into_response(),
    }
}

pub(crate) async fn snapshot_response(pulse: &Pulse, hours: i64) -> Response {
    match tokio::time::timeout(std::time::Duration::from_secs(3), pulse.snapshot(hours)).await {
        Ok(Ok(snapshot)) => Json(snapshot).into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
