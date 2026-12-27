#![cfg(feature = "sqlite")]

use futures::FutureExt;
use rf_orm::DB;
use std::thread;

#[tokio::test]
async fn pooled_sqlite_rolls_back_before_reusing_a_connection() {
    // The default in-memory pool has one connection, so the next checkout
    // will exercise the connection returned by each failure path below.
    DB::statement(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE parents (id INTEGER PRIMARY KEY);
         CREATE TABLE children (
             parent_id INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED
         );",
    )
    .unwrap();

    DB::begin_transaction().unwrap();
    DB::statement("INSERT INTO children VALUES (1)").unwrap();
    let error = DB::commit().unwrap_err();
    assert!(error.contains("FOREIGN KEY constraint failed"), "{error}");
    assert!(DB::select("SELECT * FROM children", &[])
        .unwrap()
        .is_empty());

    let abandoned = thread::spawn(|| {
        DB::begin_transaction().unwrap();
        DB::statement("INSERT INTO parents VALUES (2)").unwrap();
        panic!("transaction owner panicked");
    })
    .join()
    .unwrap_err();
    assert_eq!(
        abandoned.downcast_ref::<&str>(),
        Some(&"transaction owner panicked")
    );
    assert!(DB::select("SELECT * FROM parents", &[]).unwrap().is_empty());

    assert!(
        DB::statement("BEGIN; INSERT INTO parents VALUES (3); INSERT INTO missing VALUES (3)")
            .is_err()
    );
    assert!(DB::select("SELECT * FROM parents", &[]).unwrap().is_empty());

    let error = DB::transaction(|| async {
        DB::statement("INSERT INTO parents VALUES (3)")?;
        DB::transaction(|| async { Ok(()) }).await
    })
    .await
    .unwrap_err();
    assert!(error.contains("already active"));
    assert!(DB::select("SELECT * FROM parents", &[]).unwrap().is_empty());

    // A caught panic must not leave this same OS thread inside the transaction.
    let panic = std::panic::AssertUnwindSafe(DB::transaction::<(), _>(|| async {
        DB::statement("INSERT INTO parents VALUES (3)")?;
        panic!("cancel this write")
    }))
    .catch_unwind()
    .await;
    assert!(panic.is_err());
    assert!(DB::select("SELECT * FROM parents", &[]).unwrap().is_empty());

    let id =
        DB::transaction(|| async { DB::insert("INSERT INTO parents VALUES (?)", &[4.into()]) })
            .await
            .unwrap();
    assert_eq!(id, 4);
    assert_eq!(
        DB::select("SELECT id FROM parents", &[]).unwrap(),
        vec![serde_json::json!({ "id": 4 })],
    );

    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("reserved.db");
    thread::spawn(move || {
        let target = target.to_str().unwrap();
        DB::connection(target).unwrap();
        DB::statement("CREATE TABLE reservations (id INTEGER PRIMARY KEY)").unwrap();
        let mut observer = rf_orm::DBManager::new();
        observer.try_set_connection(target.into()).unwrap();
        observer.statement("PRAGMA busy_timeout=0").unwrap();
        DB::write_transaction(|| {
            assert!(observer
                .statement("INSERT INTO reservations VALUES (1)")
                .is_err());
            DB::statement("INSERT INTO reservations VALUES (2)")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            observer.select("SELECT id FROM reservations", &[]).unwrap(),
            vec![serde_json::json!({"id":2})]
        );
        DB::connection(":memory:").unwrap();
        drop(observer);
        drop(directory);
    })
    .join()
    .unwrap();
}
