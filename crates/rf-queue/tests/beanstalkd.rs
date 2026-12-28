#![cfg(feature = "beanstalkd")]

use rf_queue::{BeanstalkdQueue, Job, JobMetadata, JobOutcome, JobReservation, Queue, QueueError};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::timeout};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
struct Work;

#[async_trait::async_trait]
impl Job for Work {
    fn job_type(&self) -> &'static str {
        "beanstalk-fixture"
    }

    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

fn fixture(tube: &str) -> BeanstalkdQueue {
    let socket: std::net::SocketAddr = std::env::var("RF_BEANSTALKD_TEST_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(socket.ip().is_loopback());
    let queue = if let Some(ca) = std::env::var_os("RF_BEANSTALKD_TEST_CA") {
        let roots = rf_tls::roots_from_pem(&std::fs::read(ca).unwrap()).unwrap();
        BeanstalkdQueue::tls(socket, &socket.ip().to_string(), tube, roots).unwrap()
    } else {
        BeanstalkdQueue::loopback(socket, tube).unwrap()
    };
    queue.with_poll_seconds(1).unwrap()
}

async fn wait_for_reservation(
    queue: &BeanstalkdQueue,
    deadline: Duration,
) -> Option<JobReservation> {
    timeout(deadline, async {
        loop {
            if let Some(receipt) = queue.reserve_job("default").await.unwrap() {
                return receipt;
            }
        }
    })
    .await
    .ok()
}

#[tokio::test]
#[ignore = "requires RF_BEANSTALKD_TEST_ADDR on a disposable loopback server"]
async fn beanstalkd_delays_releases_and_delivers_to_the_dead_letter_tube() {
    let tube = format!("fixture-{}", Uuid::new_v4().simple());
    let dead = format!("{tube}-failed");
    let queue = fixture(&tube).with_dead_letter_tube(&dead).unwrap();
    let worker = fixture(&tube).with_dead_letter_tube(&dead).unwrap();
    let dlq = fixture(&dead);

    let metadata = JobMetadata::new_delayed(&Work, Duration::from_secs(2)).unwrap();
    queue.push(metadata.clone()).await.unwrap();
    assert_eq!(queue.delayed_size("default").await.unwrap(), 1);
    assert!(worker.reserve_job("default").await.unwrap().is_none());
    let first = worker.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(first.metadata().id, metadata.id);
    assert_eq!(first.attempt_number(), 1);
    assert_eq!(queue.reserved_size("default").await.unwrap(), 1);
    let stale = first.clone();
    worker
        .release_job(first, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(worker
        .finish_job(stale, JobOutcome::Completed)
        .await
        .is_err());
    assert_eq!(queue.delayed_size("default").await.unwrap(), 1);
    let next = worker.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(next.attempt_number(), 2);
    worker
        .finish_job(next, JobOutcome::Failed("fixture terminal".into()))
        .await
        .unwrap();
    let failure = dlq.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(
        failure.metadata().last_error.as_deref(),
        Some("fixture terminal")
    );
    assert_eq!(failure.metadata().id, metadata.id);
    dlq.finish_job(failure, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(queue.size("default").await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires RF_BEANSTALKD_TEST_ADDR on a disposable loopback server"]
async fn beanstalkd_recovers_after_worker_abort_and_fences_expired_receipts() {
    let tube = format!("fixture-{}", Uuid::new_v4().simple());
    let queue = Arc::new(fixture(&tube));
    let mut metadata = JobMetadata::new(&Work).unwrap();
    metadata.timeout_secs = 0;
    metadata.max_retries = 8;
    queue.push(metadata.clone()).await.unwrap();

    let (started, received) = oneshot::channel();
    let waiting = {
        let queue = queue.clone();
        tokio::spawn(async move {
            let receipt = queue.reserve_job("default").await.unwrap().unwrap();
            started.send(receipt.attempt_number()).unwrap();
            std::future::pending::<()>().await;
            drop(receipt);
        })
    };
    assert_eq!(received.await.unwrap(), 1);
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());

    let worker = fixture(&tube);
    // Closing the aborted worker's connection releases the job before its TTR.
    let second = wait_for_reservation(&worker, Duration::from_secs(3))
        .await
        .expect("job should become available when the cancelled connection closes");
    assert_eq!(second.attempt_number(), 2);
    assert_eq!(second.metadata().id, metadata.id);

    // Keep the second connection alive and poll until Beanstalkd expires its TTR.
    let third = wait_for_reservation(&queue, Duration::from_secs(12))
        .await
        .expect("job should become available after the second reservation expires");
    assert_eq!(third.attempt_number(), 3);
    assert_eq!(third.metadata().id, metadata.id);
    assert!(matches!(
        worker.finish_job(second, JobOutcome::Completed).await,
        Err(QueueError::JobNotFound(_))
    ));
    queue
        .finish_job(third, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(queue.size("default").await.unwrap(), 0);
}

#[test]
fn refuses_remote_plaintext_and_invalid_tube_names() {
    assert!(BeanstalkdQueue::loopback("192.0.2.1:11300".parse().unwrap(), "default").is_err());
    assert!(BeanstalkdQueue::loopback("127.0.0.1:11300".parse().unwrap(), "bad\r\ntube").is_err());
}

#[tokio::test]
#[ignore = "requires a loopback TLS edge with an explicitly selected key exchange"]
async fn beanstalkd_tls_peer_compatibility() {
    let accepted = std::env::var("RF_BEANSTALKD_TEST_ACCEPTED").as_deref() != Ok("false");
    let queue = fixture("fixture-transport-policy");
    assert_eq!(queue.pending_size("default").await.is_ok(), accepted);
}

#[tokio::test]
#[ignore = "requires a disposable real Beanstalkd fixture"]
async fn beanstalkd_worker_uses_retry_budget_and_dead_letters_a_terminal_timeout() {
    use rf_queue::{WorkOutcome, Worker};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tube = format!("fixture-{}", Uuid::new_v4().simple());
    let dead = format!("{tube}-failed");
    let queue = Arc::new(fixture(&tube).with_dead_letter_tube(&dead).unwrap());
    let mut metadata = JobMetadata::new(&Work).unwrap();
    metadata.max_retries = 1;
    queue.push(metadata).await.unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let worker = Worker::new(queue.clone()).handle::<Work>({
        let calls = calls.clone();
        move |_| {
            let turn = calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if turn == 0 {
                    Err(QueueError::JobFailed("fixture retry".into()))
                } else {
                    Ok(())
                }
            })
        }
    });
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Completed)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let mut metadata = JobMetadata::new(&Work).unwrap();
    metadata.timeout_secs = 1;
    metadata.fail_on_timeout = true;
    queue.push(metadata.clone()).await.unwrap();
    let worker = Worker::new(queue.clone()).handle::<Work>(|_| Box::pin(std::future::pending()));
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    let dlq = fixture(&dead);
    let failure = dlq.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(failure.metadata().id, metadata.id);
    assert!(failure
        .metadata()
        .last_error
        .as_ref()
        .unwrap()
        .to_ascii_lowercase()
        .contains("timeout"));
    dlq.finish_job(failure, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(queue.size("default").await.unwrap(), 0);
}
