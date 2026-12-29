use async_trait::async_trait;
use rf_queue::{Job, Jobs, MemoryQueue, Queue, QueueError, Worker};
use serde::{Deserialize, Serialize};
use std::{
    any::type_name,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

#[derive(Deserialize, Serialize)]
struct Routed(String);

#[derive(Deserialize, Serialize)]
struct Other;

#[async_trait]
impl Job for Routed {
    async fn handle(&self) -> Result<(), QueueError> {
        HANDLED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn job_type(&self) -> &'static str {
        "shared-job-label"
    }
    fn priority(&self) -> i32 {
        17
    }
    fn backoff(&self) -> Vec<u64> {
        vec![2, 5]
    }
}

#[async_trait]
impl Job for Other {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
    fn job_type(&self) -> &'static str {
        "shared-job-label"
    }
    fn routing_groups(&self) -> &'static [&'static str] {
        &["priority-work"]
    }
}

static HANDLED: AtomicUsize = AtomicUsize::new(0);

#[tokio::test]
async fn facade_records_real_routing_metadata_and_leaves_every_backend_empty() {
    let original = Arc::new(MemoryQueue::new());
    let forward = Arc::new(MemoryQueue::new());
    let explicit = Arc::new(MemoryQueue::new());
    Jobs::register_connection("fake-original", original.clone()).unwrap();
    Jobs::register_connection("fake-forward", forward.clone()).unwrap();
    Jobs::register_connection("fake-explicit", explicit.clone()).unwrap();
    Jobs::route_to::<Routed>("billing", "fake-original").unwrap();
    Jobs::forward("billing", Some("reports"), Some("fake-forward")).unwrap();
    Jobs::route_group("priority-work", Some("group"), Some("fake-original")).unwrap();
    let trace_id = uuid::Uuid::new_v4();
    let delay = Duration::from_millis(3210);
    let fake = Jobs::fake();
    let first_id = fake
        .scope(rf_core::scope_trace_id(Some(trace_id), async {
            let id = Routed("synthetic private value".into())
                .dispatch_now()
                .unwrap();
            Jobs::dispatch(Routed("sync".into())).unwrap();
            Jobs::dispatch_later(Routed("later".into()), delay).unwrap();
            Jobs::dispatch_on(Routed("explicit".into()), "fake-explicit", "billing").unwrap();
            Jobs::dispatch_later_on(
                Routed("explicit later".into()),
                delay,
                "fake-explicit",
                "billing",
            )
            .unwrap();
            Jobs::enqueue(Routed("async".into()), Some("billing"), delay)
                .await
                .unwrap();
            Jobs::dispatch(Other).unwrap();
            assert!(Jobs::dispatch_on(Other, "no-such-driver", "billing").is_err());
            assert!(Jobs::dispatch_on(Other, "fake-explicit", " ").is_err());
            id
        }))
        .await;

    fake.assert_pushed::<Other>();
    fake.assert_pushed_on::<Other>("fake-original", "group");
    fake.assert_pushed_count::<Routed>(6);
    fake.assert_pushed_where::<Routed>(|record| {
        record.metadata().id == first_id
            && record
                .job::<Routed>()
                .is_ok_and(|job| job.0 == "synthetic private value")
    });
    let records = fake.pushed::<Routed>();
    let routes: Vec<_> = records
        .iter()
        .map(|job| (job.connection(), job.metadata().queue.as_str(), job.delay()))
        .collect();
    assert_eq!(
        routes,
        [
            ("fake-forward", "reports", None),
            ("fake-forward", "reports", None),
            ("fake-forward", "reports", Some(delay)),
            ("fake-explicit", "reports", None),
            ("fake-explicit", "reports", Some(delay)),
            ("fake-forward", "reports", Some(delay)),
        ]
    );
    for record in &records {
        let metadata = record.metadata();
        assert_eq!(metadata.trace_id, Some(trace_id));
        assert_eq!(metadata.handler_key, type_name::<Routed>());
        assert_eq!(metadata.job_type, "shared-job-label");
        assert_eq!(metadata.priority, 17);
        assert_eq!(metadata.backoff_secs, [2, 5]);
        assert_eq!(
            metadata
                .execute_at
                .map(|at| std::time::Duration::try_from(at - metadata.created_at).unwrap()),
            record.delay()
        );
    }
    assert_eq!(fake.pushed::<Other>()[0].connection(), "fake-original");
    assert_eq!(fake.pushed::<Other>()[0].metadata().queue, "group");
    assert!(
        records[0].job::<Other>().is_err(),
        "shared labels must not match"
    );
    for queue in [&original, &forward, &explicit] {
        for name in ["billing", "reports", "group"] {
            assert_eq!(queue.size(name).await.unwrap(), 0);
        }
    }

    // The real worker sees no fake push. After the scope, the same facade
    // reaches the configured driver and executes one real handler.
    let worker = Worker::new(Jobs::connection("fake-forward").unwrap())
        .queues(vec!["reports".into()])
        .register::<Routed>();
    assert!(!worker.work_once().await.unwrap());
    Jobs::dispatch(Routed("real".into())).unwrap();
    assert!(worker.work_once().await.unwrap());
    assert_eq!(HANDLED.load(Ordering::SeqCst), 1);
    fake.assert_pushed_count::<Routed>(6);

    let failure =
        std::panic::catch_unwind(|| fake.assert_pushed_where::<Routed>(|_| false)).unwrap_err();
    let message = failure.downcast_ref::<String>().unwrap();
    assert!(!message.contains("synthetic private value"));
    assert!(!format!("{records:?}").contains("synthetic private value"));
}

#[test]
fn sync_scopes_restore_the_outer_recorder_after_unwinding() {
    let outer = Jobs::fake();
    let inner = Jobs::fake();
    outer.scope_sync(|| {
        Jobs::dispatch(Other).unwrap();
        let unwound = std::panic::catch_unwind(|| {
            inner.scope_sync(|| {
                Jobs::dispatch(Other).unwrap();
                panic!("synthetic panic");
            });
        });
        assert!(unwound.is_err());
        Jobs::dispatch(Other).unwrap();
    });
    outer.assert_pushed_count::<Other>(2);
    inner.assert_pushed_count::<Other>(1);
}

#[tokio::test]
async fn fake_scopes_are_isolated_and_restore_the_caller() {
    let queue = Arc::new(MemoryQueue::new());
    Jobs::register_connection("fake-isolation", queue.clone()).unwrap();
    let left = Jobs::fake();
    let right = Jobs::fake();
    let nested = Jobs::fake();
    fn named() -> String {
        Jobs::dispatch_on(Other, "fake-isolation", "scope-only").unwrap()
    }
    let ((), ()) = tokio::join!(
        left.scope(async {
            named();
            tokio::task::yield_now().await;
            nested.scope_sync(|| {
                named();
            });
            {
                use std::future::{poll_fn, Future};
                use std::task::Poll;

                let scope = nested.scope(async {
                    named();
                    std::future::pending::<()>().await;
                });
                tokio::pin!(scope);
                poll_fn(|cx| {
                    assert!(scope.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            named();
        }),
        right.scope(async {
            named();
            tokio::task::yield_now().await;
            tokio::spawn(async {
                named();
            })
            .await
            .unwrap();
            let cloned = right.clone();
            tokio::spawn(async move {
                cloned
                    .scope(async {
                        named();
                    })
                    .await
            })
            .await
            .unwrap();
        }),
    );
    left.assert_pushed_count::<Other>(2);
    right.assert_pushed_count::<Other>(2);
    nested.assert_pushed_count::<Other>(2);
    assert_eq!(
        queue.size("scope-only").await.unwrap(),
        1,
        "only the unscoped spawned dispatch was real"
    );
}
