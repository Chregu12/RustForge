//! Public, private, and presence subscriptions.

use crate::{
    connection::SendSocket,
    presence::{parse_member_added, parse_member_removed, parse_presence_members},
    EchoError, EchoResult, Event, EventHandler, MemberHandler, PresenceHandler, PresenceMember,
};
use dashmap::DashMap;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelType {
    Public,
    Private,
    Presence,
}

#[derive(Default)]
struct Listeners {
    events: DashMap<String, Vec<EventHandler>>,
    namespace: Option<Arc<str>>,
}

impl Listeners {
    fn named(namespace: Option<Arc<str>>) -> Self {
        Self {
            events: DashMap::new(),
            namespace,
        }
    }

    fn key(&self, event: &str) -> String {
        if let Some(name) = event.strip_prefix(['.', '\\']) {
            return name.to_owned();
        }
        match &self.namespace {
            Some(namespace) => format!("{namespace}\\{event}").replace('.', "\\"),
            None => event.to_owned(),
        }
    }

    fn listen(&self, event: &str, handler: EventHandler) {
        self.events
            .entry(self.key(event))
            .or_default()
            .push(handler);
    }

    fn remove(&self, event: &str) {
        self.events.remove(&self.key(event));
    }

    fn dispatch(&self, event: Event) {
        let handlers = self
            .events
            .get(&event.event)
            .map(|entry| entry.clone())
            .unwrap_or_default();
        for handler in handlers {
            run_callback(|| handler(event.clone()));
        }
    }
}

fn run_callback<F: FnOnce()>(callback: F) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)).is_err() {
        tracing::warn!("Echo channel callback panicked");
    }
}

pub struct Channel {
    pub name: String,
    pub channel_type: ChannelType,
    event_rx: Option<broadcast::Receiver<Event>>,
    listeners: Listeners,
}

impl Channel {
    /// Construct a manually driven channel. Subscriptions created through Echo
    /// are driven by the connection automatically.
    pub fn new(
        name: String,
        channel_type: ChannelType,
        event_rx: broadcast::Receiver<Event>,
    ) -> Self {
        Self {
            name,
            channel_type,
            event_rx: Some(event_rx),
            listeners: Listeners::default(),
        }
    }

    pub(crate) fn connected(name: String, namespace: Option<Arc<str>>) -> Self {
        Self {
            name,
            channel_type: ChannelType::Public,
            event_rx: None,
            listeners: Listeners::named(namespace),
        }
    }

    pub fn listen<F: Fn(Event) + Send + Sync + 'static>(&self, event: &str, handler: F) -> &Self {
        self.listeners.listen(event, Arc::new(handler));
        self
    }

    pub fn stop_listening(&self, event: &str) -> &Self {
        self.listeners.remove(event);
        self
    }

    pub async fn start_listening(&mut self) {
        let Some(receiver) = &mut self.event_rx else {
            return;
        };
        loop {
            match receiver.recv().await {
                Ok(event) if event.channel.as_deref() == Some(&self.name) => {
                    self.listeners.dispatch(event);
                }
                Err(broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    }

    pub(crate) fn dispatch(&self, event: Event) {
        self.listeners.dispatch(event);
    }
}

pub struct PrivateChannel {
    pub name: String,
    /// Proof for the subscription made on the initial socket.
    pub auth: String,
    listeners: Listeners,
    sender: Option<SendSocket>,
    #[cfg(feature = "encrypted-channels")]
    encryption: Mutex<EncryptionState>,
}

#[cfg(feature = "encrypted-channels")]
#[derive(Default)]
struct EncryptionState {
    key: Option<rf_broadcast::pusher_crypto::ChannelKey>,
    next_refresh: Option<std::time::Instant>,
}

impl PrivateChannel {
    pub fn new(name: String, _event_rx: broadcast::Receiver<Event>, auth: String) -> Self {
        Self {
            name,
            auth,
            listeners: Listeners::default(),
            sender: None,
            #[cfg(feature = "encrypted-channels")]
            encryption: Mutex::default(),
        }
    }

    pub(crate) fn connected(
        name: String,
        auth: String,
        namespace: Option<Arc<str>>,
        sender: SendSocket,
    ) -> Self {
        Self {
            name,
            auth,
            listeners: Listeners::named(namespace),
            sender: Some(sender),
            #[cfg(feature = "encrypted-channels")]
            encryption: Mutex::default(),
        }
    }

    pub fn listen<F: Fn(Event) + Send + Sync + 'static>(&self, event: &str, handler: F) -> &Self {
        self.listeners.listen(event, Arc::new(handler));
        self
    }

    pub fn stop_listening(&self, event: &str) -> &Self {
        self.listeners.remove(event);
        self
    }

    pub fn listen_for_whisper<F: Fn(Event) + Send + Sync + 'static>(
        &self,
        event: &str,
        handler: F,
    ) -> &Self {
        self.listen(&format!(".client-{event}"), handler)
    }

    /// Queue a client event. Use [Self::try_whisper] to handle enqueue errors.
    pub fn whisper(&self, event: &str, data: serde_json::Value) -> &Self {
        if let Err(error) = self.try_whisper(event, data) {
            tracing::debug!(%error, "Echo failed to queue client event");
        }
        self
    }

    pub fn try_whisper(&self, event: &str, data: serde_json::Value) -> EchoResult<()> {
        if self.name.starts_with("private-encrypted-") {
            return Err(EchoError::ChannelError(
                "Encrypted channels do not support client whispers".into(),
            ));
        }
        send_whisper(&self.sender, &self.name, event, data)
    }

    #[cfg(feature = "encrypted-channels")]
    pub(crate) fn set_key(&self, key: rf_broadcast::pusher_crypto::ChannelKey) {
        self.encryption
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .key = Some(key);
    }

    #[cfg(feature = "encrypted-channels")]
    pub(crate) fn decrypt(&self, data: &serde_json::Value) -> Option<serde_json::Value> {
        let state = self
            .encryption
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.key.as_ref()?.decrypt(data).ok()
    }

    #[cfg(feature = "encrypted-channels")]
    pub(crate) fn take_refresh_slot(&self) -> bool {
        let now = std::time::Instant::now();
        let mut state = self
            .encryption
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if state.next_refresh.is_some_and(|next| next > now) {
            return false;
        }
        state.next_refresh = Some(now + std::time::Duration::from_secs(5));
        true
    }

    pub(crate) fn dispatch(&self, event: Event) {
        self.listeners.dispatch(event);
    }
}

#[derive(Default)]
struct Presence {
    members: HashMap<String, PresenceMember>,
    ready: bool,
    here: Option<PresenceHandler>,
    joining: Option<MemberHandler>,
    leaving: Option<MemberHandler>,
}

pub struct PresenceChannel {
    pub name: String,
    /// Proof for the subscription made on the initial socket.
    pub auth: String,
    /// Encoded presence identity used on the initial socket.
    pub channel_data: String,
    listeners: Listeners,
    presence: Mutex<Presence>,
    sender: Option<SendSocket>,
}

impl PresenceChannel {
    pub fn new(name: String, _event_rx: broadcast::Receiver<Event>, auth: String) -> Self {
        Self {
            name,
            auth,
            channel_data: String::new(),
            listeners: Listeners::default(),
            presence: Mutex::new(Presence::default()),
            sender: None,
        }
    }

    pub(crate) fn connected(
        name: String,
        auth: String,
        channel_data: String,
        namespace: Option<Arc<str>>,
        sender: SendSocket,
    ) -> Self {
        Self {
            name,
            auth,
            channel_data,
            listeners: Listeners::named(namespace),
            presence: Mutex::new(Presence::default()),
            sender: Some(sender),
        }
    }

    pub fn listen<F: Fn(Event) + Send + Sync + 'static>(&self, event: &str, handler: F) -> &Self {
        self.listeners.listen(event, Arc::new(handler));
        self
    }

    pub fn here<F: Fn(Vec<PresenceMember>) + Send + Sync + 'static>(&self, handler: F) -> &Self {
        let handler: PresenceHandler = Arc::new(handler);
        let members = {
            let mut state = self.state();
            state.here = Some(handler.clone());
            state
                .ready
                .then(|| state.members.values().cloned().collect())
        };
        if let Some(members) = members {
            run_callback(|| handler(members));
        }
        self
    }

    pub fn joining<F: Fn(PresenceMember) + Send + Sync + 'static>(&self, handler: F) -> &Self {
        self.state().joining = Some(Arc::new(handler));
        self
    }

    pub fn leaving<F: Fn(PresenceMember) + Send + Sync + 'static>(&self, handler: F) -> &Self {
        self.state().leaving = Some(Arc::new(handler));
        self
    }

    pub fn stop_listening(&self, event: &str) -> &Self {
        self.listeners.remove(event);
        self
    }

    pub fn members(&self) -> Vec<PresenceMember> {
        self.state().members.values().cloned().collect()
    }

    pub fn member_count(&self) -> usize {
        self.state().members.len()
    }

    pub fn listen_for_whisper<F: Fn(Event) + Send + Sync + 'static>(
        &self,
        event: &str,
        handler: F,
    ) -> &Self {
        self.listen(&format!(".client-{event}"), handler)
    }

    pub fn whisper(&self, event: &str, data: serde_json::Value) -> &Self {
        if let Err(error) = self.try_whisper(event, data) {
            tracing::debug!(%error, "Echo failed to queue client event");
        }
        self
    }

    pub fn try_whisper(&self, event: &str, data: serde_json::Value) -> EchoResult<()> {
        send_whisper(&self.sender, &self.name, event, data)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Presence> {
        self.presence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state();
        state.ready = false;
        state.members.clear();
    }

    pub(crate) fn dispatch(&self, event: Event) {
        match event.event.as_str() {
            "pusher_internal:subscription_succeeded" | "pusher:subscription_succeeded" => {
                let members = parse_presence_members(&event.data);
                let here = {
                    let mut state = self.state();
                    state.ready = true;
                    state.members = members
                        .iter()
                        .cloned()
                        .map(|member| (member.user_id.clone(), member))
                        .collect();
                    state.here.clone()
                };
                if let Some(handler) = here {
                    run_callback(|| handler(members));
                }
            }
            "pusher_internal:member_added" | "pusher:member_added" => {
                if let Some(member) = parse_member_added(&event.data) {
                    let joining = {
                        let mut state = self.state();
                        let previous = state.members.insert(member.user_id.clone(), member.clone());
                        if previous.is_none() {
                            state.joining.clone()
                        } else {
                            None
                        }
                    };
                    if let Some(handler) = joining {
                        run_callback(|| handler(member));
                    }
                }
            }
            "pusher_internal:member_removed" | "pusher:member_removed" => {
                if let Some(id) = parse_member_removed(&event.data) {
                    let (member, leaving) = {
                        let mut state = self.state();
                        (state.members.remove(&id), state.leaving.clone())
                    };
                    if let (Some(member), Some(handler)) = (member, leaving) {
                        run_callback(|| handler(member));
                    }
                }
            }
            _ => {}
        }
        self.listeners.dispatch(event);
    }
}

fn send_whisper(
    sender: &Option<SendSocket>,
    channel: &str,
    event: &str,
    data: serde_json::Value,
) -> EchoResult<()> {
    if event.is_empty() || event.len() > 190 || event.chars().any(char::is_control) {
        return Err(EchoError::ChannelError("Invalid whisper name".into()));
    }
    let sender = sender
        .as_ref()
        .ok_or_else(|| EchoError::ConnectionError("No active websocket".into()))?;
    sender.send_now(serde_json::json!({
        "event": format!("client-{event}"),
        "channel": channel,
        "data": data.to_string(),
    }))
}
