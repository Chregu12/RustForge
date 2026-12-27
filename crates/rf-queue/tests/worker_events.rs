use rf_queue::{
    async_trait::async_trait, Job, JobException, JobMetadata, MemoryQueue, Queue, QueueError,
    QueueErrorKind, QueueResult, WorkOutcome, Worker, WorkerEvent, WorkerEventKind,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
enum Action {
    Succeed,
    Error,
    Panic,
    Wait,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    action: Action,
    private_data: String,
}

#[async_trait]
impl Job for Receipt {
    async fn handle(&self) -> QueueResult<()> {
        match self.action {
            Action::Succeed => Ok(()),
            Action::Error => Err(QueueError::JobFailed(self.private_data.clone())),
            Action::Panic => panic!("{}", self.private_data),
            Action::Wait => std::future::pending().await,
        }
    }

    fn job_type(&self) -> &'static str {
        "receipt"
    }

    fn queue(&self) -> &str {
        "receipts"
    }

    fn max_retries(&self) -> u32 {
        2
    }
}

fn receipt(action: Action) -> Receipt {
    Receipt {
        action,
        private_data: "private-data-marker".into(),
    }
}

fn worker(queue: Arc<dyn Queue>) -> Worker {
    Worker::new(queue)
        .queues(vec!["receipts".into()])
        .register::<Receipt>()
}

type Events = Arc<Mutex<Vec<WorkerEvent>>>;

fn observe(worker: Worker) -> (Worker, Events) {
    let events = Events::default();
    let collected = events.clone();
    let worker = worker.on_event(move |event| {
        assert_eq!(rf_core::current_trace_id(), event.job.trace_id);
        collected.lock().unwrap().push(event.clone());
    });
    (worker, events)
}

#[tokio::test]
async fn successful_attempt_reports_concrete_metadata_and_an_acknowledged_outcome() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let (worker, events) = observe(worker(queue.clone()));
    assert_eq!(worker.work_once_outcome().await.unwrap(), None);
    assert!(events.lock().unwrap().is_empty());

    let trace_id = Uuid::new_v4();
    let job = receipt(Action::Succeed);
    let id = rf_core::scope_trace_id(Some(trace_id), job.dispatch(&queue))
        .await
        .unwrap();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Completed)
    );

    let events = events.lock().unwrap();
    assert_eq!(events.len(), 3);
    for event in events.iter() {
        assert_eq!(event.job, events[0].job);
        assert_eq!(event.job.job_id, id);
        assert_eq!(event.job.job_type, "receipt");
        assert_eq!(event.job.queue, "receipts");
        assert_eq!(event.job.trace_id, Some(trace_id));
        assert_eq!(event.job.attempt, 1);
    }
    assert_eq!(events[0].kind, WorkerEventKind::JobProcessing);
    let WorkerEventKind::JobProcessed { duration } = events[1].kind else {
        panic!("expected acknowledged completion");
    };
    assert_eq!(
        events[2].kind,
        WorkerEventKind::JobAttempted {
            duration: Some(duration),
            exception: None,
            disposition: WorkOutcome::Completed,
            acknowledgement: Ok(()),
        }
    );
}

#[tokio::test]
async fn retries_and_terminal_failures_have_distinct_attempts_without_raw_errors() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let id = receipt(Action::Error).dispatch(&queue).await.unwrap();
    let (worker, events) = observe(worker(queue.clone()));
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );
    assert!(queue.failed().await.unwrap().is_empty());
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    assert_eq!(queue.failed().await.unwrap()[0].id, id);
    assert_eq!(worker.work_once_outcome().await.unwrap(), None);

    let events = events.lock().unwrap();
    let failure = JobException::Error(QueueErrorKind::Job);
    assert_eq!(events.len(), 7);
    assert!(events.iter().all(|event| event.job.job_id == id));
    assert!(events[..3]
        .iter()
        .all(|event| event.job == events[0].job && event.job.attempt == 1));
    assert!(events[3..]
        .iter()
        .all(|event| event.job == events[3].job && event.job.attempt == 2));
    assert_ne!(events[0].job.execution_id, events[3].job.execution_id);
    assert_eq!(events[0].kind, WorkerEventKind::JobProcessing);
    assert_eq!(
        events[1].kind,
        WorkerEventKind::JobExceptionOccurred { exception: failure }
    );
    assert!(matches!(events[2].kind, WorkerEventKind::JobAttempted {
        duration: Some(_), exception: Some(exception), disposition: WorkOutcome::Retried,
        acknowledgement: Ok(()),
    } if exception == failure));
    assert_eq!(events[3].kind, WorkerEventKind::JobProcessing);
    assert_eq!(
        events[4].kind,
        WorkerEventKind::JobFailed { exception: failure }
    );
    assert_eq!(
        events[5].kind,
        WorkerEventKind::JobExceptionOccurred { exception: failure }
    );
    assert!(matches!(events[6].kind, WorkerEventKind::JobAttempted {
        duration: Some(_), exception: Some(exception), disposition: WorkOutcome::Failed,
        acknowledgement: Ok(()),
    } if exception == failure));
    assert!(!format!("{events:?}").contains("private-data-marker"));
}

#[tokio::test(start_paused = true)]
async fn panics_and_timeouts_have_distinct_exception_categories() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let (worker, events) = observe(worker(queue.clone()).attempt_limit(1).timeout_limit(1));
    for (action, exception) in [
        (Action::Panic, JobException::Panic),
        (Action::Wait, JobException::Error(QueueErrorKind::Timeout)),
    ] {
        receipt(action).dispatch(&queue).await.unwrap();
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Failed)
        );
        let mut events = events.lock().unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].kind, WorkerEventKind::JobProcessing);
        assert_eq!(events[1].kind, WorkerEventKind::JobFailed { exception });
        assert_eq!(
            events[2].kind,
            WorkerEventKind::JobExceptionOccurred { exception }
        );
        assert!(matches!(events[3].kind, WorkerEventKind::JobAttempted {
            duration: Some(_), exception: Some(failure), disposition: WorkOutcome::Failed,
            acknowledgement: Ok(()),
        } if failure == exception));
        assert!(!format!("{events:?}").contains("private-data-marker"));
        events.clear();
    }
}

#[tokio::test]
async fn rejected_reservations_report_no_handler_duration() {
    for (register, prev_attempts, exception) in [
        (false, 0, JobException::MissingHandler),
        (true, 1, JobException::AttemptLimitExceeded),
    ] {
        let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
        let mut metadata = JobMetadata::new(&receipt(Action::Succeed)).unwrap();
        metadata.attempts = prev_attempts;
        queue.push(metadata).await.unwrap();
        let worker = Worker::new(queue)
            .queues(vec!["receipts".into()])
            .attempt_limit(1);
        let worker = if register {
            worker.register::<Receipt>()
        } else {
            worker
        };
        let (worker, events) = observe(worker);
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Failed)
        );
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].job.attempt, prev_attempts + 1);
        assert_eq!(events[0].kind, WorkerEventKind::JobFailed { exception });
        assert_eq!(
            events[1].kind,
            WorkerEventKind::JobExceptionOccurred { exception }
        );
        assert_eq!(
            events[2].kind,
            WorkerEventKind::JobAttempted {
                duration: None,
                exception: Some(exception),
                disposition: WorkOutcome::Failed,
                acknowledgement: Ok(()),
            }
        );
    }
}

#[tokio::test]
async fn listener_panics_do_not_interrupt_jobs_or_later_events() {
    struct PanicOnDrop;

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("listener panic payload panicked during cleanup");
        }
    }

    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let events = Events::default();
    let recorded = events.clone();
    let worker = worker(queue.clone()).on_event(move |event| {
        recorded.lock().unwrap().push(event.clone());
        if event.kind == WorkerEventKind::JobProcessing {
            std::panic::panic_any(PanicOnDrop);
        }
        panic!("listener panic");
    });

    for _ in 0..2 {
        receipt(Action::Succeed).dispatch(&queue).await.unwrap();
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Completed)
        );
    }
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 6);
    assert!(matches!(
        events[2].kind,
        WorkerEventKind::JobAttempted {
            acknowledgement: Ok(()),
            ..
        }
    ));
    assert!(matches!(
        events[5].kind,
        WorkerEventKind::JobAttempted {
            acknowledgement: Ok(()),
            ..
        }
    ));
    assert_ne!(events[0].job.execution_id, events[3].job.execution_id);
}

#[cfg(feature = "database")]
mod sqlite {
    use super::*;
    use rf_queue::drivers::database::{
        get_migration_sql, get_reservation_migration_sql, DatabaseQueue,
    };
    use sea_orm::{ConnectionTrait, Database, DatabaseConnection};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    async fn queue() -> (DatabaseConnection, Arc<dyn Queue>) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(get_migration_sql("sqlite"))
            .await
            .unwrap();
        db.execute_unprepared(get_reservation_migration_sql())
            .await
            .unwrap();
        let queue = DatabaseQueue::new(db.clone(), "private-connection-label".into())
            .with_reservation_timeout(Duration::from_secs(30))
            .unwrap();
        (db, Arc::new(queue))
    }

    #[tokio::test]
    async fn sqlite_worker_events_follow_durable_acknowledgements() {
        let (_, queue) = queue().await;
        let id = receipt(Action::Succeed).dispatch(&queue).await.unwrap();
        let (worker, events) = observe(worker(queue.clone()));
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Completed)
        );
        assert_eq!(queue.reserved_size("receipts").await.unwrap(), 0);
        assert_eq!(queue.size("receipts").await.unwrap(), 0);
        let events = events.lock().unwrap();
        assert_eq!(events[0].job.job_id, id);
        assert!(matches!(
            events[1].kind,
            WorkerEventKind::JobProcessed { .. }
        ));
        assert!(matches!(
            events[2].kind,
            WorkerEventKind::JobAttempted {
                disposition: WorkOutcome::Completed,
                acknowledgement: Ok(()),
                ..
            }
        ));
        assert!(!format!("{events:?}").contains("private-connection-label"));
    }

    #[tokio::test]
    async fn sqlite_rejected_retry_keeps_the_original_exception_and_reservation() {
        let (db, queue) = queue().await;
        let id = receipt(Action::Error).dispatch(&queue).await.unwrap();
        db.execute_unprepared(
            "CREATE TRIGGER reject_release BEFORE UPDATE OF reservation_token ON jobs
             WHEN OLD.reservation_token IS NOT NULL AND NEW.reservation_token IS NULL
             BEGIN SELECT RAISE(ABORT, 'private-sqlite-error'); END",
        )
        .await
        .unwrap();
        let (worker, events) = observe(worker(queue.clone()));
        assert_eq!(
            worker.work_once_outcome().await.unwrap_err().kind(),
            QueueErrorKind::Backend
        );
        assert_eq!(queue.pending_size("receipts").await.unwrap(), 0);
        assert_eq!(queue.reserved_size("receipts").await.unwrap(), 1);
        assert!(queue.failed().await.unwrap().is_empty());

        let events = events.lock().unwrap();
        let failure = JobException::Error(QueueErrorKind::Job);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].job.job_id, id);
        assert_eq!(events[0].kind, WorkerEventKind::JobProcessing);
        assert_eq!(
            events[1].kind,
            WorkerEventKind::JobExceptionOccurred { exception: failure }
        );
        assert!(matches!(events[2].kind, WorkerEventKind::JobAttempted {
            duration: Some(_), exception: Some(exception), disposition: WorkOutcome::Retried,
            acknowledgement: Err(QueueErrorKind::Backend),
        } if exception == failure));
        assert!(!format!("{events:?}").contains("private-sqlite-error"));
        assert!(!format!("{events:?}").contains("private-data-marker"));
    }

    #[tokio::test]
    async fn sqlite_rejected_ack_reports_backend_category_without_false_completion_or_retry() {
        let (db, queue) = queue().await;
        let id = receipt(Action::Succeed).dispatch(&queue).await.unwrap();
        db.execute_unprepared(
            "CREATE TRIGGER reject_receipt BEFORE DELETE ON jobs
             BEGIN SELECT RAISE(ABORT, 'private-sqlite-error'); END",
        )
        .await
        .unwrap();
        let called = Arc::new(AtomicUsize::new(0));
        let observed = called.clone();
        let (worker, events) = observe(worker(queue.clone()).handle::<Receipt>(move |job| {
            observed.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { job.handle().await })
        }));
        assert_eq!(
            worker.work_once_outcome().await.unwrap_err().kind(),
            QueueErrorKind::Backend
        );
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert_eq!(queue.pending_size("receipts").await.unwrap(), 0);
        assert_eq!(queue.reserved_size("receipts").await.unwrap(), 1);

        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].job.job_id, id);
        assert_eq!(events[0].kind, WorkerEventKind::JobProcessing);
        assert!(matches!(
            events[1].kind,
            WorkerEventKind::JobAttempted {
                duration: Some(_),
                exception: None,
                disposition: WorkOutcome::Completed,
                acknowledgement: Err(QueueErrorKind::Backend),
            }
        ));
        assert!(!format!("{events:?}").contains("private-sqlite-error"));
    }
}
