#![cfg(feature = "sqlite")]

use rf_orm::DB;
use serde_json::json;
use std::future::{pending, poll_fn, Future};
use std::task::Poll;

fn setup(name: &str) {
    DB::register_connection(name, ":memory:").unwrap();
    DB::using_sync(name, || {
        DB::statement("CREATE TABLE events (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")?;
        Ok(())
    })
    .unwrap();
}

async fn insert(value: &str) -> Result<(), String> {
    DB::table("events").insert(json!({"name":value})).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_branch_rolls_back_and_protects_against_siblings() {
    setup("cancelled_unit");
    tokio::spawn(DB::using("cancelled_unit", || async {
        DB::transaction(|| async {
            insert("first").await?;
            let mut child = Box::pin(DB::savepoint(|| async {
                insert("discard").await?;
                assert_eq!(DB::table("events").count().await?, 2);
                pending::<Result<(), String>>().await
            }));
            poll_fn(|cx| {
                assert!(child.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            // This is the parent branch, still on the very same task.
            assert!(DB::table("events").get().await.is_err());
            assert!(DB::select_from_write_connection("SELECT 1", &[]).is_err());
            assert!(insert("from sibling").await.is_err());
            assert!(DB::update("UPDATE events SET name = 'changed'", &[]).is_err());
            assert!(DB::delete("DELETE FROM events", &[]).is_err());
            assert!(DB::statement("DELETE FROM events").is_err());
            assert!(DB::savepoint(|| async { Ok(()) }).await.is_err());
            drop(child);
            tokio::task::yield_now().await;
            assert_eq!(DB::table("events").count().await?, 1);
            insert("last").await
        })
        .await?;
        let rows = DB::table("events").order_by_asc("id").get().await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], "first");
        assert_eq!(rows[1]["name"], "last");
        Ok(())
    }))
    .await
    .unwrap()
    .unwrap();
    DB::unregister_connection("cancelled_unit").unwrap();
}

#[tokio::test]
async fn lost_savepoint_forces_outer_rollback() {
    setup("lost_unit");
    DB::using("lost_unit", || async {
        let result = DB::transaction(|| async {
            insert("outer").await?;
            let inner = DB::savepoint(|| async {
                insert("undo").await?;
                // Exercise the failed-cleanup path by explicitly releasing
                // the framework's own SQLite savepoint.
                DB::statement("RELEASE SAVEPOINT rf_sp_2")?;
                Ok(())
            })
            .await;
            assert!(inner.is_err());
            assert!(DB::select("SELECT 1", &[]).is_err());
            Ok(())
        })
        .await;
        assert!(result.is_err());
        assert_eq!(DB::table("events").count().await?, 0);
        DB::transaction(|| async { insert("recovered").await }).await?;
        assert_eq!(DB::table("events").count().await?, 1);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("lost_unit").unwrap();
}

#[tokio::test]
async fn unfinished_savepoint_cannot_escape_with_a_committed_parent() {
    setup("escaped_unit");
    DB::using("escaped_unit", || async {
        let mut child = Box::pin(DB::savepoint(|| async {
            insert("discard").await?;
            pending::<Result<(), String>>().await
        }));
        let result = DB::transaction(|| async {
            poll_fn(|cx| {
                assert!(child.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            Ok(())
        })
        .await;
        assert!(result.is_err());
        DB::transaction(|| async {
            // The old guard must never issue SQL against a newer transaction.
            DB::savepoint(|| async {
                insert("kept").await?;
                drop(child);
                Ok(())
            })
            .await
        })
        .await?;
        let rows = DB::table("events").get().await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "kept");
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("escaped_unit").unwrap();
}

#[tokio::test]
async fn panic_in_nested_work_rolls_back_and_releases_connection() {
    setup("panicking_unit");
    let result = tokio::spawn(DB::using("panicking_unit", || async {
        DB::transaction(|| async {
            insert("first").await?;
            DB::savepoint::<(), _>(|| async {
                insert("second").await?;
                panic!("intentional nested panic")
            })
            .await
        })
        .await
    }))
    .await;
    assert!(result.unwrap_err().is_panic());
    DB::using("panicking_unit", || async {
        assert_eq!(DB::table("events").count().await?, 0);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("panicking_unit").unwrap();
}
