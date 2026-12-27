#![cfg(feature = "after-commit")]

use async_trait::async_trait;
use rf_orm::DB;
use rf_queue::{CommitDispatch, CommitDispatchError, Job, Jobs, MemoryQueue, Queue, QueueError};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Mutex;

// Each case sets routes on the process-wide queue registry.
static ROUTES: Mutex<()> = Mutex::const_new(());

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Invoice(u32);

#[async_trait]
impl Job for Invoice {
    fn job_type(&self) -> &'static str {
        "invoice"
    }

    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

fn route(driver: Arc<dyn Queue>) {
    Jobs::register_connection("invoices", driver).unwrap();
    Jobs::route_to::<Invoice>("billing", "invoices").unwrap();
}

fn schedule(id: u32) -> Result<CommitDispatch, String> {
    Jobs::dispatch_after_commit(Invoice(id)).map_err(|e| e.to_string())
}

#[tokio::test]
async fn dispatch_captures_route_payload_and_trace_before_outer_commit() {
    let _routes = ROUTES.lock().await;
    let original = Arc::new(MemoryQueue::new());
    let replacement = Arc::new(MemoryQueue::new());
    route(original.clone());
    let trace = uuid::Uuid::new_v4();
    let receipt = DB::transaction(|| async {
        let receipt = DB::savepoint(|| async {
            let mut invoice = Invoice(42);
            let receipt = rf_core::scope_trace_id(Some(trace), async {
                invoice.dispatch_after_commit().unwrap()
            })
            .await;
            invoice.0 = 43;
            assert_eq!(invoice.0, 43);
            Ok(receipt)
        })
        .await?;
        assert_eq!(original.size("billing").await.unwrap(), 0);
        route(replacement.clone());
        Ok(receipt)
    })
    .await
    .unwrap();
    let expected = receipt.id().to_owned();
    assert_eq!(receipt.into_result().unwrap(), expected);
    let job = original.reserve("billing").await.unwrap().unwrap();
    assert_eq!(job.id, expected);
    assert_eq!(job.trace_id, Some(trace));
    assert_eq!(
        serde_json::from_slice::<Invoice>(&job.data).unwrap(),
        Invoice(42)
    );
    assert_eq!(replacement.size("billing").await.unwrap(), 0);
    schedule(8).unwrap().into_result().unwrap();
    assert_eq!(replacement.size("billing").await.unwrap(), 1);
}

#[tokio::test]
async fn rolled_back_and_cancelled_jobs_never_reach_a_worker() {
    let _routes = ROUTES.lock().await;
    let driver = Arc::new(MemoryQueue::new());
    route(driver.clone());
    let mut outer = None;
    let mut inner = None;
    DB::transaction(|| async {
        let aborted = DB::savepoint(|| async {
            inner = Some(DB::savepoint(|| async { schedule(11) }).await?);
            Err::<(), _>("cancel".to_owned())
        })
        .await;
        assert!(aborted.is_err());
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(
        inner.unwrap().into_result(),
        Err(CommitDispatchError::Discarded)
    ));
    let failed = DB::transaction(|| async {
        outer = Some(schedule(12)?);
        assert!(matches!(
            schedule(13)?.into_result(),
            Err(CommitDispatchError::Pending)
        ));
        Err::<(), _>("rollback".to_owned())
    })
    .await;
    assert!(failed.is_err());
    assert!(matches!(
        outer.unwrap().into_result(),
        Err(CommitDispatchError::Discarded)
    ));

    let (started, receipt) = tokio::sync::oneshot::channel();
    let running = tokio::spawn(DB::transaction(|| async move {
        started.send(schedule(14)?).unwrap();
        std::future::pending::<Result<(), String>>().await
    }));
    let cancelled = receipt.await.unwrap();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    assert!(matches!(
        cancelled.into_result(),
        Err(CommitDispatchError::Discarded)
    ));
    assert_eq!(driver.size("billing").await.unwrap(), 0);
}

#[cfg(feature = "database")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn driver_failure_is_separate_from_the_committed_write() {
    use rf_queue::drivers::database::{get_migration_sql, DatabaseQueue};
    use sea_orm::{ConnectionTrait, Database};

    let _routes = ROUTES.lock().await;
    let store = Database::connect("sqlite::memory:").await.unwrap();
    let driver = Arc::new(DatabaseQueue::new(store.clone(), "local".into()));
    route(driver.clone());
    DB::register_connection("invoices", ":memory:").unwrap();
    DB::using("invoices", || async {
        DB::statement("CREATE TABLE invoices (id INTEGER PRIMARY KEY)")?;
        let failed = DB::transaction(|| async {
            DB::statement("INSERT INTO invoices VALUES (27)")?;
            schedule(27)
        })
        .await?;
        // There is no jobs table yet. The business write has committed.
        assert!(matches!(
            failed.into_result(),
            Err(CommitDispatchError::Failed(QueueError::Backend(_)))
        ));
        assert_eq!(DB::table("invoices").count().await?, 1);

        store
            .execute_unprepared(get_migration_sql("sqlite"))
            .await
            .unwrap();
        let pushed = DB::transaction(|| async {
            let receipt = schedule(27)?;
            assert_eq!(driver.size("billing").await.unwrap(), 0);
            Ok(receipt)
        })
        .await?;
        let queue_id = pushed.into_result().unwrap();
        let job = driver.reserve("billing").await.unwrap().unwrap();
        assert_eq!(queue_id, job.id);
        assert_eq!(
            serde_json::from_slice::<Invoice>(&job.data).unwrap(),
            Invoice(27)
        );
        assert_eq!(DB::table("invoices").count().await?, 1);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("invoices").unwrap();
}

#[tokio::test]
#[ignore = "requires RF_QUEUE_TEST_POSTGRES_URL"]
async fn postgres_aborted_transaction_cannot_publish_a_job() {
    let _routes = ROUTES.lock().await;
    let url = std::env::var("RF_QUEUE_TEST_POSTGRES_URL").unwrap();
    assert!(url.starts_with("postgres://") || url.starts_with("postgresql://"));
    let driver = Arc::new(MemoryQueue::new());
    route(driver.clone());
    DB::register_connection("receipt", &url).unwrap();
    DB::using("receipt", || async {
        let mut receipt = None;
        let failed = DB::transaction(|| async {
            receipt = Some(schedule(30)?);
            // Deliberately swallow a statement error in the application.
            assert!(DB::select("SELECT 1 / 0", &[]).is_err());
            Ok(())
        })
        .await;
        assert!(failed.is_err());
        assert!(matches!(
            receipt.unwrap().into_result(),
            Err(CommitDispatchError::Discarded)
        ));
        assert_eq!(driver.size("billing").await.unwrap(), 0);
        DB::transaction(|| async { schedule(31) })
            .await?
            .into_result()
            .unwrap();
        assert_eq!(driver.size("billing").await.unwrap(), 1);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("receipt").unwrap();
}

#[tokio::test]
async fn after_commit_fake_follows_registration_scope_even_when_commit_happens_later() {
    let _routes = ROUTES.lock().await;
    let driver = Arc::new(MemoryQueue::new());
    route(driver.clone());

    let scheduled = Jobs::fake();
    let other = Jobs::fake();
    let outer = DB::transaction(|| async {
        let receipt = scheduled.scope(async { schedule(41) }).await?;
        scheduled.assert_nothing_pushed();
        other
            .scope(async {
                other.assert_nothing_pushed();
            })
            .await;
        Ok(receipt)
    })
    .await
    .unwrap();
    let id = outer.id().to_owned();
    assert_eq!(outer.into_result().unwrap(), id);
    scheduled.assert_pushed_where::<Invoice>(|record| {
        record.connection() == "invoices"
            && record.metadata().queue == "billing"
            && record.metadata().id == id
            && record.job::<Invoice>().is_ok_and(|job| job == Invoice(41))
    });
    other.assert_nothing_pushed();

    let mut rollback = None;
    let rolled_back = DB::transaction(|| async {
        rollback = Some(scheduled.scope(async { schedule(42) }).await?);
        Err::<(), _>("rollback".into())
    })
    .await;
    assert_eq!(rolled_back.unwrap_err(), "rollback");
    assert!(matches!(
        rollback.unwrap().into_result(),
        Err(CommitDispatchError::Discarded)
    ));
    scheduled.assert_pushed_count::<Invoice>(1);
    assert_eq!(driver.size("billing").await.unwrap(), 0);

    // Committing under a different fake still records to the recorder that
    // was active when the transaction registered the callback.
    other
        .scope(DB::transaction(|| async {
            DB::savepoint(|| async { scheduled.scope_sync(|| schedule(43)) }).await
        }))
        .await
        .unwrap()
        .into_result()
        .unwrap();
    scheduled.assert_pushed_count::<Invoice>(2);
    other.assert_nothing_pushed();

    // Outside a transaction the same callback path records immediately.
    let immediate = scheduled.scope_sync(|| schedule(44)).unwrap();
    let id = immediate.id().to_owned();
    assert_eq!(immediate.into_result().unwrap(), id);
    scheduled.assert_pushed_count::<Invoice>(3);
    assert_eq!(driver.size("billing").await.unwrap(), 0);
}

#[cfg(feature = "database")]
#[tokio::test]
async fn jobs_fake_does_not_intercept_transactional_inserts_or_rollback() {
    use rf_queue::drivers::database::get_migration_sql;

    let connection = format!("jobs-fake-tx-{}", uuid::Uuid::new_v4());
    DB::register_connection(&connection, ":memory:").unwrap();
    let fake = Jobs::fake();
    DB::using(&connection, || async {
        DB::statement("CREATE TABLE invoices (id INTEGER PRIMARY KEY)")?;
        DB::statement(get_migration_sql("sqlite"))?;

        fake.scope(async {
            assert!(Jobs::dispatch_in_transaction(Invoice(1)).is_err());
            let rollback = DB::transaction(|| async {
                DB::statement("INSERT INTO invoices VALUES (1)")?;
                Jobs::dispatch_in_transaction(Invoice(1)).map_err(|e| e.to_string())?;
                assert_eq!(DB::table("jobs").count().await?, 1);
                Err::<(), _>("rollback".into())
            })
            .await;
            assert_eq!(rollback.unwrap_err(), "rollback");
            assert_eq!(DB::table("jobs").count().await?, 0);
            assert_eq!(DB::table("invoices").count().await?, 0);

            DB::transaction(|| async {
                DB::statement("INSERT INTO invoices VALUES (2)")?;
                Jobs::dispatch_in_transaction(Invoice(2)).map_err(|e| e.to_string())
            })
            .await?;
            assert_eq!(DB::table("jobs").count().await?, 1);
            assert_eq!(DB::table("invoices").count().await?, 1);
            Ok::<(), String>(())
        })
        .await
    })
    .await
    .unwrap();
    DB::unregister_connection(&connection).unwrap();
    fake.assert_nothing_pushed();
}
