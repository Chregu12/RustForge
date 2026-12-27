//! Compatibility exports backed by the shared RustForge event registry.

pub use rf_events::{EventListenerFn as EventListener, EventManager, GLOBAL_EVENT};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
    fn test_event_manager_multiple_listeners() {
        let mut manager = EventManager::new();
        let counter = Arc::new(AtomicUsize::new(0));

        let counter1 = counter.clone();
        manager.listen("test.event", move |_| {
            counter1.fetch_add(1, Ordering::SeqCst);
        });

        let counter2 = counter.clone();
        manager.listen("test.event", move |_| {
            counter2.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(manager.listener_count("test.event"), 2);

        manager
            .dispatch("test.event", serde_json::json!({}))
            .unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 2);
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
    fn test_event_manager_forget_all() {
        let mut manager = EventManager::new();
        manager.listen("event1", |_| {});
        manager.listen("event2", |_| {});

        assert!(manager.has_listeners("event1"));
        assert!(manager.has_listeners("event2"));

        manager.forget_all();
        assert!(!manager.has_listeners("event1"));
        assert!(!manager.has_listeners("event2"));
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
