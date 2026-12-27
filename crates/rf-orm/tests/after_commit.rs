#![cfg(feature = "sqlite")]

//! Listener lifetimes across transaction completion, errors and cancellation.
use futures::FutureExt;
use rf_orm::DB;
use std::future::pending;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

#[test]
fn manual_callbacks_can_reenter_the_facade_and_failed_commits_do_not_leak() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let record = |label| {
        let calls = calls.clone();
        DB::after_commit(move || {
            assert_eq!(DB::transaction_level(), 0);
            calls.lock().unwrap().push(label);
        })
        .unwrap()
    };
    record("immediate");
    DB::begin_transaction().unwrap();
    record("rolled back");
    DB::rollback().unwrap();

    DB::statement("PRAGMA foreign_keys = ON").unwrap();
    DB::statement("CREATE TABLE parents (id INTEGER PRIMARY KEY)").unwrap();
    DB::statement(
        "CREATE TABLE children (parent_id INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    DB::begin_transaction().unwrap();
    record("failed commit");
    DB::statement("INSERT INTO children VALUES (33)").unwrap();
    assert!(DB::commit().is_err());

    DB::begin_transaction().unwrap();
    record("first");
    DB::after_commit(|| {
        DB::begin_transaction().unwrap();
        DB::statement("INSERT INTO parents VALUES (33)").unwrap();
        DB::commit().unwrap();
    })
    .unwrap();
    record("last");
    assert_eq!(*calls.lock().unwrap(), ["immediate"]);
    DB::commit().unwrap();
    assert_eq!(*calls.lock().unwrap(), ["immediate", "first", "last"]);
    assert_eq!(DB::select("SELECT * FROM parents", &[]).unwrap().len(), 1);
    assert!(DB::select("SELECT * FROM children", &[])
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn only_active_savepoint_owners_can_register_and_cancellation_discards_children() {
    DB::register_connection("hooks_owners", ":memory:").unwrap();
    DB::using("hooks_owners", || async {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let record = |label| {
            let calls = calls.clone();
            DB::after_commit(move || calls.lock().unwrap().push(label))
        };
        DB::transaction(|| async {
            record(1)?;
            DB::savepoint(|| async { record(2) }).await?;
            let mut child = Box::pin(DB::savepoint(|| async {
                record(3)?;
                pending::<Result<(), String>>().await
            }));
            assert!(futures::poll!(&mut child).is_pending());
            assert!(record(4).is_err());
            drop(child);
            record(5)?;
            assert!(calls.lock().unwrap().is_empty());
            Ok(())
        })
        .await?;
        assert_eq!(*calls.lock().unwrap(), [1, 2, 5]);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("hooks_owners").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborting_a_task_discards_callbacks_and_does_not_capture_unrelated_tasks() {
    DB::register_connection("hooks_abort", ":memory:").unwrap();
    let (ready, started) = oneshot::channel();
    let (tx, mut rx) = oneshot::channel();
    let pending_txn = tokio::spawn(DB::using("hooks_abort", || async move {
        DB::transaction(|| async move {
            DB::after_commit(move || tx.send(()).unwrap())?;
            ready.send(()).unwrap();
            pending::<Result<(), String>>().await
        })
        .await
    }));
    started.await.unwrap();
    let (done, mut observed) = oneshot::channel();
    DB::after_commit(move || done.send(()).unwrap()).unwrap();
    observed.try_recv().unwrap();
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    pending_txn.abort();
    assert!(pending_txn.await.unwrap_err().is_cancelled());
    assert!(rx.await.is_err());
    DB::unregister_connection("hooks_abort").unwrap();
}

#[tokio::test]
async fn a_listener_panic_is_propagated_after_other_listeners_and_cannot_undo_a_commit() {
    DB::register_connection("hooks_panic", ":memory:").unwrap();
    DB::using("hooks_panic", || async {
        let (done, mut rx) = oneshot::channel();
        let result = AssertUnwindSafe(DB::transaction(|| async move {
            DB::statement("CREATE TABLE notes (id INTEGER)")?;
            DB::statement("INSERT INTO notes VALUES (42)")?;
            DB::after_commit(|| panic!("listener panic"))?;
            DB::after_commit(move || done.send(DB::transaction_level()).unwrap())?;
            Ok(())
        }))
        .catch_unwind()
        .await;
        assert!(result.is_err());
        assert_eq!(rx.try_recv().unwrap(), 0);
        assert_eq!(DB::table("notes").count().await?, 1);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("hooks_panic").unwrap();
}
