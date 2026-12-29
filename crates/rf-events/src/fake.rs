//! Task-local event interception for tests.

use crate::{typed, EventFacade, EventManager, GLOBAL_EVENT};
use serde_json::Value;
use std::{
    any::{type_name, Any},
    collections::HashSet,
    future::Future,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

type Payload = Arc<dyn Any + Send + Sync>;

#[derive(Default)]
struct Records {
    named: Vec<(String, Value)>,
    typed: Vec<(Payload, Option<Duration>)>,
}

enum Selection {
    All,
    Only(HashSet<String>),
    Except(HashSet<String>),
}

/// Captures events only inside `scope` or `scope_sync`. Clones share records.
///
/// Typed events are selected with `std::any::type_name::<T>()`. Intercepted
/// delayed events are recorded at scheduling time without starting a thread.
/// Recorded values stay in memory until the fake and its clones are dropped.
#[derive(Clone)]
pub struct EventFake {
    selection: Arc<Selection>,
    records: Arc<Mutex<Records>>,
}

// Listener changes made while a fake is active must never leak into other
// requests. Clone only callback handles, never the parent history.
pub(crate) struct Scope {
    pub(crate) named: RwLock<EventManager>,
    pub(crate) typed: RwLock<typed::Listeners>,
    layers: Vec<EventFake>,
}

tokio::task_local! {
    static ACTIVE: Arc<Scope>;
}

pub(crate) fn current() -> Option<Arc<Scope>> {
    ACTIVE.try_with(Arc::clone).ok()
}

pub(crate) fn manager(scope: &Option<Arc<Scope>>) -> &RwLock<EventManager> {
    scope.as_ref().map_or(&GLOBAL_EVENT, |s| &s.named)
}

pub(crate) fn intercept(name: &str) -> Option<EventFake> {
    let active = current()?;
    active
        .layers
        .iter()
        .rev()
        .find(|fake| match &*fake.selection {
            Selection::All => true,
            Selection::Only(set) => set.contains(name),
            Selection::Except(set) => !set.contains(name),
        })
        .cloned()
}

impl EventFacade {
    /// Create a fake. Activate it around the code under test.
    ///
    /// ```
    /// use rf_events::EventFacade as Event;
    /// let fake = Event::fake();
    /// fake.scope_sync(|| Event::dispatch("order.paid", 42)).unwrap();
    /// fake.assert_dispatched_times("order.paid", 1);
    /// ```
    pub fn fake() -> EventFake {
        EventFake::new(Selection::All)
    }

    /// Intercept the selected names. Other events reach their usual listeners.
    pub fn fake_only(names: impl IntoIterator<Item = impl Into<String>>) -> EventFake {
        EventFake::new(Selection::Only(names.into_iter().map(Into::into).collect()))
    }

    /// Intercept everything except the selected names.
    pub fn fake_except(names: impl IntoIterator<Item = impl Into<String>>) -> EventFake {
        EventFake::new(Selection::Except(
            names.into_iter().map(Into::into).collect(),
        ))
    }
}

impl EventFake {
    fn new(selection: Selection) -> Self {
        Self {
            selection: Arc::new(selection),
            records: Arc::default(),
        }
    }

    fn child(&self) -> Arc<Scope> {
        let outer = current();
        let mut layers = outer.as_ref().map(|s| s.layers.clone()).unwrap_or_default();
        layers.push(self.clone());
        let named = manager(&outer)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .fork();
        let typed = typed::bus(&outer)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Arc::new(Scope {
            named: RwLock::new(named),
            typed: RwLock::new(typed),
            layers,
        })
    }

    /// Intercept dispatches while polling this future. Separately spawned
    /// tasks need their own scope using a clone of the fake.
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        ACTIVE.scope(self.child(), future).await
    }

    /// Intercept dispatches for the duration of a synchronous call.
    pub fn scope_sync<R>(&self, f: impl FnOnce() -> R) -> R {
        ACTIVE.sync_scope(self.child(), f)
    }

    fn records(&self) -> std::sync::MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn record(&self, name: &str, data: Value) {
        self.records().named.push((name.to_owned(), data));
    }

    pub(crate) fn record_typed<E: Send + Sync + 'static>(&self, data: E, delay: Option<Duration>) {
        self.records().typed.push((Arc::new(data), delay));
    }

    /// Return intercepted JSON values in dispatch order.
    pub fn dispatched(&self, name: &str) -> Vec<Value> {
        self.records()
            .named
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .collect()
    }

    /// Return captured values and their requested delays, if scheduled.
    pub fn dispatched_typed<E: Send + Sync + 'static>(&self) -> Vec<(Arc<E>, Option<Duration>)> {
        self.records()
            .typed
            .iter()
            .filter_map(|(payload, delay)| {
                Arc::clone(payload)
                    .downcast::<E>()
                    .ok()
                    .map(|event| (event, *delay))
            })
            .collect()
    }

    /// Assert the exact number of intercepted events without printing payloads.
    pub fn assert_dispatched_times(&self, name: &str, expected: usize) {
        let count = self
            .records()
            .named
            .iter()
            .filter(|(key, _)| key == name)
            .count();
        assert_eq!(count, expected, "Unexpected dispatch count for {name}");
    }

    pub fn assert_not_dispatched(&self, name: &str) {
        self.assert_dispatched_times(name, 0);
    }

    pub fn assert_dispatched(&self, name: &str) {
        let found = self.records().named.iter().any(|(key, _)| key == name);
        assert!(found, "Missing event {name}");
    }

    pub fn assert_typed_times<E: Send + Sync + 'static>(&self, expected: usize) {
        let count = self
            .records()
            .typed
            .iter()
            .filter(|(payload, _)| payload.is::<E>())
            .count();
        assert_eq!(
            count,
            expected,
            "Unexpected dispatch count for {}",
            type_name::<E>()
        );
    }

    pub fn assert_nothing_dispatched(&self) {
        let empty = {
            let records = self.records();
            records.named.is_empty() && records.typed.is_empty()
        };
        assert!(empty, "Expected no events to have been dispatched");
    }
}
