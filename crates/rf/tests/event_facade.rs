use rf::Event;
use std::sync::{Arc, Mutex};

#[test]
fn facade_macros_and_compatibility_crate_share_one_listener_registry() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&log);
    Event::listen("sales.shipped", move |data| {
        captured.lock().unwrap().push(data["id"].as_u64().unwrap());
    });
    rf::dispatch!(sales.shipped, id = 41).unwrap();
    rf_event_facade::Event::dispatch("sales.shipped", serde_json::json!({"id": 42})).unwrap();
    rf::facades::Event::dispatch("sales.shipped", serde_json::json!({"id": 43})).unwrap();
    Event::forget("sales.shipped");
    assert_eq!(*log.lock().unwrap(), vec![41, 42, 43]);
    assert!(!rf_event_facade::Event::has_listeners("sales.shipped"));
}

#[derive(Debug, Eq, PartialEq)]
struct Invoice(u64);

#[test]
fn event_macro_and_typed_facade_accept_payloads_without_serialization() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&log);
    Event::listen_typed::<Invoice, _>(move |invoice| captured.lock().unwrap().push(invoice.0));
    assert_eq!(rf::event!(Invoice(10)), 1);
    assert_eq!(rf::dispatch!(Invoice(11)), 1);
    assert_eq!(rf_event_facade::event(Invoice(12)), 1);
    Event::forget_typed::<Invoice>();
    assert_eq!(rf_event_facade::typed::typed_listener_count::<Invoice>(), 0);
    assert_eq!(*log.lock().unwrap(), [10, 11, 12]);
}

#[test]
fn selective_event_fakes_nest_and_capture_delays_without_starting_delivery() {
    use std::time::Duration;

    struct Report(u32);
    let outer = Event::fake_only(["files.done", std::any::type_name::<Report>()]);
    let inner = Event::fake_except(["files.done", "files.live"]);
    let real = Arc::new(Mutex::new(Vec::new()));
    outer.scope_sync(|| {
        let observed = real.clone();
        Event::listen("files.live", move |data| {
            observed.lock().unwrap().push(data["id"].as_u64().unwrap());
        });
        let rejected = real.clone();
        Event::listen("files.done", move |_| rejected.lock().unwrap().push(998));
        let received = real.clone();
        Event::listen_typed::<Report, _>(move |_| received.lock().unwrap().push(999));
        rf::dispatch!("files.done", id = 1).unwrap();
        rf::dispatch!(delay: 60, Report(2));
        inner.scope_sync(|| {
            rf_event_facade::Event::dispatch("files.done", serde_json::json!({"id": 3})).unwrap();
            rf::dispatch!(files.live, id = 4).unwrap();
            rf::dispatch!("files.other", id = 5).unwrap();
            assert_eq!(rf::event!(Report(6)), 0);
        });
        rf::dispatch!(files.live, id = 7).unwrap();
        assert_eq!(Event::history().len(), 2);
    });
    assert_eq!(*real.lock().unwrap(), vec![4, 7]);
    assert!(!Event::has_listeners("files.live"));
    assert_eq!(Event::typed_listener_count::<Report>(), 0);
    outer.assert_dispatched_times("files.done", 2);
    outer.assert_not_dispatched("files.live");
    assert_eq!(outer.dispatched("files.done")[1]["id"], 3);
    outer.assert_typed_times::<Report>(1);
    let typed = outer.dispatched_typed::<Report>();
    assert_eq!(typed[0].0 .0, 2);
    assert_eq!(typed[0].1, Some(Duration::from_secs(60)));
    inner.assert_dispatched("files.other");
    inner.assert_not_dispatched("files.done");
    assert_eq!(inner.dispatched_typed::<Report>()[0].0 .0, 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn simultaneous_requests_and_aborted_tasks_restore_their_event_scopes() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let run = |id: usize| {
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            let fake = Event::fake();
            fake.scope(async {
                Event::listen("orders.private", |_| {});
                barrier.wait().await;
                assert_eq!(Event::listener_count("orders.private"), 1);
                tokio::task::yield_now().await;
                rf::dispatch!(orders.private, id = id).unwrap();
                assert_eq!(Event::history().len(), 1);
            })
            .await;
            assert!(!Event::has_listeners("orders.private"));
            fake
        })
    };
    let (a, b) = tokio::join!(run(101), run(202));
    assert_eq!(
        a.unwrap().dispatched("orders.private"),
        [serde_json::json!({"id": 101})]
    );
    assert_eq!(
        b.unwrap().dispatched("orders.private"),
        [serde_json::json!({"id": 202})]
    );

    let cancelled = Event::fake();
    let future = cancelled.scope(async {
        Event::listen("orders.cancelled", |_| {});
        std::future::pending::<()>().await;
    });
    tokio::select! {
        biased;
        _ = future => panic!("unexpected completion"),
        _ = tokio::task::yield_now() => {}
    }
    assert!(!Event::has_listeners("orders.cancelled"));
    Event::dispatch("orders.cancelled", ()).unwrap();
    cancelled.assert_nothing_dispatched();
}

#[test]
fn scoped_history_is_bounded_and_can_be_disabled_without_disabling_listeners() {
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fake = Event::fake_except(["orders.history"]);
    fake.scope_sync(|| {
        let seen = Arc::clone(&seen);
        Event::listen("orders.history", move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        Event::set_history_limit(2);
        for id in 0..5 {
            Event::dispatch("orders.history", id).unwrap();
        }
        assert_eq!(Event::history().len(), 2);
        assert_eq!(Event::history()[0].1, 3);
        Event::set_history_limit(1);
        assert_eq!(Event::history()[0].1, 4);
        Event::set_history_limit(0);
        Event::dispatch("orders.history", "private").unwrap();
        assert!(Event::history().is_empty());
    });
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 6);
    fake.assert_nothing_dispatched();
}
