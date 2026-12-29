//! Own the WebSocket session and reauthorize subscriptions after reconnects.

use crate::{
    auth::{DefaultAuthProvider, PresenceUserInfo},
    pusher, AuthProvider, Channel, Connector, EchoConfig, EchoError, EchoResult, Event,
    PresenceChannel, PrivateChannel,
};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch, Mutex as AsyncMutex},
    task::{JoinHandle, JoinSet},
    time::{sleep, sleep_until, timeout, Instant},
};
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const PONG_TIMEOUT: Duration = Duration::from_secs(30);
type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
struct Session {
    socket_id: String,
    outbound: mpsc::Sender<Message>,
}

#[derive(Clone, Default)]
pub(crate) struct SendSocket(Arc<RwLock<Option<Session>>>);

impl SendSocket {
    fn get(&self) -> Option<Session> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set(&self, session: Option<Session>) {
        *self.0.write().unwrap_or_else(|error| error.into_inner()) = session;
    }

    pub(crate) fn send_now(&self, value: Value) -> EchoResult<()> {
        let socket = self.get().ok_or_else(disconnected)?;
        socket.outbound.try_send(frame(value)).map_err(|_| {
            EchoError::WebSocketError("WebSocket outbound queue is unavailable".into())
        })
    }
}

fn disconnected() -> EchoError {
    EchoError::ConnectionError("No active websocket".into())
}

fn frame(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

impl Session {
    async fn send(&self, message: Message) -> EchoResult<()> {
        timeout(IO_TIMEOUT, self.outbound.send(message))
            .await
            .map_err(|_| EchoError::Timeout("WebSocket outbound queue is full".into()))?
            .map_err(|_| disconnected())
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum ChannelKind {
    Public,
    Private,
    #[cfg(feature = "encrypted-channels")]
    Encrypted,
    Presence,
}

#[derive(Clone)]
enum SubscriptionChannel {
    Public(Arc<Channel>),
    Private(Arc<PrivateChannel>),
    Presence(Arc<PresenceChannel>),
}

impl SubscriptionChannel {
    fn dispatch(&self, event: Event) {
        match self {
            Self::Public(channel) => channel.dispatch(event),
            Self::Private(channel) => channel.dispatch(event),
            Self::Presence(channel) => channel.dispatch(event),
        }
    }

    fn clear(&self) {
        if let Self::Presence(channel) = self {
            channel.clear();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubscriptionStatus {
    Pending,
    Ready,
    Rejected,
}

struct Subscription {
    kind: ChannelKind,
    channel: SubscriptionChannel,
    status: watch::Sender<SubscriptionStatus>,
}

impl Subscription {
    async fn ready(&self) -> EchoResult<()> {
        let mut state = self.status.subscribe();
        let result = timeout(
            IO_TIMEOUT,
            state.wait_for(|status| *status != SubscriptionStatus::Pending),
        )
        .await
        .map_err(|_| EchoError::Timeout("Channel subscription was not acknowledged".into()))?
        .map_err(|_| disconnected())?;
        if *result != SubscriptionStatus::Ready {
            return Err(EchoError::ChannelError(
                "Channel subscription rejected".into(),
            ));
        }
        Ok(())
    }
}

struct State {
    config: EchoConfig,
    auth: Arc<dyn AuthProvider>,
    ws_tls: Arc<rf_tls::rustls::ClientConfig>,
    socket: SendSocket,
    subscriptions: Mutex<HashMap<String, Arc<Subscription>>>,
    operations: AsyncMutex<()>,
}

impl State {
    fn subscriptions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Subscription>>> {
        self.subscriptions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn reset_subscriptions(&self) {
        for subscription in self.subscriptions().values() {
            subscription
                .status
                .send_replace(SubscriptionStatus::Pending);
            subscription.channel.clear();
        }
    }

    async fn get_proof(
        &self,
        kind: ChannelKind,
        name: &str,
        session: &Session,
    ) -> EchoResult<Proof> {
        let socket = &session.socket_id;
        let proof = match kind {
            ChannelKind::Public => Proof {
                auth: String::new(),
                presence: None,
                #[cfg(feature = "encrypted-channels")]
                key: None,
            },
            ChannelKind::Private => Proof {
                auth: self.auth.authenticate(name, socket).await?,
                presence: None,
                #[cfg(feature = "encrypted-channels")]
                key: None,
            },
            #[cfg(feature = "encrypted-channels")]
            ChannelKind::Encrypted => {
                let auth = self.auth.authenticate_encrypted(name, socket).await?;
                Proof {
                    auth: auth.auth,
                    presence: None,
                    key: Some(auth.key),
                }
            }
            ChannelKind::Presence => {
                let hint = PresenceUserInfo {
                    user_id: socket.clone(),
                    user_info: Value::Null,
                };
                let signed = self.auth.authenticate_presence(name, socket, &hint).await?;
                Proof {
                    auth: signed.auth,
                    presence: Some(signed.channel_data),
                    #[cfg(feature = "encrypted-channels")]
                    key: None,
                }
            }
        };
        Ok(proof)
    }

    fn dispatch(self: &Arc<Self>, event: Event) {
        let Some(name) = &event.channel else { return };
        let subscription = self.subscriptions().get(name).cloned();
        let Some(subscription) = subscription else {
            return;
        };
        match event.event.as_str() {
            pusher::events::SUBSCRIPTION_SUCCEEDED | "pusher_internal:subscription_succeeded" => {
                subscription.channel.dispatch(event);
                subscription.status.send_replace(SubscriptionStatus::Ready);
            }
            pusher::events::SUBSCRIPTION_ERROR | "pusher_internal:subscription_error" => {
                subscription
                    .status
                    .send_replace(SubscriptionStatus::Rejected);
                subscription.channel.dispatch(event);
            }
            _ if *subscription.status.borrow() == SubscriptionStatus::Ready => {
                #[cfg(feature = "encrypted-channels")]
                if subscription.kind == ChannelKind::Encrypted {
                    if let SubscriptionChannel::Private(channel) = &subscription.channel {
                        self.dispatch_encrypted(channel.clone(), subscription, event);
                        return;
                    }
                }
                subscription.channel.dispatch(event);
            }
            _ => {}
        }
    }

    #[cfg(feature = "encrypted-channels")]
    fn dispatch_encrypted(
        self: &Arc<Self>,
        channel: Arc<PrivateChannel>,
        subscription: Arc<Subscription>,
        mut event: Event,
    ) {
        if event.event.starts_with("pusher:") || event.event.starts_with("pusher_internal:") {
            channel.dispatch(event);
            return;
        }
        if let Some(plaintext) = channel.decrypt(&event.data) {
            event.data = plaintext;
            channel.dispatch(event);
            return;
        }
        let Some(session) = self.socket.get() else {
            return;
        };
        if !channel.take_refresh_slot() {
            return;
        }
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let auth = timeout(
                IO_TIMEOUT,
                state
                    .auth
                    .authenticate_encrypted(&channel.name, &session.socket_id),
            )
            .await;
            let Ok(Ok(auth)) = auth else { return };
            if state
                .socket
                .get()
                .is_none_or(|current| current.socket_id != session.socket_id)
                || !state
                    .subscriptions()
                    .get(&channel.name)
                    .is_some_and(|current| Arc::ptr_eq(current, &subscription))
            {
                return;
            }
            channel.set_key(auth.key);
            if let Some(plaintext) = channel.decrypt(&event.data) {
                event.data = plaintext;
                channel.dispatch(event);
            }
        });
    }

    fn subscription_snapshot(&self) -> Vec<(String, Arc<Subscription>)> {
        self.subscriptions()
            .iter()
            .map(|(name, sub)| (name.clone(), sub.clone()))
            .collect()
    }

    async fn resubscribe(&self, session: Session, subscriptions: Vec<(String, Arc<Subscription>)>) {
        for (name, subscription) in subscriptions {
            let result = async {
                let proof = self.get_proof(subscription.kind, &name, &session).await?;
                let _operation = self.operations.lock().await;
                if self
                    .subscriptions()
                    .get(&name)
                    .is_some_and(|sub| Arc::ptr_eq(sub, &subscription))
                {
                    #[cfg(feature = "encrypted-channels")]
                    if let (Some(key), SubscriptionChannel::Private(channel)) =
                        (proof.key.as_ref(), &subscription.channel)
                    {
                        channel.set_key(key.clone());
                    }
                    session.send(proof.frame(&name)).await?;
                }
                Ok::<_, EchoError>(())
            }
            .await;
            if result.is_err() {
                subscription
                    .status
                    .send_replace(SubscriptionStatus::Rejected);
            }
        }
    }
}

struct Proof {
    auth: String,
    presence: Option<String>,
    #[cfg(feature = "encrypted-channels")]
    key: Option<rf_broadcast::pusher_crypto::ChannelKey>,
}

impl Proof {
    fn frame(&self, name: &str) -> Message {
        let mut data = json!({"channel": name});
        if !self.auth.is_empty() {
            data["auth"] = json!(self.auth);
        }
        if let Some(presence) = &self.presence {
            data["channel_data"] = json!(presence);
        }
        frame(json!({"event":"pusher:subscribe","data":data}))
    }
}

/// Real-time Pusher Channels/Reverb client. It waits for the protocol
/// handshake before returning from `connect` and confirms each subscription.
pub struct Echo {
    state: Arc<State>,
    task: AsyncMutex<Option<JoinHandle<()>>>,
}

impl Echo {
    pub fn new(config: EchoConfig) -> Self {
        Self::build(config, None, rf_tls::webpki_roots())
            .expect("initialize Echo pure ML-KEM transport")
    }

    /// Trust a private CA for the WebSocket and default authorization endpoint.
    pub fn with_private_roots(config: EchoConfig, pem: &[u8]) -> EchoResult<Self> {
        let roots = rf_tls::roots_from_pem(pem)
            .map_err(|_| EchoError::ConfigError("Invalid Echo private trust roots".into()))?;
        Self::build(config, None, roots)
    }

    pub fn with_auth_provider(config: EchoConfig, auth_provider: Arc<dyn AuthProvider>) -> Self {
        Self::build(config, Some(auth_provider), rf_tls::webpki_roots())
            .expect("initialize Echo pure ML-KEM transport")
    }

    fn build(
        config: EchoConfig,
        auth: Option<Arc<dyn AuthProvider>>,
        roots: rf_tls::rustls::RootCertStore,
    ) -> EchoResult<Self> {
        let auth = match auth {
            Some(auth) => auth,
            None => Arc::new(DefaultAuthProvider::with_roots(
                config.auth_endpoint.clone(),
                config.auth_headers.clone(),
                config.csrf_token.clone(),
                roots.clone(),
            )?),
        };
        let ws_tls =
            rf_tls::client_config(rf_tls::TlsKeyExchange::default(), roots).map_err(|_| {
                EchoError::ConfigError("Could not configure pure ML-KEM for Echo".into())
            })?;
        Ok(Self {
            state: Arc::new(State {
                config,
                auth,
                ws_tls: Arc::new(ws_tls),
                socket: SendSocket::default(),
                subscriptions: Mutex::default(),
                operations: AsyncMutex::default(),
            }),
            task: AsyncMutex::default(),
        })
    }

    pub async fn connect(&self) -> EchoResult<()> {
        let mut task = self.task.lock().await;
        if task.as_ref().is_some_and(|task| !task.is_finished()) {
            return if self.state.socket.get().is_some() {
                Ok(())
            } else {
                Err(disconnected())
            };
        }
        let live = LiveSocket::connect(&self.state.config, self.state.ws_tls.clone()).await?;
        let subscriptions = self.state.subscription_snapshot();
        self.state.socket.set(Some(live.session.clone()));
        let state = self.state.clone();
        *task = Some(tokio::spawn(async move {
            LiveSocket::run(state, live, subscriptions).await
        }));
        Ok(())
    }

    pub async fn socket_id(&self) -> Option<String> {
        self.state.socket.get().map(|session| session.socket_id)
    }

    pub async fn channel(&self, name: &str) -> EchoResult<Arc<Channel>> {
        match self.subscribe(name.to_owned(), ChannelKind::Public).await? {
            SubscriptionChannel::Public(channel) => Ok(channel),
            _ => Err(EchoError::ChannelError("Channel type mismatch".into())),
        }
    }

    pub async fn private(&self, name: &str) -> EchoResult<Arc<PrivateChannel>> {
        match self
            .subscribe(format!("private-{name}"), ChannelKind::Private)
            .await?
        {
            SubscriptionChannel::Private(channel) => Ok(channel),
            _ => Err(EchoError::ChannelError("Channel type mismatch".into())),
        }
    }

    /// Subscribe to a Pusher encrypted private channel.
    #[cfg(feature = "encrypted-channels")]
    pub async fn private_encrypted(&self, name: &str) -> EchoResult<Arc<PrivateChannel>> {
        match self
            .subscribe(format!("private-encrypted-{name}"), ChannelKind::Encrypted)
            .await?
        {
            SubscriptionChannel::Private(channel) => Ok(channel),
            _ => Err(EchoError::ChannelError("Channel type mismatch".into())),
        }
    }

    pub async fn join(&self, name: &str) -> EchoResult<Arc<PresenceChannel>> {
        match self
            .subscribe(format!("presence-{name}"), ChannelKind::Presence)
            .await?
        {
            SubscriptionChannel::Presence(channel) => Ok(channel),
            _ => Err(EchoError::ChannelError("Channel type mismatch".into())),
        }
    }

    async fn subscribe(&self, name: String, kind: ChannelKind) -> EchoResult<SubscriptionChannel> {
        let _guard = self.state.operations.lock().await;
        let previous = self.state.subscriptions().get(&name).cloned();
        if let Some(previous) = previous {
            if previous.kind != kind {
                return Err(EchoError::ChannelError("Channel type mismatch".into()));
            }
            if *previous.status.borrow() == SubscriptionStatus::Ready {
                previous.ready().await?;
                return Ok(previous.channel.clone());
            }
            self.state.subscriptions().remove(&name);
        }

        let session = self.state.socket.get().ok_or_else(disconnected)?;
        let proof = self.state.get_proof(kind, &name, &session).await?;
        let namespace = self.state.config.namespace.as_deref().map(Arc::<str>::from);
        let channel = match kind {
            ChannelKind::Public => {
                SubscriptionChannel::Public(Arc::new(Channel::connected(name.clone(), namespace)))
            }
            ChannelKind::Private => {
                SubscriptionChannel::Private(Arc::new(PrivateChannel::connected(
                    name.clone(),
                    proof.auth.clone(),
                    namespace,
                    self.state.socket.clone(),
                )))
            }
            #[cfg(feature = "encrypted-channels")]
            ChannelKind::Encrypted => {
                let channel = PrivateChannel::connected(
                    name.clone(),
                    proof.auth.clone(),
                    namespace,
                    self.state.socket.clone(),
                );
                let key = proof
                    .key
                    .as_ref()
                    .ok_or_else(|| EchoError::AuthError("Missing encrypted channel key".into()))?;
                channel.set_key(key.clone());
                SubscriptionChannel::Private(Arc::new(channel))
            }
            ChannelKind::Presence => {
                SubscriptionChannel::Presence(Arc::new(PresenceChannel::connected(
                    name.clone(),
                    proof.auth.clone(),
                    proof.presence.clone().unwrap_or_default(),
                    namespace,
                    self.state.socket.clone(),
                )))
            }
        };
        let (status, _) = watch::channel(SubscriptionStatus::Pending);
        let subscription = Arc::new(Subscription {
            kind,
            channel: channel.clone(),
            status,
        });
        self.state
            .subscriptions()
            .insert(name.clone(), subscription.clone());
        let result = async {
            session.send(proof.frame(&name)).await?;
            subscription.ready().await
        }
        .await;
        if result.is_err() {
            self.state.subscriptions().remove(&name);
            let _ = session.send(unsubscribe(&name)).await;
        }
        result.map(|()| channel)
    }

    /// Leave the named public channel and its private/presence variants.
    /// A prefixed name selects the exact subscription.
    pub async fn leave(&self, name: &str) -> EchoResult<()> {
        let _guard = self.state.operations.lock().await;
        let names = if name.starts_with("private-") || name.starts_with("presence-") {
            vec![name.to_owned()]
        } else {
            vec![
                name.to_owned(),
                format!("private-{name}"),
                format!("presence-{name}"),
                format!("private-encrypted-{name}"),
            ]
        };
        for name in names {
            let removed = self.state.subscriptions().remove(&name);
            if let Some(subscription) = removed {
                subscription.channel.clear();
                if let Some(session) = self.state.socket.get() {
                    session.send(unsubscribe(&name)).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn disconnect(&self) -> EchoResult<()> {
        let mut slot = self.task.lock().await;
        let Some(mut task) = slot.take() else {
            return Ok(());
        };
        if let Some(session) = self.state.socket.get() {
            let _ = session.send(Message::Close(None)).await;
        }
        if timeout(IO_TIMEOUT, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
        self.state.socket.set(None);
        self.state.reset_subscriptions();
        Ok(())
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().take() {
            task.abort();
        }
        self.state.socket.set(None);
    }
}

fn unsubscribe(name: &str) -> Message {
    frame(json!({"event":"pusher:unsubscribe","data":{"channel":name}}))
}

#[derive(Deserialize)]
struct Incoming {
    event: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    data: Value,
}

impl Incoming {
    fn parse(text: &str) -> EchoResult<Self> {
        let mut parsed: Self = serde_json::from_str(text)
            .map_err(|_| EchoError::SerializationError("Invalid Pusher frame".into()))?;
        if let Value::String(data) = &parsed.data {
            if let Ok(decoded) = serde_json::from_str::<Value>(data) {
                parsed.data = decoded;
            }
        }
        Ok(parsed)
    }
}

struct LiveSocket {
    ws: WebSocket,
    session: Session,
    outbound: mpsc::Receiver<Message>,
    activity: Duration,
}

#[derive(PartialEq, Eq)]
enum Reconnect {
    Stop,
    AfterDelay,
    Now,
}

impl LiveSocket {
    async fn connect(
        config: &EchoConfig,
        tls: Arc<rf_tls::rustls::ClientConfig>,
    ) -> EchoResult<Self> {
        if matches!(config.broadcaster, Connector::Ably { .. }) {
            return Err(EchoError::ConfigError(
                "This client requires a Pusher protocol endpoint".into(),
            ));
        }
        let url = config.broadcaster.websocket_url();
        timeout(IO_TIMEOUT, Self::handshake(&url, tls))
            .await
            .map_err(|_| EchoError::Timeout("Pusher handshake timed out".into()))?
    }

    async fn handshake(url: &str, tls: Arc<rf_tls::rustls::ClientConfig>) -> EchoResult<Self> {
        let address = reqwest::Url::parse(url)
            .map_err(|_| EchoError::ConfigError("Invalid WebSocket endpoint".into()))?;
        if !(address.scheme() == "wss"
            || (address.scheme() == "ws"
                && address.host_str().is_some_and(rf_tls::is_loopback_host)))
        {
            return Err(EchoError::ConfigError(
                "Echo WebSocket endpoint requires WSS".into(),
            ));
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(512 * 1024))
            .max_frame_size(Some(512 * 1024));
        let (mut ws, _) = connect_async_tls_with_config(
            url,
            Some(config),
            false,
            Some(tokio_tungstenite::Connector::Rustls(tls)),
        )
        .await
        .map_err(|_| EchoError::ConnectionError("Could not open WebSocket".into()))?;
        let (socket_id, activity) =
            loop {
                match ws.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let incoming = Incoming::parse(text.as_str())?;
                        if incoming.event != pusher::events::CONNECTION_ESTABLISHED {
                            return Err(EchoError::ConnectionError(
                                "Pusher server rejected the connection handshake".into(),
                            ));
                        }
                        let data: pusher::ConnectionEstablished =
                            serde_json::from_value(incoming.data).map_err(|_| {
                                EchoError::ConnectionError(
                                    "Pusher handshake did not contain a socket ID".into(),
                                )
                            })?;
                        if !data.socket_id.split_once('.').is_some_and(|(a, b)| {
                            a.parse::<u64>().is_ok() && b.parse::<u64>().is_ok()
                        }) {
                            return Err(EchoError::ConnectionError(
                                "Invalid Pusher socket ID".into(),
                            ));
                        }
                        break (
                            data.socket_id,
                            Duration::from_secs(u64::from(
                                data.activity_timeout.unwrap_or(120).clamp(1, 120),
                            )),
                        );
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        ws.flush().await.map_err(|_| disconnected())?;
                    }
                    _ => return Err(disconnected()),
                }
            };
        let (sender, outbound) = mpsc::channel(64);
        Ok(Self {
            ws,
            session: Session {
                socket_id,
                outbound: sender,
            },
            outbound,
            activity,
        })
    }

    async fn run(
        state: Arc<State>,
        mut live: Self,
        mut subscriptions: Vec<(String, Arc<Subscription>)>,
    ) {
        loop {
            let mut auth = JoinSet::new();
            auth.spawn({
                let state = state.clone();
                let session = live.session.clone();
                async move { state.resubscribe(session, subscriptions).await }
            });
            let reconnect = live.drive(&state).await;
            auth.abort_all();
            while auth.join_next().await.is_some() {}
            state.socket.set(None);
            state.reset_subscriptions();
            if reconnect == Reconnect::Stop || !state.config.auto_reconnect {
                return;
            }

            let mut connected = None;
            for attempt in 0..state.config.max_reconnect_attempts {
                if reconnect == Reconnect::AfterDelay || attempt > 0 {
                    sleep(Duration::from_millis(state.config.reconnect_delay_ms)).await;
                }
                if let Ok(socket) = Self::connect(&state.config, state.ws_tls.clone()).await {
                    connected = Some(socket);
                    break;
                }
            }
            let Some(socket) = connected else { return };
            live = socket;
            subscriptions = state.subscription_snapshot();
            state.socket.set(Some(live.session.clone()));
        }
    }

    async fn drive(&mut self, state: &Arc<State>) -> Reconnect {
        let mut next_activity = Instant::now() + self.activity;
        let mut pinged = false;
        loop {
            let outbound = tokio::select! {
                incoming = self.ws.next() => {
                    next_activity = Instant::now() + self.activity;
                    pinged = false;
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let Ok(message) = Incoming::parse(text.as_str()) else { continue };
                            if message.event == pusher::events::PING {
                                frame(json!({"event":pusher::events::PONG,"data":{}}))
                            } else {
                                state.dispatch(Event { event: message.event, channel: message.channel, data: message.data });
                                continue;
                            }
                        }
                        Some(Ok(Message::Ping(_))) => {
                            if !matches!(timeout(IO_TIMEOUT, self.ws.flush()).await, Ok(Ok(()))) {
                                return Reconnect::AfterDelay;
                            }
                            continue;
                        }
                        Some(Ok(Message::Close(close))) => {
                            let _ = timeout(IO_TIMEOUT, self.ws.flush()).await;
                            return match close.map(|close| u16::from(close.code)) {
                                Some(4000..=4099) => Reconnect::Stop,
                                Some(4200..=4299) => Reconnect::Now,
                                _ => Reconnect::AfterDelay,
                            };
                        }
                        Some(Ok(_)) => continue,
                        _ => return Reconnect::AfterDelay,
                    }
                }
                outbound = self.outbound.recv() => match outbound {
                    Some(message) => message,
                    None => return Reconnect::Stop,
                },
                _ = sleep_until(next_activity) => {
                    if pinged { return Reconnect::AfterDelay; }
                    pinged = true;
                    next_activity = Instant::now() + PONG_TIMEOUT;
                    frame(json!({"event":pusher::events::PING,"data":{}}))
                }
            };
            let stop = matches!(outbound, Message::Close(_));
            let written = timeout(IO_TIMEOUT, self.ws.send(outbound)).await;
            if stop {
                return Reconnect::Stop;
            }
            if !matches!(written, Ok(Ok(()))) {
                return Reconnect::AfterDelay;
            }
        }
    }
}
