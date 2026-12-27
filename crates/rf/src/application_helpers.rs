//! Application helpers delegate to the same facades used by the request pipeline.
use crate::{Auth, Broadcast, Cache, Config, Context, Jobs, Log, Response, Session, View};
use chrono::{DateTime, NaiveDate, Utc};
use rf_auth::authorization::{Policy, PolicyRegistry};
use rf_broadcast::{BroadcastResult, Channel, Event};
use rf_queue::{Job, QueueError};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

pub use rf_collections::{collect, collection_macro};
pub use rf_request::request;

/// Current, scoped service container, if a provider pipeline is active.
#[cfg(feature = "providers")]
pub fn app() -> Option<rf_providers::Container> {
    crate::App::current()
}

/// Resolve an application service inside the current HTTP request or job.
#[cfg(feature = "providers")]
pub async fn resolve<T: Send + Sync + 'static>() -> rf_providers::Result<Arc<T>> {
    crate::App::make().await
}

/// Get a named guard, or the default guard in this authentication scope.
pub fn auth(name: Option<&str>) -> rf_auth::Guard {
    match name {
        Some(name) => Auth::guard(name),
        None => Auth::guard(&Auth::get_default_guard()),
    }
}

/// Hash at work factor 12. Inputs over bcrypt's 72-byte limit are rejected.
pub fn bcrypt(password: &str) -> rf_auth::AuthResult<String> {
    rf_auth::PasswordHasher::bcrypt(12)?.hash(password)
}

/// Send an event through the broadcast facade.
pub fn broadcast(channel: &Channel, event: &dyn Event) -> BroadcastResult<()> {
    Broadcast::broadcast(channel, event)
}

/// Return true only if the event was dispatched successfully.
pub fn broadcast_if(
    condition: bool,
    channel: &Channel,
    event: &dyn Event,
) -> BroadcastResult<bool> {
    if condition {
        broadcast(channel, event)?;
    }
    Ok(condition)
}

/// Dispatch only when `condition` is false.
pub fn broadcast_unless(
    condition: bool,
    channel: &Channel,
    event: &dyn Event,
) -> BroadcastResult<bool> {
    broadcast_if(!condition, channel, event)
}

/// Read from the active cache. A miss and a backend failure are distinct.
pub fn cache<T: DeserializeOwned + Send>(key: &str) -> rf_cache::CacheResult<Option<T>> {
    Cache::get(key)
}

/// Look up a typed configuration value by its dot-separated key.
pub fn config<T: DeserializeOwned>(key: &str) -> Option<T> {
    Config::get_value(key)
}

/// Read a visible context value. Hidden fields stay private.
pub fn context(key: &str) -> Option<Value> {
    Context::get(key)
}

/// Dispatch with configured routing, middleware and the active fake, if any.
pub fn dispatch<J: Job>(job: J) -> Result<String, QueueError> {
    Jobs::dispatch(job)
}

/// Run a job inline and await its result, without using the queue.
pub async fn dispatch_sync<J: Job>(job: J) -> Result<(), QueueError> {
    job.handle().await
}

/// Write to the default stack.
pub fn info(message: &str) {
    Log::info(message)
}

/// Select a configured channel for structured log records.
pub fn logger(channel: &str) -> rf_logging::Logger {
    Log::channel(channel)
}

/// Current instant. The timezone is always explicit.
pub fn now() -> DateTime<Utc> {
    Utc::now()
}

/// Current calendar date in UTC.
pub fn today() -> NaiveDate {
    now().date_naive()
}

/// Resolve a model's policy from an explicit registry, including the principal type.
pub fn policy<U: 'static, R: 'static>(registry: &PolicyRegistry) -> Option<Arc<dyn Policy<U, R>>> {
    registry.resolve()
}

/// Begin an HTTP response with a status code and add a body or headers.
pub fn response(status: u16) -> rf_response::ResponseBuilder {
    Response::status(status)
}

/// Read a session value in the active request.
pub fn session(key: &str) -> Option<Value> {
    Session::get(key)
}

/// Create a validator for application data. Attach rules before validation.
pub fn validator(fields: HashMap<String, Value>) -> rf_validation::Validator {
    rf_validation::Validator::new(fields)
}

/// Render a view, preserving missing-template and rendering errors.
pub fn view(name: impl Into<String>, data: HashMap<String, Value>) -> rf_view::ViewResult<String> {
    View::try_render(name, data)
}
