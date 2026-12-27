//! Redis-backed supervision of independently running Horizon replicas.

use std::{future::Future, time::Duration};

use anyhow::{ensure, Result};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use redis::aio::MultiplexedConnection;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{LegacyGate, RedisSupervisor, RedisSupervisorPhase};

const LIVE_MS: u64 = 10_000;
const COMMAND_MS: u64 = 15_000;
const ACK_MS: u64 = 60_000;
const TICK: Duration = Duration::from_millis(250);

const HEARTBEAT: &str = "
local time = redis.call('TIME')
local now = time[1] * 1000 + math.floor(time[2] / 1000)
redis.call('SET', KEYS[2], ARGV[2], 'PX', ARGV[3])
redis.call('ZADD', KEYS[1], now + tonumber(ARGV[3]), ARGV[1])
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now)
redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[3]) * 2)
";

const SEND: &str = "
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
if redis.call('SET', KEYS[2], ARGV[1], 'NX', 'PX', ARGV[2]) then return 1 end
return -1
";

const COMPLETE: &str = "
if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
redis.call('SET', KEYS[2], ARGV[2], 'PX', ARGV[3])
redis.call('DEL', KEYS[1])
return 1
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetReplica {
    /// Unique process incarnation. Reconnects receive a new identifier.
    pub id: Uuid,
    pub name: String,
    pub supervisor: String,
    #[serde(default)]
    pub phase: RedisSupervisorPhase,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetCommand {
    Pause,
    Resume,
    Rebalance,
    Terminate,
    EnterMaintenance,
    ExitMaintenance,
}

#[derive(Debug, thiserror::Error)]
enum SendRejected {
    #[error("Horizon replica is offline")]
    Offline,
    #[error("Horizon replica already has a pending command")]
    Busy,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Envelope {
    id: Uuid,
    command: FleetCommand,
}

/// Redis-backed operator client. Expose it only to an authorized control plane.
#[derive(Clone)]
pub struct SupervisorFleet {
    connection: MultiplexedConnection,
    namespace: String,
}

impl SupervisorFleet {
    pub async fn connect(url: &str, namespace: &str) -> Result<Self> {
        ensure!(
            !namespace.is_empty()
                && namespace.len() <= 128
                && namespace
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)),
            "Invalid Horizon fleet namespace"
        );
        let info = rf_tls::redis::connection_info(url)?;
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(Duration::from_secs(3))
            .set_response_timeout(Duration::from_secs(3));
        let connection = redis::Client::open(info)?
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        Ok(Self {
            connection,
            // Keep the keys involved in each Lua transaction in the same slot.
            namespace: format!("rf_horizon:fleet:{{{namespace}}}"),
        })
    }

    fn key(&self, suffix: impl std::fmt::Display) -> String {
        format!("{}:{suffix}", self.namespace)
    }

    fn replica_key(&self, replica: Uuid) -> String {
        self.key(format_args!("{replica}:live"))
    }

    fn mailbox_key(&self, replica: Uuid) -> String {
        self.key(format_args!("{replica}:mailbox"))
    }

    fn ack_key(&self, command: Uuid) -> String {
        self.key(format_args!("{command}:ack"))
    }

    /// List registered live replicas without issuing Redis KEYS.
    pub async fn replicas(&self) -> Result<Vec<FleetReplica>> {
        let mut connection = self.connection.clone();
        let ids: Vec<String> = redis::cmd("ZRANGE")
            .arg(self.key("replicas"))
            .arg(0)
            .arg(-1)
            .query_async(&mut connection)
            .await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys = ids
            .iter()
            .map(|id| Uuid::parse_str(id).map(|id| self.replica_key(id)))
            .collect::<Result<Vec<_>, _>>()?;
        let values: Vec<Option<String>> = redis::cmd("MGET")
            .arg(keys)
            .query_async(&mut connection)
            .await?;
        Ok(values
            .into_iter()
            .flatten()
            .map(|value| serde_json::from_str(&value))
            .collect::<Result<_, _>>()?)
    }

    /// Queue one command for a live replica. Its mailbox holds one command at a
    /// time. Use `acknowledgement` before sending the next command for a replica.
    pub async fn send(&self, replica: Uuid, command: FleetCommand) -> Result<Uuid> {
        let envelope = Envelope {
            id: Uuid::new_v4(),
            command,
        };
        let mut connection = self.connection.clone();
        let result: i32 = redis::Script::new(SEND)
            .key(self.replica_key(replica))
            .key(self.mailbox_key(replica))
            .arg(serde_json::to_string(&envelope)?)
            .arg(COMMAND_MS)
            .invoke_async(&mut connection)
            .await?;
        match result {
            0 => Err(SendRejected::Offline.into()),
            -1 => Err(SendRejected::Busy.into()),
            1 => Ok(envelope.id),
            other => anyhow::bail!("Unexpected Horizon mailbox response {other}"),
        }
    }

    /// Retrieve a short-lived acknowledgement. `true` means the local supervisor
    /// accepted the command. A graceful termination can still be draining.
    pub async fn acknowledgement(&self, command: Uuid) -> Result<Option<bool>> {
        let mut connection = self.connection.clone();
        let value: Option<u8> = redis::cmd("GET")
            .arg(self.ack_key(command))
            .query_async(&mut connection)
            .await?;
        Ok(value.map(|value| value == 1))
    }

    /// Publish the fleet API behind the application's Horizon operator gate.
    pub fn operator_routes(&self, gate: LegacyGate) -> Router {
        gate.protect(
            Router::new()
                .route("/horizon/api/fleet/replicas", get(list_replicas))
                .route(
                    "/horizon/api/fleet/replicas/{id}/commands",
                    post(send_command),
                )
                .route("/horizon/api/fleet/commands/{id}", get(command_status))
                .with_state(self.clone()),
        )
    }

    /// Run alongside the matching supervisor. Start a fresh registration when
    /// the application process restarts. Dropping this task expires its liveness.
    pub async fn serve_until(
        &self,
        name: impl Into<String>,
        supervisor: RedisSupervisor,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        let name = name.into();
        ensure!(
            !name.trim().is_empty() && name.len() <= 128,
            "Invalid Horizon replica name"
        );
        let mut replica = FleetReplica {
            id: Uuid::new_v4(),
            name,
            supervisor: supervisor.name().to_owned(),
            phase: RedisSupervisorPhase::Stopped,
        };
        let mut connection = self.connection.clone();
        let live_key = self.replica_key(replica.id);
        let mailbox = self.mailbox_key(replica.id);
        let registry = self.key("replicas");
        tokio::pin!(shutdown);
        let mut timer = tokio::time::interval(TICK);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                _ = timer.tick() => {}
            }
            replica.phase = supervisor.phase();
            redis::Script::new(HEARTBEAT)
                .key(&registry)
                .key(&live_key)
                .arg(replica.id.to_string())
                .arg(serde_json::to_string(&replica)?)
                .arg(LIVE_MS)
                .invoke_async::<()>(&mut connection)
                .await?;
            let command: Option<String> = redis::cmd("GET")
                .arg(&mailbox)
                .query_async(&mut connection)
                .await?;
            let Some(command) = command else {
                continue;
            };
            let envelope: Envelope = serde_json::from_str(&command)?;
            let applied = match envelope.command {
                FleetCommand::Pause => supervisor.set_paused(true).await,
                FleetCommand::Resume => supervisor.set_paused(false).await,
                FleetCommand::Rebalance => supervisor.request_rebalance(),
                FleetCommand::Terminate => supervisor.request_stop(),
                FleetCommand::EnterMaintenance => {
                    supervisor.set_maintenance(true).await;
                    true
                }
                FleetCommand::ExitMaintenance => {
                    supervisor.set_maintenance(false).await;
                    true
                }
            };
            redis::Script::new(COMPLETE)
                .key(&mailbox)
                .key(self.ack_key(envelope.id))
                .arg(command)
                .arg(u8::from(applied))
                .arg(ACK_MS)
                .invoke_async::<i32>(&mut connection)
                .await?;
        }
        redis::pipe()
            .atomic()
            .cmd("DEL")
            .arg(&live_key)
            .arg(&mailbox)
            .ignore()
            .cmd("ZREM")
            .arg(registry)
            .arg(replica.id.to_string())
            .ignore()
            .query_async::<()>(&mut connection)
            .await?;
        Ok(())
    }
}

async fn list_replicas(
    State(fleet): State<SupervisorFleet>,
) -> Result<Json<Vec<FleetReplica>>, StatusCode> {
    fleet
        .replicas()
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

async fn send_command(
    State(fleet): State<SupervisorFleet>,
    Path(replica): Path<Uuid>,
    Json(command): Json<FleetCommand>,
) -> Result<(StatusCode, Json<Uuid>), StatusCode> {
    fleet
        .send(replica, command)
        .await
        .map(|id| (StatusCode::ACCEPTED, Json(id)))
        .map_err(|error| match error.downcast_ref::<SendRejected>() {
            Some(SendRejected::Offline) => StatusCode::NOT_FOUND,
            Some(SendRejected::Busy) => StatusCode::CONFLICT,
            None => StatusCode::SERVICE_UNAVAILABLE,
        })
}

async fn command_status(
    State(fleet): State<SupervisorFleet>,
    Path(command): Path<Uuid>,
) -> Result<Json<Option<bool>>, StatusCode> {
    fleet
        .acknowledgement(command)
        .await
        .map(Json)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}
