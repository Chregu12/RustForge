//! Global event manager for facade pattern

use once_cell::sync::Lazy;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Global event manager instance
/// Uses std::sync::RwLock for synchronous access (no .await needed)
pub static GLOBAL_EVENT: Lazy<RwLock<EventManager>> =
    Lazy::new(|| RwLock::new(EventManager::new()));

/// Event listener callback type
pub type EventListenerFn = Box<dyn Fn(&Value) + Send + Sync>;

/// Invoke a single listener with panic isolation.
///
/// A panicking listener is caught here so it neither poisons any lock held by
/// the caller nor prevents the remaining listeners from running. The panic is
/// swallowed after the default panic hook has reported it (the returned
/// `Result` is discarded intentionally).
pub(crate) fn invoke_isolated(listener: &Arc<EventListenerFn>, data: &Value) {
    // The default panic hook already reports the panic; we swallow the unwind
    // here so one bad listener cannot brick the bus or stop the others.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(data)));
}

/// Event manager that holds event listeners and dispatches events
pub struct EventManager {
    /// Event listeners mapped by event name
    listeners: HashMap<String, Vec<Arc<EventListenerFn>>>,
    /// Event history (for testing/debugging)
    history: Vec<(String, Value)>,
    history_limit: usize,
}

impl Default for EventManager {
    fn default() -> Self {
        Self::new()
    }
}

impl EventManager {
    /// Create a new event manager
    pub fn new() -> Self {
        Self {
            listeners: HashMap::new(),
            history: Vec::new(),
            history_limit: 256,
        }
    }

    pub(crate) fn fork(&self) -> Self {
        Self {
            listeners: self.listeners.clone(),
            history: Vec::new(),
            history_limit: self.history_limit,
        }
    }

    /// Retain at most this many recent named events. Zero disables history
    /// and releases all previously retained payloads. The default is 256.
    pub fn set_history_limit(&mut self, limit: usize) {
        self.history_limit = limit;
        self.history
            .drain(..self.history.len().saturating_sub(limit));
    }

    pub(crate) fn record(&mut self, event_name: &str, data: &Value) {
        if self.history_limit == 0 {
            return;
        }
        if self.history.len() == self.history_limit {
            self.history.remove(0);
        }
        self.history.push((event_name.to_owned(), data.clone()));
    }

    /// Record the event in history and return a snapshot (cloned `Arc` handles)
    /// of the listeners registered for it.
    ///
    /// Callers that hold a shared lock over the manager (e.g. the global
    /// [`EventFacade`](crate::EventFacade)) should call this, **drop the lock**,
    /// and only then invoke the returned listeners. Because the returned handles
    /// are `Arc` clones, listeners run without the lock held, so a panicking
    /// listener cannot poison the lock and a listener that itself calls back into
    /// the bus cannot deadlock on the non-reentrant lock.
    pub fn snapshot_listeners(
        &mut self,
        event_name: &str,
        data: &Value,
    ) -> Vec<Arc<EventListenerFn>> {
        self.record(event_name, data);
        self.listeners.get(event_name).cloned().unwrap_or_default()
    }

    /// Dispatch an event.
    ///
    /// Listeners are snapshotted first, then each is invoked wrapped in
    /// [`std::panic::catch_unwind`] so that a panic in one listener neither
    /// aborts the remaining listeners nor escapes `dispatch`.
    pub fn dispatch(&mut self, event_name: &str, data: Value) -> Result<(), String> {
        let listeners = self.snapshot_listeners(event_name, &data);
        for listener in &listeners {
            invoke_isolated(listener, &data);
        }
        Ok(())
    }

    /// Listen for an event
    pub fn listen<F>(&mut self, event_name: &str, callback: F)
    where
        F: Fn(&Value) + Send + Sync + 'static,
    {
        let listener = Arc::new(Box::new(callback) as EventListenerFn);
        self.listeners
            .entry(event_name.to_string())
            .or_default()
            .push(listener);
    }

    /// Check if an event has listeners
    pub fn has_listeners(&self, event_name: &str) -> bool {
        self.listeners
            .get(event_name)
            .map(|l| !l.is_empty())
            .unwrap_or(false)
    }

    /// Get the number of listeners for an event
    pub fn listener_count(&self, event_name: &str) -> usize {
        self.listeners.get(event_name).map(|l| l.len()).unwrap_or(0)
    }

    /// Forget all listeners for an event
    pub fn forget(&mut self, event_name: &str) {
        self.listeners.remove(event_name);
    }

    /// Forget all listeners
    pub fn forget_all(&mut self) {
        self.listeners.clear();
    }

    /// Get event history (for testing)
    pub fn history(&self) -> &[(String, Value)] {
        &self.history
    }

    /// Clear event history
    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_event_manager_new() {
        let manager = EventManager::new();
        assert_eq!(manager.listener_count("test"), 0);
        assert!(!manager.has_listeners("test"));
    }

    #[test]
    fn test_event_manager_listen() {
        let mut manager = EventManager::new();
        let called = Arc::new(AtomicUsize::new(0));
        let called_clone = called.clone();

        manager.listen("test.event", move |_data| {
            called_clone.fetch_add(1, Ordering::SeqCst);
        });

        assert!(manager.has_listeners("test.event"));
        assert_eq!(manager.listener_count("test.event"), 1);
    }

    #[test]
    fn test_event_manager_dispatch() {
        let mut manager = EventManager::new();
        let called = Arc::new(AtomicUsize::new(0));
        let called_clone = called.clone();

        manager.listen("test.event", move |_data| {
            called_clone.fetch_add(1, Ordering::SeqCst);
        });

        let data = serde_json::json!({ "message": "test" });
        manager.dispatch("test.event", data).unwrap();

        assert_eq!(called.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_event_manager_forget() {
        let mut manager = EventManager::new();
        manager.listen("test.event", |_| {});

        assert!(manager.has_listeners("test.event"));

        manager.forget("test.event");
        assert!(!manager.has_listeners("test.event"));
    }

    #[test]
    fn test_event_manager_history() {
        let mut manager = EventManager::new();
        let data = serde_json::json!({ "test": true });

        manager.dispatch("test.event", data.clone()).unwrap();

        let history = manager.history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].0, "test.event");
        assert_eq!(history[0].1, data);
    }

    #[test]
    fn test_event_manager_clear_history() {
        let mut manager = EventManager::new();
        manager
            .dispatch("test.event", serde_json::json!({}))
            .unwrap();

        assert_eq!(manager.history().len(), 1);

        manager.clear_history();
        assert_eq!(manager.history().len(), 0);
    }
}
