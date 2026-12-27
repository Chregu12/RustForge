use super::{App, Member, ReverbApp, MAX_PRESENCE_MEMBERS};
use crate::{BroadcastError, BroadcastResult};
use futures::StreamExt;
use redis::{
    aio::{MultiplexedConnection, PubSub},
    Client,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{interval, sleep, timeout, Instant, MissedTickBehavior},
};

const TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT: Duration = Duration::from_secs(1);
const MAX_ROOM_CONNECTIONS: usize = 2048;
const RENEW_BATCH: usize = 256;

/// Redis endpoint discovery for Reverb application scaling.
#[derive(Clone)]
pub enum ReverbRedisSource {
    Direct(String),
    /// Ask Redis Sentinel for the current writable primary.
    #[cfg(feature = "redis-sentinel")]
    Sentinel {
        endpoints: Vec<String>,
        service: String,
        node: redis::sentinel::SentinelNodeConnectionInfo,
    },
}

#[derive(Clone)]
pub struct ReverbRedisConfig {
    pub source: ReverbRedisSource,
    /// The longest that a crashed node's sockets remain visible.
    pub lease_duration: Duration,
}

impl ReverbRedisConfig {
    pub fn direct(redis_url: impl Into<String>) -> Self {
        Self {
            source: ReverbRedisSource::Direct(redis_url.into()),
            lease_duration: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct RoutedEvent {
    pub channel: String,
    pub event: String,
    pub data: String,
    #[serde(default)]
    pub except: Option<String>,
    #[serde(default)]
    pub sequence: String,
}

struct Active {
    client: Client,
    connection: MultiplexedConnection,
    stream: PubSub,
}

enum Discovery {
    Direct(Client),
    #[cfg(feature = "redis-sentinel")]
    Sentinel {
        discovery: redis::sentinel::Sentinel,
        service: String,
        node: redis::sentinel::SentinelNodeConnectionInfo,
    },
}

impl Discovery {
    fn new(source: ReverbRedisSource) -> BroadcastResult<Self> {
        let parse = |url: &str| rf_tls::redis::connection_info(url).map_err(|_| invalid_source());
        match source {
            ReverbRedisSource::Direct(url) => Ok(Self::Direct(
                Client::open(parse(&url)?).map_err(|_| invalid_source())?,
            )),
            #[cfg(feature = "redis-sentinel")]
            ReverbRedisSource::Sentinel {
                endpoints,
                service,
                node,
            } => {
                if service.is_empty() || matches!(node.tls_mode, Some(redis::TlsMode::Insecure)) {
                    return Err(invalid_source());
                }
                let nodes = endpoints
                    .iter()
                    .map(|endpoint| parse(endpoint))
                    .collect::<BroadcastResult<Vec<_>>>()?;
                let use_tls = nodes
                    .iter()
                    .any(|info| matches!(info.addr, redis::ConnectionAddr::TcpTls { .. }));
                if use_tls
                    && (!matches!(node.tls_mode, Some(redis::TlsMode::Secure))
                        || nodes
                            .iter()
                            .any(|info| !matches!(info.addr, redis::ConnectionAddr::TcpTls { .. })))
                {
                    return Err(invalid_source());
                }
                if matches!(node.tls_mode, Some(redis::TlsMode::Secure)) {
                    rf_tls::install_default_provider().map_err(|_| invalid_source())?;
                }
                let discovery =
                    redis::sentinel::Sentinel::build(nodes).map_err(|_| invalid_source())?;
                Ok(Self::Sentinel {
                    discovery,
                    service,
                    node,
                })
            }
        }
    }

    async fn primary(&mut self) -> redis::RedisResult<Client> {
        match self {
            Self::Direct(client) => Ok(client.clone()),
            #[cfg(feature = "redis-sentinel")]
            Self::Sentinel {
                discovery,
                service,
                node,
            } => discovery.async_master_for(service, Some(node)).await,
        }
    }

    async fn open(&mut self, topic: &str, probe: &str) -> BroadcastResult<Active> {
        bounded(async {
            let client = self.primary().await?;
            let mut connection = client.get_multiplexed_async_connection().await?;
            ensure_primary(&mut connection).await?;
            let mut stream = client.get_async_pubsub().await?;
            stream.subscribe(topic).await?;
            stream.subscribe(probe).await?;
            Ok(Active {
                client,
                connection,
                stream,
            })
        })
        .await
    }
}

async fn ensure_primary(connection: &mut MultiplexedConnection) -> redis::RedisResult<()> {
    let role: redis::Value = redis::cmd("ROLE").query_async(connection).await?;
    if let redis::Value::Array(role) = role {
        if role
            .first()
            .and_then(|kind| redis::from_redis_value::<String>(kind).ok())
            .as_deref()
            == Some("master")
        {
            return Ok(());
        }
    }
    Err(redis::RedisError::from((
        redis::ErrorKind::ResponseError,
        "Reverb requires a writable Redis primary",
    )))
}

pub(super) struct Scaling {
    connection: watch::Receiver<Option<MultiplexedConnection>>,
    topic: String,
    prefix: String,
    lease_ms: u64,
    task: JoinHandle<()>,
}

impl Drop for Scaling {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Scaling {
    pub(super) async fn start(app: &Arc<App>, config: ReverbRedisConfig) -> BroadcastResult<Self> {
        let lease = config.lease_duration;
        if !(Duration::from_secs(6)..=Duration::from_secs(3600)).contains(&lease) {
            return Err(BroadcastError::BackendError(
                "Reverb Redis lease must be 6 to 3600 seconds".into(),
            ));
        }
        let mut discovery = Discovery::new(config.source)?;
        let prefix = format!("rf-reverb:v1:{}:{}:", app.config.app_id, app.config.key);
        let topic = format!("{prefix}events");
        let probe = format!("{prefix}probe:{}", uuid::Uuid::new_v4());
        let active = discovery.open(&topic, &probe).await?;
        let (current, connection) = watch::channel(Some(active.connection.clone()));
        let weak = Arc::downgrade(app);
        let task_prefix = prefix.clone();
        let task_topic = topic.clone();
        let task = tokio::spawn(async move {
            follow(
                weak,
                discovery,
                active,
                current,
                &task_prefix,
                (&task_topic, &probe),
                lease,
            )
            .await
        });
        Ok(Self {
            connection,
            prefix,
            topic,
            lease_ms: lease.as_millis() as u64,
            task,
        })
    }

    pub(super) fn health(&self) -> watch::Receiver<Option<MultiplexedConnection>> {
        let mut health = self.connection.clone();
        health.borrow_and_update();
        health
    }

    pub(super) fn online(&self) -> bool {
        self.connection.borrow().is_some()
    }

    fn connection(&self) -> BroadcastResult<MultiplexedConnection> {
        self.connection.borrow().clone().ok_or_else(unavailable)
    }

    pub(super) async fn publish(&self, frames: &[RoutedEvent]) -> BroadcastResult<()> {
        let mut connection = self.connection()?;
        let frames = frames
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| {
                BroadcastError::SerializationError("Could not encode Reverb message".into())
            })?;
        bounded(
            room_operation(&self.prefix, "", &self.topic)
                .arg("publish")
                .arg(frames)
                .invoke_async(&mut connection),
        )
        .await
    }

    pub(super) async fn join(
        &self,
        channel: &str,
        socket: &str,
        member: &Option<Member>,
    ) -> BroadcastResult<Option<super::MembershipSnapshot>> {
        let mut conn = self.connection()?;
        let record = member
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| {
                BroadcastError::SerializationError("Could not encode Reverb presence".into())
            })?
            .unwrap_or_default();
        let response: Option<(u64, Vec<(String, String)>)> = bounded(
            room_operation(&self.prefix, channel, &self.topic)
                .arg("join")
                .arg(socket)
                .arg(record)
                .arg(self.lease_ms)
                .arg(MAX_PRESENCE_MEMBERS)
                .arg(MAX_ROOM_CONNECTIONS)
                .invoke_async(&mut conn),
        )
        .await?;
        response
            .map(|(sequence, records)| {
                decode_snapshot(records)
                    .map(|members| super::MembershipSnapshot { sequence, members })
            })
            .transpose()
    }

    pub(super) async fn leave(&self, channel: &str, socket: &str) -> BroadcastResult<()> {
        let mut conn = self.connection()?;
        bounded(
            room_operation(&self.prefix, channel, &self.topic)
                .arg("leave")
                .arg(socket)
                .invoke_async(&mut conn),
        )
        .await
    }

    pub(super) async fn snapshot(
        &self,
        channel: &str,
    ) -> BroadcastResult<HashMap<String, Option<Member>>> {
        let mut conn = self.connection()?;
        let records: Vec<(String, String)> = bounded(
            room_operation(&self.prefix, channel, &self.topic)
                .arg("snapshot")
                .invoke_async(&mut conn),
        )
        .await?;
        decode_snapshot(records)
    }

    pub(super) async fn register_socket(&self, id: &str, limit: usize) -> BroadcastResult<bool> {
        let mut conn = self.connection()?;
        bounded(
            room_operation(&self.prefix, "", &self.topic)
                .arg("socket_add")
                .arg(self.lease_ms)
                .arg(id)
                .arg(limit)
                .invoke_async(&mut conn),
        )
        .await
    }

    pub(super) async fn unregister_socket(&self, id: &str) -> BroadcastResult<()> {
        let mut conn = self.connection()?;
        bounded(
            room_operation(&self.prefix, "", &self.topic)
                .arg("socket_remove")
                .arg(id)
                .invoke_async(&mut conn),
        )
        .await
    }

    pub(super) async fn socket_count(&self) -> BroadcastResult<usize> {
        let mut conn = self.connection()?;
        bounded(
            room_operation(&self.prefix, "", &self.topic)
                .arg("socket_count")
                .invoke_async(&mut conn),
        )
        .await
    }

    pub(super) async fn channel_names(&self) -> BroadcastResult<Vec<String>> {
        let mut conn = self.connection()?;
        // The Redis clock is authoritative for determining whether a room has live leases.
        bounded(
            redis::Script::new(
                "local t = redis.call('TIME'); local now = t[1] * 1000 + math.floor(t[2] / 1000)
            return redis.call('ZRANGEBYSCORE', KEYS[1], '(' .. now, '+inf')",
            )
            .key(format!("{}rooms", self.prefix))
            .invoke_async(&mut conn),
        )
        .await
    }
}

fn invalid_source() -> BroadcastError {
    BroadcastError::BackendError("Invalid Reverb Redis configuration".into())
}

fn unavailable() -> BroadcastError {
    BroadcastError::BackendError("Reverb Redis primary unavailable".into())
}

async fn bounded<T>(
    operation: impl std::future::Future<Output = redis::RedisResult<T>>,
) -> BroadcastResult<T> {
    timeout(TIMEOUT, operation)
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

fn decode_snapshot(
    records: Vec<(String, String)>,
) -> BroadcastResult<HashMap<String, Option<Member>>> {
    records
        .into_iter()
        .map(|(socket, record)| {
            if record.is_empty() {
                Ok((socket, None))
            } else {
                let member = serde_json::from_str(&record).map_err(|_| {
                    BroadcastError::SerializationError(
                        "Malformed Redis Reverb membership record".into(),
                    )
                })?;
                Ok((socket, Some(member)))
            }
        })
        .collect()
}

fn room_operation(prefix: &str, name: &str, topic: &str) -> redis::ScriptInvocation<'static> {
    static OP: std::sync::LazyLock<redis::Script> =
        std::sync::LazyLock::new(|| redis::Script::new(include_str!("rooms.lua")));
    let mut operation = OP.prepare_invoke();
    operation
        .key(format!("{prefix}leases"))
        .key(format!("{prefix}rooms"))
        .key(topic)
        .key(format!("{prefix}sockets"))
        .key(format!("{prefix}sequence"))
        .arg(prefix)
        .arg(name);
    operation
}

async fn follow(
    app: Weak<App>,
    mut discovery: Discovery,
    mut active: Active,
    current: watch::Sender<Option<MultiplexedConnection>>,
    prefix: &str,
    (topic, probe): (&str, &str),
    lease: Duration,
) {
    let mut tick = interval((lease / 3).min(Duration::from_secs(1)));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let mut stream = active.stream.on_message();
        let mut pending_probe: Option<Instant> = None;
        loop {
            tokio::select! {
                message = stream.next() => {
                    let Some(message) = message else { break };
                    if message.get_channel_name() == probe {
                        pending_probe = None;
                        continue;
                    }
                    let Some(app) = app.upgrade() else { return };
                    let Ok(bytes) = message.get_payload::<Vec<u8>>() else { continue };
                    if let Ok(event) = serde_json::from_slice::<RoutedEvent>(&bytes) {
                        ReverbApp(app).deliver_routed(&event);
                    }
                }
                _ = tick.tick() => {
                    let Some(app) = app.upgrade() else { return };
                    let local = ReverbApp(app);
                    if pending_probe.is_some_and(|sent| sent.elapsed() >= TIMEOUT) {
                        break;
                    }
                    if pending_probe.is_none() {
                        let sent = Instant::now();
                        let count: BroadcastResult<u64> = bounded(
                            redis::cmd("PUBLISH").arg(probe).arg(1).query_async(&mut active.connection),
                        ).await;
                        if !matches!(count, Ok(1)) {
                            break;
                        }
                        pending_probe = Some(sent);
                    }
                    let online = bounded(async {
                        let expected = discovery.primary().await?;
                        Ok(expected.get_connection_info().addr == active.client.get_connection_info().addr)
                    }).await;
                    if !matches!(online, Ok(true)) {
                        break;
                    }
                    if renew(&local, &mut active.connection, prefix, topic, lease).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(stream);
        current.send_replace(None);
        active = loop {
            sleep(RECONNECT).await;
            if app.strong_count() == 0 {
                return;
            }
            if let Ok(active) = discovery.open(topic, probe).await {
                break active;
            }
        };
        current.send_replace(Some(active.connection.clone()));
        tick.reset();
    }
}

async fn renew(
    app: &ReverbApp,
    connection: &mut MultiplexedConnection,
    prefix: &str,
    topic: &str,
    lease: Duration,
) -> BroadcastResult<()> {
    bounded(ensure_primary(connection)).await?;
    let sockets: Vec<_> = app.rooms().sockets.iter().cloned().collect();
    for batch in sockets.chunks(RENEW_BATCH) {
        let missing: Vec<String> = bounded(
            room_operation(prefix, "", topic)
                .arg("socket_renew")
                .arg(lease.as_millis() as u64)
                .arg(batch)
                .invoke_async(connection),
        )
        .await?;
        if missing.iter().any(|id| app.rooms().sockets.contains(id)) {
            return Err(unavailable());
        }
    }
    let memberships: Vec<_> = {
        let rooms = app.rooms();
        rooms
            .channels
            .iter()
            .flat_map(|(channel, sockets)| sockets.keys().map(move |socket| (channel, socket)))
            .filter(|(channel, socket)| {
                !rooms
                    .pending
                    .get(*channel)
                    .is_some_and(|pending| pending.contains(*socket))
            })
            .map(|(channel, socket)| format!("{channel}!{socket}"))
            .collect()
    };
    for batch in memberships.chunks(RENEW_BATCH) {
        let missing: Vec<String> = bounded(
            room_operation(prefix, "", topic)
                .arg("renew")
                .arg(lease.as_millis() as u64)
                .arg(batch)
                .invoke_async(connection),
        )
        .await?;
        if missing.iter().any(|member| {
            member.split_once('!').is_some_and(|(name, socket)| {
                app.rooms()
                    .channels
                    .get(name)
                    .is_some_and(|subscribers| subscribers.contains_key(socket))
            })
        }) {
            return Err(unavailable());
        }
    }
    bounded(
        room_operation(prefix, "", topic)
            .arg("reap")
            .invoke_async(connection),
    )
    .await
}
