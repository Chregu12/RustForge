use rf::prelude::*;
use rf_queue::{JobHandler, JobMetadata, QueueError};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

static DELIVERED: AtomicUsize = AtomicUsize::new(0);

#[derive(serde::Serialize, serde::Deserialize, QueueJob)]
#[serde(crate = "serde")]
struct Notify(usize);

#[rf_queue::async_trait::async_trait]
impl JobHandler for Notify {
    async fn handle(&self) -> Result<(), QueueError> {
        DELIVERED.fetch_add(self.0, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "sqlite"),
    ignore = "requires RF_PG_QUEUE_TEST_URL for a disposable PostgreSQL database"
)]
async fn transactional_queue_survives_restart_and_fences_expired_workers() {
    let work = tempfile::tempdir().unwrap();
    let database = std::env::var("RF_PG_QUEUE_TEST_URL").unwrap_or_else(|_| {
        work.path()
            .join("queue.sqlite")
            .to_string_lossy()
            .into_owned()
    });
    DB::connection(&database).unwrap();
    // A dedicated DB is mandatory. Never consume jobs from an existing table.
    DB::transaction(|| async {
        let catalog = if DB::driver_name() == "pgsql" {
            "SELECT table_name FROM information_schema.tables WHERE table_schema = current_schema() AND table_name='rf_queue_jobs'"
        } else {
            "SELECT name FROM sqlite_master WHERE name='rf_queue_jobs'"
        };
        assert!(DB::select(catalog,&[])?.is_empty(), "use a disposable database");
        DB::statement("CREATE TABLE test_registrations (id BIGINT PRIMARY KEY)")?;
        TransactionalQueue::migrate()
    }).await.unwrap();
    let queue = TransactionalQueue;
    let rollback = DB::transaction(|| async {
        DB::statement("INSERT INTO test_registrations VALUES (1)")?;
        TransactionalQueue::enqueue(Notify(2))?;
        assert!(queue
            .push(JobMetadata::new(&Notify(999)).unwrap())
            .await
            .is_err());
        Err::<(), _>("cancel".to_owned())
    })
    .await;
    assert_eq!(rollback.unwrap_err(), "cancel");
    assert_eq!(queue.size("default").await.unwrap(), 0);
    assert!(DB::select("SELECT * FROM test_registrations", &[])
        .unwrap()
        .is_empty());
    DB::transaction(|| async {
        DB::statement("INSERT INTO test_registrations VALUES (1)")?;
        TransactionalQueue::enqueue(Notify(3))
    })
    .await
    .unwrap();

    // Reopening the same target installs a fresh pool and drops the old one.
    DB::connection(&database).unwrap();
    TransactionalQueue::migrate().unwrap();
    Jobs::set_queue(Arc::new(queue));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..8 {
        workers.spawn(async {
            Worker::new(Jobs::queue())
                .register::<Notify>()
                .work_once()
                .await
                .unwrap()
        });
    }
    let mut processed = 0;
    while let Some(result) = workers.join_next().await {
        processed += usize::from(result.unwrap());
    }
    assert_eq!(processed, 1);
    assert_eq!(DELIVERED.load(Ordering::SeqCst), 3);

    Jobs::dispatch_later(Notify(100), Duration::from_secs(3600))
        .await
        .unwrap();
    let id = Jobs::dispatch(Notify(4)).await.unwrap();
    let old = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(old.attempts, 1);
    assert!(old.id.starts_with(&id));
    queue.clear("default").await.unwrap();
    assert_eq!(queue.size("default").await.unwrap(), 1);
    assert!(queue.reserve("default").await.unwrap().is_none());
    let expire = || {
        DB::update(
            "UPDATE rf_queue_jobs SET available_at=0 WHERE id=?",
            &[id.clone().into()],
        )
        .unwrap();
    };
    expire();
    let mut next = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(next.attempts, 2);
    assert_ne!(old.id, next.id);
    assert!(queue.complete(&old.id).await.is_err());
    assert!(queue.fail(&old.id, "stale").await.is_err());
    assert!(queue.retry(old).await.is_err());
    next.mark_error("try later".to_string());
    queue.retry(next).await.unwrap();
    assert!(queue.reserve("default").await.unwrap().is_none());
    expire();
    let last = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(last.attempts, 3);
    assert_eq!(last.last_error.as_deref(), Some("try later"));
    Jobs::dispatch(Notify(1)).await.unwrap();
    expire();
    assert!(Worker::new(Jobs::queue())
        .register::<Notify>()
        .work_once()
        .await
        .unwrap());
    assert_eq!(DELIVERED.load(Ordering::SeqCst), 4);
    assert_eq!(queue.size("default").await.unwrap(), 0);
    let failed = queue.failed().await.unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].id, id);
    assert_eq!(failed[0].attempts, 3);
    assert_eq!(failed[0].last_error.as_deref(), Some("Reservation expired"));
    assert!(TransactionalQueue::retry_failed(&id).unwrap());
    assert!(!TransactionalQueue::retry_failed(&id).unwrap());
    assert!(queue.failed().await.unwrap().is_empty());
    assert!(Worker::new(Jobs::queue())
        .register::<Notify>()
        .work_once()
        .await
        .unwrap());
    assert_eq!(DELIVERED.load(Ordering::SeqCst), 8);
    let missing = Jobs::dispatch(Notify(5)).await.unwrap();
    Worker::new(Jobs::queue()).work_once().await.unwrap();
    let failed = queue.failed().await.unwrap();
    assert!(
        failed
            .iter()
            .any(|job| job.id == missing
                && job.last_error.as_deref() == Some("No handler registered"))
    );
}
