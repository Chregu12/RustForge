use rf_orm::facade::db_manager::DBManager;
use rf_orm::DB;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
#[ignore = "requires RF_PG_TEST_URL"]
async fn pooled_postgres_releases_abandoned_transactions() {
    let url = std::env::var("RF_PG_TEST_URL").expect("set RF_PG_TEST_URL to a test database");
    DB::connection(&url).unwrap();

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let table = format!("rf_txn_{}_{nonce}", std::process::id());
    let select = format!("SELECT id FROM {table} ORDER BY id");
    let insert = format!("INSERT INTO {table} VALUES (?)");
    let mut observer = DBManager::new();
    observer.try_set_connection(url.clone()).unwrap();
    DB::statement(&format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY)")).unwrap();

    // A transaction pins the connection. Reuse identical query text across
    // both directions of a migration, regardless of the pool's scheduling.
    let all = format!("SELECT * FROM {table} WHERE id = ?");
    let add = format!("ALTER TABLE {table} ADD COLUMN likes INTEGER DEFAULT 0");
    let drop_column = format!("ALTER TABLE {table} DROP COLUMN likes");
    DB::transaction(|| async {
        DB::insert(&insert, &[42.into()])?;
        let original = DB::select(&all, &[42.into()])?;
        assert_eq!(original, vec![serde_json::json!({"id": 42})]);
        DB::statement(&add)?;
        assert_eq!(DB::select(&all, &[42.into()])?[0]["likes"], 0);
        DB::statement(&drop_column)?;
        assert_eq!(DB::select(&all, &[42.into()])?, original);
        DB::statement(&format!("DELETE FROM {table} WHERE id = 42"))?;
        Ok(())
    })
    .await
    .unwrap();
    observer.begin_transaction().unwrap();
    observer.select(&all, &[42.into()]).unwrap();
    observer.statement(&add).unwrap();
    observer.select(&all, &[42.into()]).unwrap();
    observer.rollback().unwrap();

    let error = DB::transaction::<(), _>(|| async {
        DB::insert(&insert, &[1.into()])?;
        Err("reject write".to_owned())
    })
    .await;
    assert_eq!(error, Err("reject write".to_owned()));
    assert!(observer.select(&select, &[]).unwrap().is_empty());

    DB::begin_transaction().unwrap();
    DB::insert(&insert, &[1.into()]).unwrap();
    assert_eq!(
        DB::select(&select, &[]).unwrap(),
        vec![serde_json::json!({ "id": 1 })]
    );
    assert!(observer.select(&select, &[]).unwrap().is_empty());
    DB::rollback().unwrap();
    assert!(observer.select(&select, &[]).unwrap().is_empty());

    let thread_insert = insert.clone();
    let panic = thread::spawn(move || {
        DB::begin_transaction().unwrap();
        DB::insert(&thread_insert, &[1.into()]).unwrap();
        panic!("transaction owner panicked");
    })
    .join()
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"transaction owner panicked")
    );

    {
        let mut manager = DBManager::new();
        manager.try_set_connection(url).unwrap();
        manager.begin_transaction().unwrap();
        manager.statement("SELECT 'semi;colon'; SELECT 2;").unwrap();
        manager.insert(&insert, &[2.into()]).unwrap();
    }
    assert!(observer.select(&select, &[]).unwrap().is_empty());

    DB::begin_transaction().unwrap();
    DB::statement("DO $$ BEGIN PERFORM 'a;b'; PERFORM 2; END; $$; SELECT 3;").unwrap();
    DB::statement("SET LOCAL lock_timeout = '5s'").unwrap();
    // Reusing the keys verifies that both abandoned sessions released their locks.
    DB::insert(&insert, &[1.into()]).unwrap();
    DB::insert(&insert, &[2.into()]).unwrap();
    DB::commit().unwrap();
    assert_eq!(
        observer.select(&select, &[]).unwrap(),
        vec![
            serde_json::json!({ "id": 1 }),
            serde_json::json!({ "id": 2 })
        ],
    );
    let row = DB::table(&table)
        .where_raw("id = ?", vec![2.into()])
        .first()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row["id"], 2);
    observer.statement(&format!("DROP TABLE {table}")).unwrap();
}
