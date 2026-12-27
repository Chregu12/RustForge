//! Compatibility exports backed by the shared RustForge event registry.

pub use rf_events::typed::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, RwLock};

    // Serializes tests: they share the process-global TYPED_BUS and use
    // forget/forget_all. Distinct event structs per test keep types isolated,
    // but forget_all would still race, so hold this guard.
    static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[derive(Clone)]
    struct Greeted {
        who: String,
    }

    #[test]
    fn single_listener_receives_payload() {
        let _g = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        forget::<Greeted>();

        let seen = Arc::new(RwLock::new(Vec::<String>::new()));
        let s = seen.clone();
        listen::<Greeted, _>(move |e| s.write().unwrap().push(e.who.clone()));

        let fired = event(Greeted {
            who: "alice".into(),
        });
        assert_eq!(fired, 1);
        assert_eq!(*seen.read().unwrap(), vec!["alice".to_string()]);
        forget::<Greeted>();
    }

    #[derive(Clone)]
    struct Pinged;

    #[test]
    fn multiple_listeners_all_fire() {
        let _g = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        forget::<Pinged>();

        let count = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let c = count.clone();
            listen::<Pinged, _>(move |_| {
                c.fetch_add(1, Ordering::SeqCst);
            });
        }
        assert_eq!(typed_listener_count::<Pinged>(), 3);

        let fired = event(Pinged);
        assert_eq!(fired, 3);
        assert_eq!(count.load(Ordering::SeqCst), 3);
        forget::<Pinged>();
    }

    struct Orphan;

    #[test]
    fn no_listeners_is_noop() {
        let _g = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        forget::<Orphan>();
        assert_eq!(typed_listener_count::<Orphan>(), 0);
        assert_eq!(event(Orphan), 0);
    }

    struct Delayed {
        n: u64,
    }

    #[test]
    fn event_later_dispatches_on_background_thread() {
        let _g = GUARD.lock().unwrap_or_else(|e| e.into_inner());
        forget::<Delayed>();

        let got = Arc::new(AtomicUsize::new(0));
        let g = got.clone();
        listen::<Delayed, _>(move |e| {
            g.store(e.n as usize, Ordering::SeqCst);
        });

        event_later(Delayed { n: 42 }, std::time::Duration::from_millis(20));

        // Poll for up to ~1s for the background thread to fire.
        let mut fired = false;
        for _ in 0..100 {
            if got.load(Ordering::SeqCst) == 42 {
                fired = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(fired, "event_later never dispatched");
        forget::<Delayed>();
    }
}
