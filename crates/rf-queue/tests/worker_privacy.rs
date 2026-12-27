//! Run in a dedicated process so concurrent test subscribers cannot change
//! the callsite filter while the job reports its outcome.
use async_trait::async_trait;
use rf_queue::{Job, MemoryQueue, Queue, QueueError, QueueResult, Worker};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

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

#[tokio::test]
async fn log_messages_exclude_handler_details_but_keep_failure_category() {
    use std::io::{self, Write};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let id = Receipt(20).dispatch(&queue).await.unwrap();
    let worker = Worker::new(queue.clone())
        .attempt_limit(1)
        .handle::<Receipt>(|_| {
            Box::pin(async { Err(QueueError::JobFailed("private-job-marker".into())) })
        });
    assert!(worker.work_once().await.unwrap());
    let output = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        output.contains("error_kind") && output.contains(&id),
        "{output}"
    );
    assert!(!output.contains("private-job-marker"));
    let failures = queue.failed().await.unwrap();
    assert!(failures[0]
        .last_error
        .as_ref()
        .unwrap()
        .contains("private-job-marker"));
}
