//! Real MySQL coverage of the public `rf` facade. Run scripts/test-mysql-orm.sh.
#![cfg(feature = "queue-database")]

use rf::{
    background::queue::{
        async_trait::async_trait,
        drivers::database::{get_migration_sql, get_reservation_migration_sql, DatabaseQueue},
        Job, JobMetadata, JobOutcome, Queue, QueueError,
    },
    data::sea_orm::{ConnectionTrait, Database, TransactionTrait},
    scope_trace_id, Jobs, DB,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const QUEUE: &str = "mysql-receipts";

#[derive(Serialize, Deserialize)]
struct Receipt(u64);

#[async_trait]
impl Job for Receipt {
    fn job_type(&self) -> &'static str {
        "receipt"
    }
    fn queue(&self) -> &str {
        QUEUE
    }
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

fn is_disposable_fixture(url: &str) -> bool {
    let Some((secret, port)) = url
        .strip_prefix("mysql://rf_test:")
        .and_then(|s| s.strip_suffix("/rustforge_test?ssl-mode=disabled"))
        .and_then(|s| s.split_once("@127.0.0.1:"))
    else {
        return false;
    };
    !secret.is_empty()
        && secret.bytes().all(|b| b.is_ascii_hexdigit())
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

#[test]
fn only_accepts_the_disposable_mysql_endpoint() {
    let password = "ab".repeat(24);
    let url =
        format!("mysql://rf_test:{password}@127.0.0.1:31245/rustforge_test?ssl-mode=disabled");
    assert!(is_disposable_fixture(&url));
    for invalid in [
        url.replace("127.0.0.1", "192.0.2.1"),
        url.replace("31245", "0"),
        url.replace("rustforge_test", "production"),
        url.replace("?ssl-mode=disabled", ""),
        format!("{url}&socket=/tmp/mysql.sock"),
    ] {
        assert!(!is_disposable_fixture(&invalid));
    }
}

#[tokio::test]
#[ignore = "uses scripts/test-mysql-orm.sh's isolated MySQL database"]
async fn mysql_transactional_jobs_required() {
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("Run scripts/test-mysql-orm.sh");
    assert!(
        is_disposable_fixture(&url),
        "Expected the disposable loopback MySQL instance"
    );
    let writer = Database::connect(&url).await.unwrap();
    let reader = Database::connect(&url).await.unwrap();
    for sql in [
        get_migration_sql("mysql"),
        get_reservation_migration_sql(),
        "CREATE TABLE receipts (id BIGINT PRIMARY KEY) ENGINE=InnoDB",
    ] {
        writer.execute_unprepared(sql).await.unwrap();
    }
    let worker = DatabaseQueue::new(reader.clone(), "mysql".into())
        .with_reservation_timeout(Duration::from_secs(30))
        .unwrap();
    DB::register_connection(QUEUE, &url).unwrap();
    let trace = "87d5e117-27a4-4629-91ad-5d25123c1916".parse().unwrap();
    DB::using(QUEUE, || async {
        let dispatch = || Jobs::dispatch_in_transaction(Receipt(27)).map_err(|e| e.to_string());
        assert!(dispatch().is_err());
        let cancelled = DB::transaction(|| async {
            DB::statement("INSERT INTO receipts VALUES (27)")?;
            dispatch()?;
            assert_eq!(worker.size(QUEUE).await.unwrap(), 0);
            Err::<(), _>("cancel".into())
        })
        .await;
        assert_eq!(cancelled.unwrap_err(), "cancel");
        assert_eq!(worker.size(QUEUE).await.unwrap(), 0);
        let id = scope_trace_id(
            Some(trace),
            DB::transaction(|| async {
                DB::statement("INSERT INTO receipts VALUES (27)")?;
                let cancelled = DB::savepoint(|| async {
                    dispatch()?;
                    Err::<(), _>("discard".into())
                })
                .await;
                assert_eq!(cancelled.unwrap_err(), "discard");
                let id = DB::savepoint(|| async { dispatch() }).await?;
                assert_eq!(worker.size(QUEUE).await.unwrap(), 0);
                Ok(id)
            }),
        )
        .await?;
        assert_eq!(worker.size(QUEUE).await.unwrap(), 1);
        let claim = worker.reserve_job(QUEUE).await.unwrap().unwrap();
        assert_eq!(claim.metadata().id, id);
        assert_eq!(claim.metadata().trace_id, Some(trace));
        assert_eq!(claim.metadata().job_type, "receipt");
        assert!(worker.reserve_job(QUEUE).await.unwrap().is_none());
        worker
            .finish_job(claim, JobOutcome::Completed)
            .await
            .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection(QUEUE).unwrap();

    for commit in [false, true] {
        let tx = writer.begin().await.unwrap();
        let job = JobMetadata::new_delayed(&Receipt(27), Duration::from_secs(3600)).unwrap();
        let id = DatabaseQueue::push_in(&tx, job).await.unwrap();
        assert_eq!(worker.size(QUEUE).await.unwrap(), 0);
        if commit {
            tx.commit().await.unwrap();
            assert_eq!(worker.size(QUEUE).await.unwrap(), 1);
            assert!(worker.reserve_job(QUEUE).await.unwrap().is_none());
            writer
                .execute_unprepared("UPDATE jobs SET available_at = CURRENT_TIMESTAMP WHERE queue = 'mysql-receipts'")
                .await
                .unwrap();
            let claim = worker.reserve_job(QUEUE).await.unwrap().unwrap();
            assert_eq!(claim.metadata().id, id);
            worker
                .finish_job(claim, JobOutcome::Completed)
                .await
                .unwrap();
        } else {
            tx.rollback().await.unwrap();
        }
        assert_eq!(worker.size(QUEUE).await.unwrap(), 0);
    }
    reader.close().await.unwrap();
    writer.close().await.unwrap();
}
