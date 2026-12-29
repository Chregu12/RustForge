use async_trait::async_trait;
use rf_queue::{
    Job, JobMetadata, JobReservation, MemoryQueue, Queue, QueueError, QueueResult, Worker,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::timeout;

#[derive(Serialize, Deserialize)]
struct Receipt(u32);

#[async_trait]
impl Job for Receipt {
    async fn handle(&self) -> QueueResult<()> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "receipt"
    }
}

#[tokio::test(start_paused = true)]
async fn worker_limits_apply_to_the_first_attempt_and_each_retry() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let id = Receipt(4).dispatch(&queue).await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let started = calls.clone();
    let worker = Worker::new(queue.clone())
        .attempt_limit(2)
        .timeout_limit(1)
        .handle::<Receipt>(move |_| {
            started.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        });
    let start = tokio::time::Instant::now();
    assert!(worker.work_once().await.unwrap());
    assert!(queue.failed().await.unwrap().is_empty());
    assert_eq!(queue.size("default").await.unwrap(), 1);
    assert!(worker.work_once().await.unwrap());
    assert!(!worker.work_once().await.unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    let failures = queue.failed().await.unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].id, id);
    assert_eq!(failures[0].attempts, 2);
    assert_eq!(
        failures[0].last_error.as_deref(),
        Some("Job timeout after 1s")
    );
}

#[test]
fn unrepresentable_delay_is_rejected_and_attempts_never_wrap() {
    let delay = Duration::from_secs(10_000_000_000_000);
    assert!(JobMetadata::new_delayed(&Receipt(1), delay).is_err());
    let mut job = JobMetadata::new(&Receipt(2)).unwrap();
    job.attempts = u32::MAX;
    job.mark_attempt();
    assert_eq!(job.attempts, u32::MAX);
    assert!(!job.can_retry());
}

#[tokio::test(start_paused = true)]
async fn shutdown_drains_claimed_jobs_and_leaves_the_next_one_ready() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    for id in 0..3 {
        Receipt(id).dispatch(&queue).await.unwrap();
    }
    let release = Arc::new(Notify::new());
    let (started, mut reports) = mpsc::unbounded_channel();
    let (shutdown, signal) = oneshot::channel();
    let (closing, drain) = oneshot::channel();
    let notify = release.clone();
    let worker = Worker::new(queue.clone())
        .concurrency(2)
        .handle::<Receipt>(move |job| {
            let notify = notify.clone();
            started.send(job.0).unwrap();
            Box::pin(async move {
                notify.notified().await;
                Ok(())
            })
        });
    let pool = tokio::spawn(worker.start_until(async move {
        signal.await.unwrap();
        closing.send(()).unwrap();
    }));
    let mut received = [reports.recv().await.unwrap(), reports.recv().await.unwrap()];
    received.sort();
    assert_eq!(received, [0, 1]);
    shutdown.send(()).unwrap();
    drain.await.unwrap();
    assert!(!pool.is_finished());
    release.notify_waiters();
    timeout(Duration::from_secs(1), pool)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(reports.recv().await.is_none());
    assert_eq!(queue.size("default").await.unwrap(), 1);
    let remaining = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(remaining.deserialize::<Receipt>().unwrap().0, 2);
    assert!(queue.failed().await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_wakes_sleeping_workers_and_cancellation_does_not_detach_them() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let pool = || {
        Worker::new(queue.clone())
            .concurrency(2)
            .poll_interval(Duration::from_secs(3600))
    };
    let (stop, rx) = oneshot::channel();
    let workers = tokio::spawn(pool().start_until(async { rx.await.unwrap() }));
    tokio::task::yield_now().await;
    stop.send(()).unwrap();
    timeout(Duration::from_secs(1), workers)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(Arc::strong_count(&queue), 1);

    let workers = tokio::spawn(pool().start());
    tokio::task::yield_now().await;
    workers.abort();
    assert!(workers.await.unwrap_err().is_cancelled());
    tokio::task::yield_now().await;
    assert_eq!(Arc::strong_count(&queue), 1);
}

// Wrap a real queue so a test can hold the acknowledgement open after the
// handler returned. The actual job remains reserved until the gate opens.
struct GatedAcknowledgement {
    memory: MemoryQueue,
    acknowledging: mpsc::UnboundedSender<String>,
    release: Notify,
    fail_ack: bool,
}

#[async_trait]
impl Queue for GatedAcknowledgement {
    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        self.memory.reserve_job(queue).await
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        self.memory.reserve(queue).await
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        self.acknowledging.send(job_id.into()).unwrap();
        self.release.notified().await;
        if self.fail_ack {
            Err(QueueError::ConnectionError("ack unavailable".into()))
        } else {
            self.memory.complete(job_id).await
        }
    }

    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        self.memory.push(metadata).await
    }

    async fn fail(&self, _: &str, _: &str) -> QueueResult<()> {
        unreachable!()
    }

    async fn retry(&self, _: JobMetadata) -> QueueResult<()> {
        unreachable!()
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        self.memory.size(queue).await
    }

    async fn clear(&self, _: &str) -> QueueResult<()> {
        unreachable!()
    }
}

async fn stop_during_ack(fail_ack: bool) {
    let (acknowledging, mut started_ack) = mpsc::unbounded_channel();
    let queue = Arc::new(GatedAcknowledgement {
        memory: MemoryQueue::new(),
        acknowledging,
        release: Notify::new(),
        fail_ack,
    });
    let first = queue
        .push(JobMetadata::new(&Receipt(1)).unwrap())
        .await
        .unwrap();
    let mut next = JobMetadata::new(&Receipt(2)).unwrap();
    next.queue = "next-queue".into();
    let next = queue.push(next).await.unwrap();
    let worker = Worker::new(queue.clone())
        .queues(vec!["default".into(), "next-queue".into()])
        .register::<Receipt>();
    let (stop, signal) = oneshot::channel();
    let (closing, drain) = oneshot::channel();
    let pool = tokio::spawn(worker.start_until(async {
        signal.await.unwrap();
        closing.send(()).unwrap();
    }));

    assert_eq!(
        timeout(Duration::from_secs(1), started_ack.recv())
            .await
            .unwrap()
            .unwrap(),
        first
    );
    assert_eq!(queue.memory.reserved_size("default").await.unwrap(), 1);
    stop.send(()).unwrap();
    timeout(Duration::from_secs(1), drain)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !pool.is_finished(),
        "worker returned before the ack finished"
    );
    assert_eq!(queue.memory.pending_size("next-queue").await.unwrap(), 1);
    queue.release.notify_one();

    let result = timeout(Duration::from_secs(1), pool)
        .await
        .unwrap()
        .unwrap();
    if fail_ack {
        assert!(
            matches!(result, Err(QueueError::ConnectionError(message)) if message == "ack unavailable")
        );
    } else {
        result.unwrap();
    }
    assert_eq!(
        queue.memory.reserved_size("default").await.unwrap(),
        usize::from(fail_ack)
    );
    assert!(
        started_ack.try_recv().is_err(),
        "no second job was acknowledged"
    );
    assert_eq!(queue.reserve("next-queue").await.unwrap().unwrap().id, next);
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_ack_and_does_not_reserve_from_the_next_queue() {
    stop_during_ack(false).await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_reports_an_ack_error_without_retrying_it_or_polling_another_queue() {
    stop_during_ack(true).await;
}

#[tokio::test]
async fn invalid_worker_configuration_fails_before_polling() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    for worker in [
        Worker::new(queue.clone()).concurrency(0),
        Worker::new(queue).queues(Vec::new()),
    ] {
        assert!(matches!(
            worker.start().await,
            Err(QueueError::ConfigError(_))
        ));
    }
}

// Simulate a transport error after the handler has succeeded. A successful
// handler alone does not establish that a durable backend recorded the result.
#[derive(Default)]
struct UnavailableReceipt {
    reservations: AtomicUsize,
}

#[async_trait]
impl Queue for UnavailableReceipt {
    async fn reserve(&self, _: &str) -> QueueResult<Option<JobMetadata>> {
        // Leave the first consumer sleeping. The second one gets a job.
        match self.reservations.fetch_add(1, Ordering::SeqCst) {
            1 => JobMetadata::new(&Receipt(1)).map(Some),
            _ => Ok(None),
        }
    }

    async fn complete(&self, _: &str) -> QueueResult<()> {
        Err(QueueError::ConnectionError("receipt unavailable".into()))
    }

    async fn push(&self, _: JobMetadata) -> QueueResult<String> {
        unreachable!()
    }

    async fn fail(&self, _: &str, _: &str) -> QueueResult<()> {
        unreachable!()
    }

    async fn retry(&self, _: JobMetadata) -> QueueResult<()> {
        unreachable!()
    }

    async fn size(&self, _: &str) -> QueueResult<usize> {
        unreachable!()
    }

    async fn clear(&self, _: &str) -> QueueResult<()> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn failed_acknowledgement_reaches_the_caller_and_stops_idle_siblings() {
    let single = Worker::new(Arc::new(UnavailableReceipt::default())).register::<Receipt>();
    assert!(!single.work_once().await.unwrap());
    assert!(matches!(
        single.work_once().await,
        Err(QueueError::ConnectionError(_))
    ));

    let queue = Arc::new(UnavailableReceipt::default());
    let worker = Worker::new(queue.clone())
        .register::<Receipt>()
        .concurrency(2)
        .poll_interval(Duration::from_secs(3600));
    let result = timeout(Duration::from_secs(1), worker.start())
        .await
        .unwrap();
    assert!(matches!(result, Err(QueueError::ConnectionError(_))));
    assert_eq!(queue.reservations.load(Ordering::SeqCst), 2);
    assert_eq!(Arc::strong_count(&queue), 1);
}
