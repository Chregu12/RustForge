//! Compatibility exports backed by the shared RustForge event registry.

pub use rf_events::{EventFacade as Event, EventFake};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(serde::Serialize)]
    struct TestEvent {
        message: String,
    }

    /// Serializes every test in this module. They all share the process-global
    /// `GLOBAL_EVENT` singleton: history tests race a concurrent
    /// `clear_history()` / `dispatch()`, and listener tests race a concurrent
    /// `forget_all()` (which wipes *all* listeners regardless of event name).
    /// Holding this guard for the whole test makes those operations exclusive.
    /// `into_inner` ignores poisoning so a failing test does not cascade.
    static EVENT_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_event_dispatch() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let event_name = format!(
            "test.dispatch.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        let event = TestEvent {
            message: "test".to_string(),
        };

        let result = Event::dispatch(&event_name, event);
        assert!(result.is_ok());

        let history = Event::history();
        assert!(history.iter().any(|(name, _)| name == &event_name));
    }

    #[test]
    fn test_event_listen() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let event_name = format!(
            "test.listen.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        Event::listen(&event_name, move |_| {
            counter_clone.fetch_add(1, Ordering::SeqCst);
        });

        assert!(Event::has_listeners(&event_name));
        assert_eq!(Event::listener_count(&event_name), 1);
    }

    #[test]
    fn test_event_dispatch_and_listen() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let event_name = format!(
            "test.both.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();

        Event::listen(&event_name, move |_| {
            counter_clone.fetch_add(1, Ordering::SeqCst);
        });

        let event = TestEvent {
            message: "test".to_string(),
        };

        Event::dispatch(&event_name, event).unwrap();

        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_event_forget() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let event_name = format!(
            "test.forget.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        Event::listen(&event_name, |_| {});
        assert!(Event::has_listeners(&event_name));

        Event::forget(&event_name);
        assert!(!Event::has_listeners(&event_name));
    }

    #[test]
    fn test_event_forget_all() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let event1 = format!("forget_all_test.event1.{}", suffix);
        let event2 = format!("forget_all_test.event2.{}", suffix);

        Event::listen(&event1, |_| {});
        Event::listen(&event2, |_| {});

        assert!(Event::has_listeners(&event1));
        assert!(Event::has_listeners(&event2));

        Event::forget_all();

        assert!(!Event::has_listeners(&event1));
        assert!(!Event::has_listeners(&event2));
    }

    #[test]
    fn test_event_listener_count() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let event_name = format!(
            "test.count.{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        Event::listen(&event_name, |_| {});
        Event::listen(&event_name, |_| {});

        assert_eq!(Event::listener_count(&event_name), 2);
    }

    #[test]
    fn test_event_history() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let old_count = Event::history().len();

        let event1 = TestEvent {
            message: "first".to_string(),
        };
        let event2 = TestEvent {
            message: "second".to_string(),
        };

        Event::dispatch("test.history.unique1", event1).unwrap();
        Event::dispatch("test.history.unique2", event2).unwrap();

        let history = Event::history();
        assert!(history.len() >= old_count + 2);
    }

    #[test]
    fn test_event_clear_history() {
        let _guard = EVENT_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        Event::clear_history();

        let event = TestEvent {
            message: "test".to_string(),
        };

        Event::dispatch("test.clear.unique", event).unwrap();
        let count_before = Event::history().len();
        assert!(count_before >= 1);

        Event::clear_history();
        assert_eq!(Event::history().len(), 0);
    }
}
