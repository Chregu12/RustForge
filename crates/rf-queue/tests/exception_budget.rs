use rf_queue::{
    Job, JobException, JobHandler, JobMetadata, MemoryQueue, Queue, QueueError, WorkOutcome,
    Worker, WorkerEventKind,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Serialize, Deserialize, Job)]
#[job(
    tries = 12,
    max_exceptions = 2,
    backoff = 0,
    count_crashes_as_exceptions = true
)]
struct BudgetJob;

#[rf_queue::async_trait::async_trait]
impl JobHandler for BudgetJob {
    async fn handle(&self) -> Result<(), QueueError> {
        panic!("test replaces this job's registered handler")
    }
}

#[tokio::test]
async fn worker_releases_do_not_use_exception_budget() {
    let queue = Arc::new(MemoryQueue::new());
    queue
        .push(JobMetadata::new(&BudgetJob).unwrap())
        .await
        .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let worker = Worker::new(queue.clone())
        .on_event({
            let events = events.clone();
            move |event| events.lock().unwrap().push(event.kind)
        })
        .handle::<BudgetJob>({
            let attempts = attempts.clone();
            move |_| {
                let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    if attempt.is_multiple_of(2) {
                        Err(QueueError::Released(Duration::ZERO))
                    } else {
                        Err(QueueError::JobFailed("fixture".into()))
                    }
                })
            }
        });

    for outcome in [
        WorkOutcome::Retried,
        WorkOutcome::Retried,
        WorkOutcome::Retried,
        WorkOutcome::Failed,
    ] {
        assert_eq!(worker.work_once_outcome().await.unwrap(), Some(outcome));
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    assert_eq!(queue.failed().await.unwrap().len(), 1);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|kind| matches!(
                kind,
                WorkerEventKind::JobExceptionOccurred {
                    exception: JobException::Error(_)
                }
            ))
            .count(),
        2
    );
}

#[derive(Serialize, Deserialize, Job)]
#[job(
    tries = 1,
    delay = 4,
    retry_for = 60,
    backoff = 0,
    message_group = "billing"
)]
struct DeadlineJob;

#[rf_queue::async_trait::async_trait]
impl JobHandler for DeadlineJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Err(QueueError::JobFailed("fixture".into()))
    }
}

#[tokio::test]
async fn retry_deadline_is_preserved_across_attempts_and_explicit_delay_wins() {
    let delayed = JobMetadata::new(&DeadlineJob).unwrap();
    assert_eq!(
        delayed.execute_at.unwrap() - delayed.created_at,
        time::Duration::seconds(4)
    );
    assert_eq!(
        delayed.retry_until.unwrap() - delayed.created_at,
        time::Duration::seconds(60)
    );
    assert_eq!(delayed.message_group.as_deref(), Some("billing"));

    let mut now = JobMetadata::new_delayed(&DeadlineJob, Duration::ZERO).unwrap();
    assert_eq!(now.execute_at, Some(now.created_at));
    let queue = Arc::new(MemoryQueue::new());
    queue.push(now.clone()).await.unwrap();
    let worker = Worker::new(queue.clone()).register::<DeadlineJob>();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );

    now.id = uuid::Uuid::new_v4().to_string();
    now.queue = "expired".into();
    now.retry_until = Some(time::OffsetDateTime::now_utc() - time::Duration::seconds(1));
    queue.push(now).await.unwrap();
    let worker = worker
        .queues(vec!["expired".into()])
        .handle::<DeadlineJob>(|_| {
            panic!("expired jobs must fail before invoking their registered handler")
        });
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    assert_eq!(
        queue.failed().await.unwrap()[0].last_error.as_deref(),
        Some("job retry deadline expired")
    );
}

#[cfg(feature = "redis-backend")]
mod redis {
    use super::*;
    use rf_queue::{ExceptionStore, ExceptionTransition, RedisExceptionStore, RedisQueue};

    const CHILD: &str = "RF_QUEUE_EXCEPTION_TEST_CHILD";

    fn endpoint() -> String {
        let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("disposable Redis URL");
        assert!(url
            .strip_prefix("redis://127.0.0.1:")
            .is_some_and(|port| port.parse::<u16>().is_ok()));
        url
    }

    #[tokio::test]
    #[ignore = "only exercised by the disposable crash-recovery fixture"]
    async fn crashable_worker_child() {
        let Ok(prefix) = std::env::var(CHILD) else {
            return;
        };
        let endpoint = endpoint();
        let queue = Arc::new(
            RedisQueue::new(&endpoint, &prefix)
                .await
                .unwrap()
                .with_reservation_timeout(Duration::from_secs(1))
                .unwrap(),
        );
        let store = Arc::new(RedisExceptionStore::new(&endpoint, &prefix).unwrap());
        let ready = std::env::var_os("RF_QUEUE_EXCEPTION_TEST_READY").unwrap();
        let worker = Worker::new(queue)
            .with_exception_store(store)
            .handle::<BudgetJob>(move |_| {
                let ready = ready.clone();
                Box::pin(async move {
                    std::fs::write(&ready, b"running").unwrap();
                    std::future::pending().await
                })
            });
        worker.work_once_outcome().await.unwrap();
    }

    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL on loopback"]
    async fn redis_exception_count_survives_worker_process_kill_and_recovery() {
        let url = endpoint();
        let prefix = format!("exception-budget-{}", uuid::Uuid::new_v4());
        let ready = std::env::temp_dir().join(&prefix);
        let queue = Arc::new(
            RedisQueue::new(&url, &prefix)
                .await
                .unwrap()
                .with_reservation_timeout(Duration::from_secs(1))
                .unwrap(),
        );
        let mut metadata = JobMetadata::new(&BudgetJob).unwrap();
        metadata.timeout_secs = 1;
        let id = metadata.id.clone();
        queue.push(metadata).await.unwrap();
        let previous_worker_store = RedisExceptionStore::new(&url, &prefix).unwrap();
        let count = previous_worker_store
            .record(
                &id,
                1,
                ExceptionTransition::Begin {
                    count_crashes: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(count, 0);
        // An earlier caught exception occupies the first reservation and consumes
        // one of the two recoverable exception slots.
        assert_eq!(
            previous_worker_store
                .record(&id, 1, ExceptionTransition::Finish { exception: true })
                .await
                .unwrap(),
            1
        );
        let first = queue.reserve_job("default").await.unwrap().unwrap();
        queue
            .finish_job(first, rf_queue::JobOutcome::Retry("first error".into()))
            .await
            .unwrap();
        let mut child = Child(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", "redis::crashable_worker_child"])
                .env(CHILD, &prefix)
                .env("RF_QUEUE_EXCEPTION_TEST_READY", &ready)
                .spawn()
                .unwrap(),
        );
        tokio::time::timeout(Duration::from_secs(8), async {
            while !ready.is_file() {
                assert!(child.0.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        std::fs::remove_file(ready).unwrap();

        let store = Arc::new(RedisExceptionStore::new(&url, &prefix).unwrap());
        let worker = Worker::new(queue.clone())
            .with_exception_store(store)
            .handle::<BudgetJob>(|_| {
                panic!("the recovered job exhausted its exception budget before execution")
            });
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(outcome) = worker.work_once_outcome().await.unwrap() {
                    break outcome;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(outcome, WorkOutcome::Failed);
        let client = ::redis::Client::open(url).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let failed: Vec<u8> = ::redis::cmd("LINDEX")
            .arg(format!("{prefix}:failed:default"))
            .arg(0)
            .query_async(&mut conn)
            .await
            .unwrap();
        let failed = JobMetadata::from_bytes(&failed).unwrap();
        assert_eq!(
            failed.last_error.as_deref(),
            Some("job exception limit exceeded")
        );
    }
}
