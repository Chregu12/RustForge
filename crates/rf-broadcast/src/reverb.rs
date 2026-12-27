//! Pusher Channels protocol v7 router for a self-hosted broadcasting service.

use crate::{
    pusher_signature::{channel_input, rest_input, sign, verify},
    BroadcastError, BroadcastResult, Channel, ChannelAuthorizer, WebSocketAuth,
};
use axum::{
    body::Bytes,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Form, OriginalUri, Path, Query, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{broadcast, Semaphore},
    time::{sleep_until, timeout, Instant},
};

#[cfg(feature = "redis-backend")]
mod scaling;
#[cfg(feature = "redis-backend")]
pub use scaling::{ReverbRedisConfig, ReverbRedisSource};
#[cfg(feature = "redis-backend")]
use scaling::{RoutedEvent, Scaling};

const MAX_EVENT_BYTES: usize = 10_240;
const MAX_MESSAGE_BYTES: usize = 32_768;
const MAX_CHANNELS: usize = 128;
const MAX_PRESENCE_MEMBERS: usize = 100;
const MAX_REST_BYTES: usize = 512 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const SIGNATURE_WINDOW: u64 = 600;

/// An application served by a Reverb router. Origins may be explicit HTTPS
/// origins, HTTPS hostnames, or `*` for all HTTPS origins. Configure an exact
/// HTTP loopback origin for local browsers. Native clients may omit Origin.
pub struct ReverbConfig {
    pub app_id: String,
    pub key: String,
    pub secret: String,
    pub allowed_origins: Vec<String>,
    pub activity_timeout: Duration,
    pub max_connections: usize,
    pub client_events: bool,
    #[cfg(feature = "encrypted-channels")]
    pub encryption_key: Option<crate::pusher_crypto::EncryptedChannelsKey>,
}

impl ReverbConfig {
    pub fn new(
        app_id: impl Into<String>,
        key: impl Into<String>,
        secret: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            key: key.into(),
            secret: secret.into(),
            allowed_origins: Vec::new(),
            activity_timeout: Duration::from_secs(60),
            max_connections: 1_000,
            client_events: false,
            #[cfg(feature = "encrypted-channels")]
            encryption_key: None,
        }
    }
}

#[derive(Clone)]
pub struct ReverbApp(Arc<App>);

enum AllowedOrigin {
    HttpsAny,
    HttpsHost(String),
    Exact(String),
}

impl AllowedOrigin {
    fn parse(value: &str) -> Option<Self> {
        if value == "*" {
            return Some(Self::HttpsAny);
        }
        if value.eq_ignore_ascii_case("null") {
            return None;
        }
        if value.contains("://") {
            let origin = parse_browser_origin(value.strip_suffix('/').unwrap_or(value))?;
            return Some(Self::Exact(origin.origin().ascii_serialization()));
        }
        if value.contains([':', '[', ']']) {
            return None;
        }
        let origin = parse_browser_origin(&format!("https://{value}"))?;
        origin
            .domain()
            .map(|domain| Self::HttpsHost(domain.to_owned()))
    }

    fn allows(&self, origin: &reqwest::Url, serialized: &str) -> bool {
        match self {
            Self::HttpsAny => origin.scheme() == "https",
            Self::HttpsHost(host) => {
                origin.scheme() == "https" && origin.domain() == Some(host.as_str())
            }
            Self::Exact(expected) => expected == serialized,
        }
    }
}

fn parse_browser_origin(value: &str) -> Option<reqwest::Url> {
    let (_, authority) = value.split_once("://")?;
    // Origin is a single serialized authority, never a URL carrying a path,
    // credentials or browser-generated opaque origin.
    if authority.is_empty()
        || authority.contains(['/', '\\', '@', '%', '?', '#', ',', '*'])
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return None;
    }
    let origin = reqwest::Url::parse(value).ok()?;
    rf_tls::allows_http_endpoint(&origin).then_some(origin)
}

fn origin_allowed(headers: &HeaderMap, policy: &[AllowedOrigin]) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(value) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Some(origin) = value.to_str().ok().and_then(parse_browser_origin) else {
        return false;
    };
    let serialized = origin.origin().ascii_serialization();
    policy
        .iter()
        .any(|allowed| allowed.allows(&origin, &serialized))
}

struct App {
    config: ReverbConfig,
    origins: Vec<AllowedOrigin>,
    events: broadcast::Sender<Delivery>,
    state: Mutex<Rooms>,
    connection_limit: Arc<Semaphore>,
    #[cfg(feature = "redis-backend")]
    scaling: std::sync::OnceLock<Scaling>,
}

#[derive(Default)]
struct Rooms {
    sockets: HashSet<String>,
    channels: HashMap<String, HashMap<String, Option<Member>>>,
    #[cfg(feature = "redis-backend")]
    pending: HashMap<String, HashSet<String>>,
}

#[derive(Deserialize, Serialize, Clone)]
struct Member {
    #[serde(deserialize_with = "deserialize_user_id")]
    user_id: String,
    #[serde(default)]
    user_info: Value,
}

fn deserialize_user_id<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    match Value::deserialize(input)? {
        Value::String(value) => Ok(value),
        Value::Number(value) if value.is_i64() || value.is_u64() => Ok(value.to_string()),
        _ => Err(serde::de::Error::custom(
            "expected an integer or string presence ID",
        )),
    }
}

#[derive(Clone)]
struct Delivery {
    recipients: Arc<HashSet<String>>,
    frame: Option<Arc<str>>,
    channel: Option<Arc<str>>,
    sequence: u64,
}

impl ReverbApp {
    pub fn new(config: ReverbConfig) -> BroadcastResult<Self> {
        let valid_id = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        };
        if !valid_id(&config.app_id)
            || !valid_id(&config.key)
            || config.secret.is_empty()
            || config.max_connections == 0
            || config.max_connections > Semaphore::MAX_PERMITS
            || config.activity_timeout < Duration::from_secs(1)
            || config.activity_timeout > Duration::from_secs(600)
        {
            return Err(BroadcastError::BackendError(
                "Invalid Reverb app configuration".into(),
            ));
        }
        let origins = config
            .allowed_origins
            .iter()
            .map(|value| AllowedOrigin::parse(value))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                BroadcastError::BackendError("Invalid Reverb origin configuration".into())
            })?;
        let (events, _) = broadcast::channel(1024);
        let connection_limit = Arc::new(Semaphore::new(config.max_connections));
        Ok(Self(Arc::new(App {
            config,
            origins,
            events,
            state: Mutex::new(Rooms::default()),
            connection_limit,
            #[cfg(feature = "redis-backend")]
            scaling: std::sync::OnceLock::new(),
        })))
    }

    /// Create a Reverb app backed by shared Redis membership and Pub/Sub.
    #[cfg(feature = "redis-backend")]
    pub async fn with_redis(
        config: ReverbConfig,
        redis: ReverbRedisConfig,
    ) -> BroadcastResult<Self> {
        let app = Self::new(config)?;
        let scaling = Scaling::start(&app.0, redis).await?;
        app.0.scaling.set(scaling).map_err(|_| {
            BroadcastError::BackendError("Reverb Redis scaling is already configured".into())
        })?;
        Ok(app)
    }

    fn local_socket_required(&self) -> bool {
        #[cfg(feature = "redis-backend")]
        if self.0.scaling.get().is_some() {
            return false;
        }
        true
    }

    /// Sign authorization after the application's identity and channel policy
    /// approve a subscription. The presence identity comes from the app.
    pub fn authorize(
        &self,
        socket_id: &str,
        channel: &str,
        presence: Option<(&str, Value)>,
    ) -> BroadcastResult<ChannelAuthorization> {
        validate_channel(channel)
            .map_err(|_| BroadcastError::InvalidChannel(channel.to_owned()))?;
        if !valid_socket_id(socket_id)
            || (self.local_socket_required() && !self.rooms().sockets.contains(socket_id))
            || !protected(channel)
            || channel.starts_with("presence-") != presence.is_some()
        {
            return Err(BroadcastError::AuthorizationFailed(
                "Invalid subscription".into(),
            ));
        }
        let channel_data = presence
            .map(|(user_id, user_info)| {
                serde_json::to_string(&Member {
                    user_id: user_id.to_owned(),
                    user_info,
                })
            })
            .transpose()
            .map_err(|error| BroadcastError::SerializationError(error.to_string()))?;
        if channel_data
            .as_ref()
            .is_some_and(|data| data.len() > MAX_EVENT_BYTES)
        {
            return Err(BroadcastError::AuthorizationFailed(
                "Presence metadata is too large".into(),
            ));
        }
        let signature = sign(
            &self.0.config.secret,
            &channel_input(socket_id, channel, channel_data.as_deref()),
        );
        #[cfg(feature = "encrypted-channels")]
        let shared_secret = if is_encrypted(channel) {
            let key = self.0.config.encryption_key.as_ref().ok_or_else(|| {
                BroadcastError::AuthorizationFailed(
                    "Encrypted Reverb authorization requires a channel key".into(),
                )
            })?;
            Some(key.channel_key(channel)?.to_base64())
        } else {
            None
        };
        Ok(ChannelAuthorization {
            auth: format!("{}:{signature}", self.0.config.key),
            channel_data,
            #[cfg(feature = "encrypted-channels")]
            shared_secret,
        })
    }

    fn encode_data(&self, channel: &str, data: &Value) -> BroadcastResult<String> {
        if !is_encrypted(channel) {
            return Ok(data.to_string());
        }
        #[cfg(feature = "encrypted-channels")]
        if let Some(key) = &self.0.config.encryption_key {
            return key.channel_key(channel)?.encrypt(&data.to_string());
        }
        Err(BroadcastError::AuthorizationFailed(
            "Encrypted Reverb publishing requires a channel key".into(),
        ))
    }

    /// Publish to a channel from within the same process.
    pub fn publish(
        &self,
        channel: &str,
        event: &str,
        data: &Value,
        except_socket: Option<&str>,
    ) -> BroadcastResult<()> {
        let data = self.encode_data(channel, data)?;
        let event = Publish {
            name: event.to_owned(),
            channels: vec![channel.to_owned()],
            data,
            except_socket: except_socket.map(str::to_owned),
        };
        event
            .validate()
            .map_err(|_| BroadcastError::BackendError("Invalid Reverb event".into()))?;
        #[cfg(feature = "redis-backend")]
        if self.0.scaling.get().is_some() {
            return Err(BroadcastError::BackendError(
                "Use publish_async for Redis-backed Reverb".into(),
            ));
        }
        self.deliver(&event);
        Ok(())
    }

    /// Publish through the configured in-process or Redis backplane.
    pub async fn publish_async(
        &self,
        channel: &str,
        event: &str,
        data: &Value,
        except_socket: Option<&str>,
    ) -> BroadcastResult<()> {
        let event = Publish {
            name: event.to_owned(),
            channels: vec![channel.to_owned()],
            data: self.encode_data(channel, data)?,
            except_socket: except_socket.map(str::to_owned),
        };
        event
            .validate()
            .map_err(|_| BroadcastError::BackendError("Invalid Reverb event".into()))?;
        self.publish_batch(vec![event]).await
    }

    async fn publish_batch(&self, batch: Vec<Publish>) -> BroadcastResult<()> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = self.0.scaling.get() {
            let events: Vec<_> = batch
                .into_iter()
                .flat_map(|publish| {
                    publish
                        .channels
                        .into_iter()
                        .map(move |channel| RoutedEvent {
                            channel,
                            event: publish.name.clone(),
                            data: publish.data.clone(),
                            except: publish.except_socket.clone(),
                            sequence: String::new(),
                        })
                })
                .collect();
            return redis.publish(&events).await;
        }

        for event in &batch {
            self.deliver(event);
        }
        Ok(())
    }

    #[cfg(feature = "redis-backend")]
    fn deliver_routed(&self, event: &RoutedEvent) {
        let Ok(sequence) = event.sequence.parse() else {
            return;
        };
        let rooms = self.rooms();
        if let Some(channel) = rooms.channels.get(&event.channel) {
            self.send_to_channel(
                &event.channel,
                channel,
                &event.event,
                &event.data,
                event.except.as_deref(),
                sequence,
            );
        }
    }

    async fn snapshot(&self, name: &str) -> Result<HashMap<String, Option<Member>>, StatusCode> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = self.0.scaling.get() {
            return redis
                .snapshot(name)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(self.rooms().channels.get(name).cloned().unwrap_or_default())
    }

    /// Close current sockets with the protocol's reconnect directive.
    /// New connections are still accepted, so callers can drain or rotate
    /// a server while clients reauthorize their subscriptions.
    pub fn disconnect_clients(&self) {
        let recipients = self.rooms().sockets.clone();
        if !recipients.is_empty() {
            let _ = self.0.events.send(Delivery {
                recipients: Arc::new(recipients),
                frame: None,
                channel: None,
                sequence: 0,
            });
        }
    }

    async fn channel_names(&self) -> Result<Vec<String>, StatusCode> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = self.0.scaling.get() {
            return redis
                .channel_names()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(self.rooms().channels.keys().cloned().collect())
    }

    async fn socket_count(&self) -> Result<usize, StatusCode> {
        #[cfg(feature = "redis-backend")]
        if let Some(redis) = self.0.scaling.get() {
            return redis
                .socket_count()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);
        }
        Ok(self.rooms().sockets.len())
    }

    fn rooms(&self) -> std::sync::MutexGuard<'_, Rooms> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn deliver(&self, publish: &Publish) {
        let rooms = self.rooms();
        for name in &publish.channels {
            let Some(channel) = rooms.channels.get(name) else {
                continue;
            };
            self.send_to_channel(
                name,
                channel,
                &publish.name,
                &publish.data,
                publish.except_socket.as_deref(),
                0,
            );
        }
    }

    fn send_to_channel(
        &self,
        name: &str,
        channel: &HashMap<String, Option<Member>>,
        event: &str,
        data: &str,
        except: Option<&str>,
        sequence: u64,
    ) {
        let recipients: HashSet<_> = channel
            .keys()
            .filter(|id| except != Some(id.as_str()))
            .cloned()
            .collect();
        if !recipients.is_empty() {
            let _ = self.0.events.send(Delivery {
                recipients: Arc::new(recipients),
                frame: Some(frame(event, Some(name), data).into()),
                channel: Some(name.into()),
                sequence,
            });
        }
    }

    async fn subscribe(
        &self,
        socket: &str,
        name: &str,
        auth: Option<&str>,
        channel_data: Option<&str>,
    ) -> Result<(String, u64), &'static str> {
        validate_channel(name)?;
        let member = if protected(name) {
            let (key, signature) = auth
                .and_then(|value| value.split_once(':'))
                .ok_or("Subscription authorization required")?;
            if self.0.config.key != key
                || !verify(
                    &self.0.config.secret,
                    &channel_input(socket, name, channel_data),
                    signature,
                )
            {
                return Err("Invalid subscription authorization");
            }
            if name.starts_with("presence-") {
                let data = channel_data
                    .filter(|data| data.len() <= MAX_EVENT_BYTES)
                    .ok_or("Presence identity required")?;
                let member: Member =
                    serde_json::from_str(data).map_err(|_| "Invalid presence identity")?;
                if member.user_id.is_empty() || member.user_id.len() > 128 {
                    return Err("Invalid presence identity");
                }
                Some(member)
            } else {
                None
            }
        } else {
            None
        };

        #[cfg(feature = "redis-backend")]
        if let Some(redis) = self.0.scaling.get() {
            // Register locally before signaling Redis so publication immediately
            // following the Redis subscription cannot get lost on this socket.
            {
                let mut rooms = self.rooms();
                rooms
                    .pending
                    .entry(name.into())
                    .or_default()
                    .insert(socket.into());
                rooms
                    .channels
                    .entry(name.into())
                    .or_default()
                    .insert(socket.into(), None);
            }
            let result = redis.join(name, socket, &member).await;
            {
                let mut rooms = self.rooms();
                if let Some(pending) = rooms.pending.get_mut(name) {
                    pending.remove(socket);
                    if pending.is_empty() {
                        rooms.pending.remove(name);
                    }
                }
            }
            return match result {
                Ok(Some(snapshot)) => Ok((
                    subscription_frame(name, &snapshot.members),
                    snapshot.sequence,
                )),
                Ok(None) => {
                    self.unsubscribe(socket, name);
                    Err("Channel subscriber limit reached")
                }
                Err(_) => {
                    self.unsubscribe(socket, name);
                    Err("Channel backend unavailable")
                }
            };
        }

        let mut rooms = self.rooms();
        let channel = rooms.channels.entry(name.to_owned()).or_default();
        if !channel.contains_key(socket) {
            if let Some(member) = &member {
                let users: HashSet<_> = channel
                    .values()
                    .flatten()
                    .map(|other| &other.user_id)
                    .collect();
                if !users.contains(&member.user_id) {
                    if users.len() >= MAX_PRESENCE_MEMBERS {
                        return Err("Presence member limit reached");
                    }
                    let data = serde_json::to_string(member).expect("member serialization");
                    self.send_to_channel(
                        name,
                        channel,
                        "pusher_internal:member_added",
                        &data,
                        Some(socket),
                        0,
                    );
                }
            }
            channel.insert(socket.to_owned(), member);
        }
        Ok((subscription_frame(name, channel), 0))
    }

    fn unsubscribe(&self, socket: &str, name: &str) {
        let mut rooms = self.rooms();
        let Some(channel) = rooms.channels.get_mut(name) else {
            return;
        };
        if let Some(Some(member)) = channel.remove(socket) {
            if !channel
                .values()
                .flatten()
                .any(|other| other.user_id == member.user_id)
            {
                let data = json!({"user_id": member.user_id});
                self.send_to_channel(
                    name,
                    channel,
                    "pusher_internal:member_removed",
                    &data.to_string(),
                    None,
                    0,
                );
            }
        }
        if channel.is_empty() {
            rooms.channels.remove(name);
        }
    }
}

#[cfg(feature = "redis-backend")]
struct MembershipSnapshot {
    sequence: u64,
    members: HashMap<String, Option<Member>>,
}

fn subscription_frame(name: &str, channel: &HashMap<String, Option<Member>>) -> String {
    let data = if name.starts_with("presence-") {
        let users: BTreeMap<_, _> = channel
            .values()
            .flatten()
            .map(|member| (member.user_id.as_str(), &member.user_info))
            .collect();
        let ids: Vec<_> = users.keys().copied().collect();
        json!({"presence": {"ids": ids, "hash": users, "count": users.len()}})
    } else {
        json!({})
    };
    frame(
        "pusher_internal:subscription_succeeded",
        Some(name),
        &data.to_string(),
    )
}

#[derive(Serialize)]
pub struct ChannelAuthorization {
    pub auth: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_data: Option<String>,
    #[cfg(feature = "encrypted-channels")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_secret: Option<String>,
}

#[derive(Clone)]
struct AuthState {
    app: ReverbApp,
    auth: Arc<dyn WebSocketAuth>,
    authorizer: Arc<dyn ChannelAuthorizer>,
}

/// Expose Laravel Echo's form-encoded channel authorization endpoint.
/// Identity comes from the bearer token. For session-based authentication,
/// call [ReverbApp::authorize] from the application's authenticated handler.
pub fn reverb_auth_router(
    app: ReverbApp,
    auth: Arc<dyn WebSocketAuth>,
    authorizer: Arc<dyn ChannelAuthorizer>,
) -> Router {
    Router::new()
        .route("/broadcasting/auth", post(authorize_http))
        .layer(DefaultBodyLimit::max(MAX_MESSAGE_BYTES))
        .with_state(AuthState {
            app,
            auth,
            authorizer,
        })
}

#[derive(Deserialize)]
struct AuthForm {
    socket_id: String,
    channel_name: String,
}

async fn authorize_http(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Form(request): Form<AuthForm>,
) -> Result<Json<ChannelAuthorization>, StatusCode> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(kind, token)| kind.eq_ignore_ascii_case("bearer") && !token.is_empty())
        .map(|(_, token)| token)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let identity = timeout(IO_TIMEOUT, state.auth.authenticate(token))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::UNAUTHORIZED)?;
    let channel = Channel::new(&request.channel_name);
    let allowed = timeout(
        IO_TIMEOUT,
        state.authorizer.can_subscribe(&identity, &channel),
    )
    .await
    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !allowed {
        return Err(StatusCode::FORBIDDEN);
    }
    let presence = channel
        .is_presence()
        .then_some((identity.as_str(), Value::Null));
    state
        .app
        .authorize(&request.socket_id, channel.name(), presence)
        .map(Json)
        .map_err(|_| StatusCode::FORBIDDEN)
}

#[derive(Clone)]
struct Registry(Arc<RegisteredApps>);

struct RegisteredApps {
    by_key: HashMap<String, ReverbApp>,
    by_id: HashMap<String, ReverbApp>,
}

/// Mount the Reverb-compatible WebSocket and signed HTTP API for one or more
/// isolated application keys. Add TLS at a trusted reverse proxy.
pub fn reverb_router(apps: impl IntoIterator<Item = ReverbApp>) -> BroadcastResult<Router> {
    let mut by_key = HashMap::new();
    let mut by_id = HashMap::new();
    for app in apps {
        if by_key
            .insert(app.0.config.key.clone(), app.clone())
            .is_some()
            || by_id.insert(app.0.config.app_id.clone(), app).is_some()
        {
            return Err(BroadcastError::BackendError(
                "Duplicate Reverb application".into(),
            ));
        }
    }
    if by_key.is_empty() {
        return Err(BroadcastError::BackendError(
            "Reverb requires at least one application".into(),
        ));
    }
    Ok(Router::new()
        .route("/app/{key}", get(upgrade))
        .route("/apps/{app}/events", post(publish))
        .route("/apps/{app}/batch_events", post(publish_batch))
        .route("/apps/{app}/connections", get(connection_count))
        .route("/apps/{app}/channels", get(channel_list))
        .route("/apps/{app}/channels/{channel}", get(channel_info))
        .route(
            "/apps/{app}/channels/{channel}/sockets",
            get(channel_sockets),
        )
        .route("/apps/{app}/channels/{channel}/users", get(presence_users))
        .layer(DefaultBodyLimit::max(MAX_REST_BYTES))
        .with_state(Registry(Arc::new(RegisteredApps { by_key, by_id }))))
}

#[derive(Deserialize)]
struct ProtocolQuery {
    protocol: Option<u8>,
}

async fn upgrade(
    State(registry): State<Registry>,
    Path(key): Path<String>,
    Query(query): Query<ProtocolQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(app) = registry.0.by_key.get(&key).cloned() else {
        return reject_socket(ws, 4001, "Unknown application");
    };
    if query.protocol != Some(7) {
        return reject_socket(ws, 4007, "Unsupported protocol version");
    }
    if !origin_allowed(&headers, &app.0.origins) {
        return StatusCode::FORBIDDEN.into_response();
    }
    #[cfg(feature = "redis-backend")]
    if app.0.scaling.get().is_some_and(|redis| !redis.online()) {
        return reject_socket(ws, 4100, "Redis backend unavailable");
    }
    let Ok(permit) = Arc::clone(&app.0.connection_limit).try_acquire_owned() else {
        return reject_socket(ws, 4004, "Application connection limit reached");
    };
    ws.max_frame_size(MAX_MESSAGE_BYTES)
        .max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            serve(socket, app).await;
        })
}

fn reject_socket(ws: WebSocketUpgrade, code: u16, message: &'static str) -> Response {
    ws.on_upgrade(move |mut socket| async move {
        send_rejection(&mut socket, code, message).await;
    })
}

async fn send_rejection(socket: &mut WebSocket, code: u16, message: &'static str) {
    let data = json!({"code": code, "message": message});
    if send(socket, frame("pusher:error", None, &data.to_string())).await {
        let _ = timeout(
            IO_TIMEOUT,
            socket.send(Message::Close(Some(CloseFrame {
                code,
                reason: message.into(),
            }))),
        )
        .await;
    }
}

#[derive(Deserialize)]
struct Incoming {
    event: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize)]
struct Subscription {
    channel: String,
    auth: Option<String>,
    channel_data: Option<String>,
}

struct Socket {
    app: ReverbApp,
    id: String,
    channels: HashMap<String, u64>,
}

impl Drop for Socket {
    fn drop(&mut self) {
        let channels = self
            .channels
            .drain()
            .map(|(name, _)| name)
            .collect::<Vec<_>>();
        for channel in &channels {
            self.app.unsubscribe(&self.id, channel);
        }
        #[cfg(feature = "redis-backend")]
        if self.app.0.scaling.get().is_some() {
            let id = self.id.clone();
            let app = self.app.clone();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let Some(redis) = app.0.scaling.get() else {
                        return;
                    };
                    let _ = redis.unregister_socket(&id).await;
                    for channel in &channels {
                        if redis.leave(channel, &id).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
        self.app.rooms().sockets.remove(&self.id);
    }
}

impl Socket {
    async fn command(
        &mut self,
        text: &str,
    ) -> Result<Option<String>, (&'static str, Option<String>)> {
        let mut incoming: Incoming =
            serde_json::from_str(text).map_err(|_| ("Malformed protocol message", None))?;
        if let Value::String(encoded) = &incoming.data {
            incoming.data = serde_json::from_str(encoded).unwrap_or(incoming.data);
        }
        match incoming.event.as_str() {
            "pusher:ping" => Ok(Some(frame("pusher:pong", None, "{}"))),
            "pusher:pong" => Ok(None),
            "pusher:subscribe" | "pusher:unsubscribe" => {
                let subscription: Subscription = serde_json::from_value(incoming.data)
                    .map_err(|_| ("Invalid subscription message", None))?;
                let name = subscription.channel;
                if incoming.event == "pusher:unsubscribe" {
                    if self.channels.remove(&name).is_some() {
                        self.app.unsubscribe(&self.id, &name);
                        #[cfg(feature = "redis-backend")]
                        if let Some(redis) = self.app.0.scaling.get() {
                            redis
                                .leave(&name, &self.id)
                                .await
                                .map_err(|_| ("Channel backend unavailable", Some(name)))?;
                        }
                    }
                    return Ok(None);
                }
                if self.channels.len() >= MAX_CHANNELS && !self.channels.contains_key(&name) {
                    return Err(("Channel limit reached", Some(name)));
                }
                let (response, sequence) = self
                    .app
                    .subscribe(
                        &self.id,
                        &name,
                        subscription.auth.as_deref(),
                        subscription.channel_data.as_deref(),
                    )
                    .await
                    .map_err(|message| (message, Some(name.clone())))?;
                self.channels.insert(name, sequence);
                Ok(Some(response))
            }
            event if event.starts_with("client-") => {
                let Some(name) = incoming.channel else {
                    return Err(("Client events require a channel", None));
                };
                if !self.app.0.config.client_events
                    || !protected(&name)
                    || is_encrypted(&name)
                    || !self.channels.contains_key(&name)
                {
                    return Err(("Client event forbidden", Some(name)));
                }
                if incoming.data.to_string().len() > MAX_EVENT_BYTES || !valid_event(event) {
                    return Err(("Invalid client event", Some(name)));
                }
                self.app
                    .publish_async(&name, event, &incoming.data, Some(&self.id))
                    .await
                    .map_err(|_| ("Channel backend unavailable", Some(name)))?;
                Ok(None)
            }
            _ => Err(("Unknown protocol event", None)),
        }
    }
}

async fn serve(mut ws: WebSocket, app: ReverbApp) {
    let random = uuid::Uuid::new_v4().as_u128();
    let id = format!("{}.{}", random >> 64, random as u64);
    let mut events = app.0.events.subscribe();
    #[cfg(feature = "redis-backend")]
    let mut health = app.0.scaling.get().map(Scaling::health);
    #[cfg(not(feature = "redis-backend"))]
    let mut health = ();
    #[cfg(feature = "redis-backend")]
    if let Some(redis) = app.0.scaling.get() {
        match redis
            .register_socket(&id, app.0.config.max_connections)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                send_rejection(&mut ws, 4004, "Application connection limit reached").await;
                return;
            }
            Err(_) => {
                send_rejection(&mut ws, 4100, "Redis backend unavailable").await;
                return;
            }
        }
        if health
            .as_ref()
            .is_some_and(|watch| watch.has_changed().unwrap_or(true))
        {
            let _ = redis.unregister_socket(&id).await;
            send_rejection(&mut ws, 4201, "Redis backend reconnect").await;
            return;
        }
    }
    app.rooms().sockets.insert(id.clone());
    let mut socket = Socket {
        app,
        id,
        channels: HashMap::new(),
    };
    let activity = socket.app.0.config.activity_timeout;

    let hello = json!({"socket_id": socket.id, "activity_timeout": activity.as_secs()});
    if !send(
        &mut ws,
        frame("pusher:connection_established", None, &hello.to_string()),
    )
    .await
    {
        return;
    }
    let mut idle = Instant::now() + activity;
    let mut waiting_for_pong = false;
    loop {
        let outgoing = tokio::select! {
            incoming = ws.next() => {
                idle = Instant::now() + activity;
                waiting_for_pong = false;
                match incoming {
                    Some(Ok(Message::Text(text))) => match socket.command(text.as_str()).await {
                        Ok(Some(outgoing)) => outgoing,
                        Ok(None) => continue,
                        Err((message, channel)) => {
                            let event = if channel.is_some() {
                                "pusher:subscription_error"
                            } else {
                                "pusher:error"
                            };
                            frame(event, channel.as_deref(), &json!({"message": message, "status": 403}).to_string())
                        }
                    },
                    Some(Ok(Message::Ping(payload))) => {
                        if !matches!(timeout(IO_TIMEOUT, ws.send(Message::Pong(payload))).await, Ok(Ok(()))) {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => continue,
                }
            }
            delivery = events.recv() => match delivery {
                Ok(delivery) if delivery.recipients.contains(&socket.id)
                    && delivery.channel.as_deref().is_none_or(|name| {
                        socket.channels.get(name).is_some_and(|sequence| delivery.sequence == 0 || delivery.sequence > *sequence)
                    }) => match delivery.frame {
                    Some(frame) => frame.to_string(),
                    None => {
                        let _ = timeout(IO_TIMEOUT, ws.send(Message::Close(Some(CloseFrame {
                            code: 4201,
                            reason: "Reconnect".into(),
                        })))).await;
                        break;
                    }
                },
                Ok(_) => continue,
                Err(_) => break,
            },
            _ = wait_for_disconnect(&mut health) => {
                let _ = timeout(IO_TIMEOUT, ws.send(Message::Close(Some(CloseFrame {
                    code: 4201,
                    reason: "Redis backend reconnect".into(),
                })))).await;
                break;
            },
            _ = sleep_until(idle) => {
                if waiting_for_pong { break; }
                waiting_for_pong = true;
                idle = Instant::now() + IO_TIMEOUT;
                frame("pusher:ping", None, "{}")
            }
        };
        if !send(&mut ws, outgoing).await {
            break;
        }
    }
}

#[cfg(feature = "redis-backend")]
async fn wait_for_disconnect(
    health: &mut Option<tokio::sync::watch::Receiver<Option<redis::aio::MultiplexedConnection>>>,
) {
    match health {
        Some(health) if health.borrow().is_none() => (),
        Some(health) => {
            let _ = health.changed().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(not(feature = "redis-backend"))]
async fn wait_for_disconnect(_: &mut ()) {
    std::future::pending().await
}

async fn send(socket: &mut WebSocket, frame: String) -> bool {
    matches!(
        timeout(IO_TIMEOUT, socket.send(Message::Text(frame.into()))).await,
        Ok(Ok(()))
    )
}

fn frame(event: &str, channel: Option<&str>, data: &str) -> String {
    #[derive(Serialize)]
    struct ProtocolFrame<'a> {
        event: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        channel: Option<&'a str>,
        data: &'a str,
    }
    serde_json::to_string(&ProtocolFrame {
        event,
        channel,
        data,
    })
    .expect("string serialization")
}

fn protected(channel: &str) -> bool {
    channel.starts_with("private-") || channel.starts_with("presence-")
}

fn is_encrypted(channel: &str) -> bool {
    channel.starts_with("private-encrypted-")
}

fn validate_channel(channel: &str) -> Result<(), &'static str> {
    if channel.is_empty()
        || channel.len() > 164
        || (is_encrypted(channel) && !cfg!(feature = "encrypted-channels"))
        || !channel.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'=' | b'@' | b',' | b'.' | b';')
        })
    {
        return Err("Invalid channel");
    }
    Ok(())
}

fn valid_socket_id(socket: &str) -> bool {
    socket
        .split_once('.')
        .is_some_and(|(node, local)| node.parse::<u64>().is_ok() && local.parse::<u64>().is_ok())
}

fn valid_event(event: &str) -> bool {
    !event.is_empty()
        && event.len() <= 200
        && !event.chars().any(char::is_control)
        && !event.starts_with("pusher:")
        && !event.starts_with("pusher_internal:")
}

struct Publish {
    name: String,
    channels: Vec<String>,
    data: String,
    except_socket: Option<String>,
}

impl Publish {
    fn validate(&self) -> Result<(), StatusCode> {
        if !valid_event(&self.name)
            || self.data.len() > MAX_EVENT_BYTES
            || serde_json::from_str::<Value>(&self.data).is_err()
            || self
                .except_socket
                .as_deref()
                .is_some_and(|id| !valid_socket_id(id))
            || self.channels.is_empty()
            || self.channels.len() > 100
            || self
                .channels
                .iter()
                .any(|channel| validate_channel(channel).is_err())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        #[cfg(feature = "encrypted-channels")]
        if self.channels.iter().any(|channel| is_encrypted(channel))
            && (self.channels.len() != 1 || !crate::pusher_crypto::is_envelope(&self.data))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct PublishRequest {
    name: String,
    channel: Option<String>,
    channels: Option<Vec<String>>,
    data: String,
    socket_id: Option<String>,
}

impl PublishRequest {
    fn validate(self) -> Result<Publish, StatusCode> {
        let mut channels = match (self.channel, self.channels) {
            (Some(channel), None) => vec![channel],
            (None, Some(channels)) => channels,
            _ => return Err(StatusCode::BAD_REQUEST),
        };
        channels.sort_unstable();
        channels.dedup();
        let publish = Publish {
            name: self.name,
            channels,
            data: self.data,
            except_socket: self.socket_id,
        };
        publish.validate()?;
        Ok(publish)
    }
}

#[derive(Deserialize)]
struct Batch {
    batch: Vec<PublishRequest>,
}

async fn publish(
    State(registry): State<Registry>,
    Path(app_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "POST", uri.path(), &params, Some(&body))?;
    let request: PublishRequest =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    app.publish_batch(vec![request.validate()?])
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({})))
}

async fn publish_batch(
    State(registry): State<Registry>,
    Path(app_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "POST", uri.path(), &params, Some(&body))?;
    let batch: Batch = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if batch.batch.is_empty() || batch.batch.len() > 10 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let batch: Vec<_> = batch
        .batch
        .into_iter()
        .map(PublishRequest::validate)
        .collect::<Result<_, _>>()?;
    let status = vec![json!({}); batch.len()];
    app.publish_batch(batch)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({"batch": status})))
}

async fn connection_count(
    State(registry): State<Registry>,
    Path(app_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "GET", uri.path(), &params, None)?;
    Ok(Json(json!({"connections": app.socket_count().await?})))
}

async fn channel_sockets(
    State(registry): State<Registry>,
    Path((app_id, channel)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "GET", uri.path(), &params, None)?;
    let mut sockets: Vec<_> = app.snapshot(&channel).await?.into_keys().collect();
    sockets.sort_unstable();
    Ok(Json(json!({"sockets": sockets})))
}

async fn channel_list(
    State(registry): State<Registry>,
    Path(app_id): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "GET", uri.path(), &params, None)?;
    let attributes = params.get("info").map_or("", String::as_str);
    let prefix = params.get("filter_by_prefix").map_or("", String::as_str);
    let wants_users = attributes
        .split(',')
        .any(|attribute| attribute == "user_count");
    if wants_users && !prefix.starts_with("presence-") {
        return Err(StatusCode::BAD_REQUEST);
    }
    if attributes
        .split(',')
        .any(|attribute| !matches!(attribute, "" | "user_count" | "subscription_count"))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut channels = BTreeMap::new();
    for name in app.channel_names().await? {
        if !name.starts_with(prefix) {
            continue;
        }
        let info = if attributes.is_empty() {
            json!({})
        } else {
            let subscribers = app.snapshot(&name).await?;
            if subscribers.is_empty() {
                continue;
            }
            channel_attributes(&name, &subscribers, attributes, false)?
        };
        channels.insert(name, info);
    }
    Ok(Json(json!({"channels": channels})))
}

fn channel_attributes(
    name: &str,
    subscribers: &HashMap<String, Option<Member>>,
    attributes: &str,
    occupancy: bool,
) -> Result<Value, StatusCode> {
    let mut info = if occupancy {
        json!({"occupied": !subscribers.is_empty()})
    } else {
        json!({})
    };
    for attribute in attributes
        .split(',')
        .filter(|attribute| !attribute.is_empty())
    {
        match attribute {
            "subscription_count" => info["subscription_count"] = json!(subscribers.len()),
            "user_count" if name.starts_with("presence-") => {
                let count = subscribers
                    .values()
                    .flatten()
                    .map(|member| &member.user_id)
                    .collect::<HashSet<_>>()
                    .len();
                info["user_count"] = json!(count);
            }
            _ => return Err(StatusCode::BAD_REQUEST),
        }
    }
    Ok(info)
}

async fn channel_info(
    State(registry): State<Registry>,
    Path((app_id, channel)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "GET", uri.path(), &params, None)?;
    let subscribers = app.snapshot(&channel).await?;
    let info = params.get("info").map_or("", String::as_str);
    Ok(Json(channel_attributes(
        &channel,
        &subscribers,
        info,
        true,
    )?))
}

async fn presence_users(
    State(registry): State<Registry>,
    Path((app_id, channel)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let app = registry.verify(&app_id, "GET", uri.path(), &params, None)?;
    if !channel.starts_with("presence-") {
        return Err(StatusCode::BAD_REQUEST);
    }
    let subscribers = app.snapshot(&channel).await?;
    let ids: HashSet<_> = subscribers
        .values()
        .flatten()
        .map(|member| &member.user_id)
        .collect();
    let users: Vec<_> = ids.into_iter().map(|id| json!({"id": id})).collect();
    Ok(Json(json!({"users": users})))
}

impl Registry {
    fn verify(
        &self,
        app_id: &str,
        method: &str,
        path: &str,
        query: &BTreeMap<String, String>,
        body: Option<&[u8]>,
    ) -> Result<&ReverbApp, StatusCode> {
        let app = self.0.by_id.get(app_id).ok_or(StatusCode::NOT_FOUND)?;
        let unauthorized = StatusCode::UNAUTHORIZED;
        let signed_at = query
            .get("auth_timestamp")
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or(unauthorized)?;
        if signed_at.abs_diff(jiff::Timestamp::now().as_second()) > SIGNATURE_WINDOW
            || query.get("auth_key") != Some(&app.0.config.key)
            || query.get("auth_version").map(String::as_str) != Some("1.0")
        {
            return Err(unauthorized);
        }
        if let Some(body) = body {
            if query.get("body_md5").map(String::as_str)
                != Some(&format!("{:x}", md5::compute(body)))
            {
                return Err(unauthorized);
            }
        }
        let signature = query.get("auth_signature").ok_or(unauthorized)?;
        if !verify(
            &app.0.config.secret,
            &rest_input(method, path, query),
            signature,
        ) {
            return Err(unauthorized);
        }
        Ok(app)
    }
}
