use async_trait::async_trait;
use rf_queue::{Job, Jobs, MemoryQueue, Queue, QueueError, Worker};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

static HANDLED: Mutex<Vec<u8>> = Mutex::new(Vec::new());

#[derive(Serialize, Deserialize)]
struct Routed(u8);

#[derive(Serialize, Deserialize)]
struct Unrouted(u8);

#[derive(Serialize, Deserialize)]
struct Grouped {
    value: u8,
    queue: Option<String>,
}

#[async_trait]
impl Job for Routed {
    async fn handle(&self) -> Result<(), QueueError> {
        HANDLED.lock().unwrap().push(self.0);
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "shared-label"
    }
}

#[async_trait]
impl Job for Unrouted {
    async fn handle(&self) -> Result<(), QueueError> {
        HANDLED.lock().unwrap().push(self.0);
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "shared-label"
    }
}

#[async_trait]
impl Job for Grouped {
    async fn handle(&self) -> Result<(), QueueError> {
        HANDLED.lock().unwrap().push(self.value);
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "grouped"
    }

    fn routing_groups(&self) -> &'static [&'static str] {
        &["reports-group", "other-group"]
    }

    fn queue(&self) -> &str {
        self.queue.as_deref().unwrap_or("default")
    }
}

#[tokio::test]
async fn routes_and_overrides_reach_the_correct_worker() {
    let default: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let background: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::set_queue(default.clone());
    Jobs::register_connection("background", background.clone()).unwrap();

    assert!(Jobs::route_to::<Routed>("reports", "missing").is_err());
    assert!(Jobs::route::<Routed>(" ").is_err());
    Jobs::route_to::<Routed>("reports", "background").unwrap();

    Jobs::dispatch(Routed(1)).unwrap();
    Routed(2).dispatch_now().unwrap();
    Jobs::dispatch_later(Routed(3), Duration::ZERO).unwrap();
    Jobs::dispatch_later(Routed(99), Duration::from_secs(600)).unwrap();
    Jobs::dispatch(Unrouted(4)).unwrap();
    Jobs::dispatch_on(Routed(5), "default", "manual").unwrap();
    Jobs::dispatch_later_on(Routed(6), Duration::ZERO, "default", "manual").unwrap();
    assert!(Jobs::dispatch_on(Routed(7), "missing", "reports").is_err());
    assert!(Jobs::dispatch_on(Routed(8), "background", "").is_err());
    assert_eq!(default.size("reports").await.unwrap(), 0);

    let routed_worker = Worker::new(Jobs::connection("background").unwrap())
        .queues(vec!["reports".into()])
        .register::<Routed>();
    for _ in 0..3 {
        assert!(routed_worker.work_once().await.unwrap());
    }
    assert!(!routed_worker.work_once().await.unwrap());

    let default_worker = Worker::new(default.clone())
        .queues(vec!["default".into(), "manual".into()])
        .register::<Unrouted>()
        .register::<Routed>();
    for _ in 0..3 {
        assert!(default_worker.work_once().await.unwrap());
    }
    assert!(!default_worker.work_once().await.unwrap());

    Jobs::route::<Routed>("local").unwrap();
    Jobs::dispatch(Routed(9)).unwrap();
    let rerouted_worker = Worker::new(default.clone())
        .queues(vec!["local".into()])
        .register::<Routed>();
    assert!(rerouted_worker.work_once().await.unwrap());
    assert!(!rerouted_worker.work_once().await.unwrap());

    assert!(Jobs::route_group("", Some("grouped"), None).is_err());
    assert!(Jobs::forward("grouped", None, None).is_err());
    assert!(Jobs::forward("grouped", None, Some("missing")).is_err());
    Jobs::route_group("reports-group", Some("grouped"), None).unwrap();
    Jobs::route_group("other-group", Some("other"), None).unwrap();
    Jobs::forward("grouped", Some("actual"), Some("background")).unwrap();
    Jobs::forward("actual", Some("final"), Some("default")).unwrap();
    Grouped {
        value: 10,
        queue: None,
    }
    .dispatch_now()
    .unwrap();

    Jobs::dispatch_on(
        Grouped {
            value: 11,
            queue: None,
        },
        "default",
        "grouped",
    )
    .unwrap();
    Jobs::route_connection::<Grouped>("background").unwrap();
    Jobs::dispatch(Grouped {
        value: 12,
        queue: Some("standalone".into()),
    })
    .unwrap();
    Jobs::dispatch(Grouped {
        value: 13,
        queue: None,
    })
    .unwrap();

    assert_eq!(default.size("actual").await.unwrap(), 1);
    assert_eq!(background.size("actual").await.unwrap(), 1);
    assert_eq!(background.size("standalone").await.unwrap(), 1);
    assert_eq!(background.size("default").await.unwrap(), 1);
    assert_eq!(default.size("final").await.unwrap(), 0);
    assert_eq!(default.size("other").await.unwrap(), 0);

    let background_group_worker = Worker::new(background)
        .queues(vec!["actual".into(), "standalone".into(), "default".into()])
        .register::<Grouped>();
    for _ in 0..3 {
        assert!(background_group_worker.work_once().await.unwrap());
    }
    let explicit_worker = Worker::new(default)
        .queues(vec!["actual".into()])
        .register::<Grouped>();
    assert!(explicit_worker.work_once().await.unwrap());

    let mut handled = HANDLED.lock().unwrap().clone();
    handled.sort_unstable();
    assert_eq!(handled, [1, 2, 3, 4, 5, 6, 9, 10, 11, 12, 13]);
}
