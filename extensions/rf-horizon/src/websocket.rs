//! WebSocket support for real-time dashboard updates

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures::{sink::SinkExt, stream::StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::time::{interval_at, Duration, Instant};

use crate::routes::{queue_error, queue_snapshot, AppState, QueueSnapshot, RouteResult};

/// WebSocket update message
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WsUpdate {
    /// Queue metrics update
    #[serde(rename = "metrics")]
    Metrics { data: MetricsUpdate },
    /// Worker status update
    #[serde(rename = "workers")]
    Workers { data: WorkersUpdate },
    /// Recent jobs update
    #[serde(rename = "recent_jobs")]
    RecentJobs { data: RecentJobsUpdate },
    /// System stats update
    #[serde(rename = "stats")]
    Stats { data: StatsUpdate },
    /// Heartbeat
    #[serde(rename = "heartbeat")]
    Heartbeat { timestamp: i64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsUpdate {
    pub queues: serde_json::Value,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkersUpdate {
    pub workers: Vec<serde_json::Value>,
    pub total: usize,
    pub active: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentJobsUpdate {
    pub jobs: Vec<serde_json::Value>,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsUpdate {
    pub total_jobs: u64,
    pub jobs_pending: u64,
    pub jobs_processing: u64,
    pub jobs_completed: u64,
    pub jobs_failed: u64,
    pub jobs_per_minute: f64,
}

/// The ungated legacy WebSocket entry point always denies access.
///
/// Mount [`crate::routes_with_gate`] to authorize upgrades and receive queue snapshots.
pub async fn ws_handler(_ws: WebSocketUpgrade, State(_state): State<Arc<AppState>>) -> Response {
    StatusCode::FORBIDDEN.into_response()
}

pub(crate) async fn authorized_ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> RouteResult<Response> {
    let initial = queue_snapshot(&state).await.map_err(queue_error)?;
    Ok(ws
        .max_message_size(4096)
        .max_frame_size(4096)
        .on_upgrade(move |socket| handle_socket(socket, state, initial)))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>, initial: QueueSnapshot) {
    let (mut sender, mut receiver) = socket.split();
    let msg = |snapshot: QueueSnapshot| {
        Message::Text(
            serde_json::json!({ "type": "queues", "data": snapshot })
                .to_string()
                .into(),
        )
    };
    if sender.send(msg(initial)).await.is_err() {
        return;
    }
    let period = Duration::from_secs(1);
    let mut updates = interval_at(Instant::now() + period, period);
    loop {
        tokio::select! {
            _ = updates.tick() => {
                match queue_snapshot(&state).await {
                    Ok(snapshot) => {
                        if sender.send(msg(snapshot)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                            code: 1011,
                            reason: "Queue backend unavailable".into(),
                        }))).await;
                        break;
                    }
                }
            }
            message = receiver.next() => match message {
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ws_update_serialization() {
        let update = WsUpdate::Heartbeat {
            timestamp: 1234567890,
        };

        let json = serde_json::to_string(&update).unwrap();
        assert!(json.contains("\"type\":\"heartbeat\""));
        assert!(json.contains("\"timestamp\":1234567890"));
    }

    #[test]
    fn test_stats_update_serialization() {
        let update = WsUpdate::Stats {
            data: StatsUpdate {
                total_jobs: 100,
                jobs_pending: 10,
                jobs_processing: 5,
                jobs_completed: 80,
                jobs_failed: 5,
                jobs_per_minute: 10.5,
            },
        };

        let json = serde_json::to_string(&update).unwrap();
        assert!(json.contains("\"type\":\"stats\""));
        assert!(json.contains("\"total_jobs\":100"));
    }
}
