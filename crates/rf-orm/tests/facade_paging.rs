use rf_orm::DB;
use serde_json::{json, Value};

// The facade's connection selection is shared by the tests in this binary.
static CONNECTION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn seed(table: &str, temporary: bool) {
    let table_kind = if temporary {
        "TEMPORARY TABLE"
    } else {
        "TABLE"
    };
    DB::statement(&format!(
        "CREATE {table_kind} {table} (id BIGINT PRIMARY KEY, category TEXT NOT NULL);
         INSERT INTO {table} VALUES (1, 'a'), (2, 'a'), (3, 'b'), (4, 'b'), (5, 'c')"
    ))
    .unwrap();
}

async fn check_paging(table: &str) {
    let rows = DB::table(table).order_by_asc("id");
    let zero_page = rows.clone().paginate(0, 0).await.unwrap();
    assert_eq!(zero_page.current_page, 1);
    assert_eq!(zero_page.per_page, 1);
    assert_eq!(zero_page.last_page, 5);
    assert_eq!(zero_page.data[0]["id"], 1);
    assert!(rows.clone().paginate(2, usize::MAX).await.is_err());

    let beyond_last = rows.clone().paginate(2, 4).await.unwrap();
    assert!(beyond_last.data.is_empty());
    assert_eq!(beyond_last.total, 5);
    assert_eq!(beyond_last.last_page, 3);

    let groups = DB::table(table)
        .select(&["category", "COUNT(*) AS row_count"])
        .filter("id", 1)
        .orWhereOp("id", ">", 1)
        .groupBy("category")
        .having("COUNT(*)", ">=", 2)
        .order_by_asc("category")
        .paginate(1, 2)
        .await
        .unwrap();
    assert_eq!(groups.total, 2);
    assert_eq!(groups.last_page, 2);
    assert_eq!(groups.data, vec![json!({"category": "b", "row_count": 2})]);

    let distinct = DB::table(table)
        .select(&["category"])
        .distinct()
        .filter("category", "b")
        .orWhere("category", "c")
        .order_by_asc("category")
        .limit(1)
        .offset(99)
        .paginate(1, 2)
        .await
        .unwrap();
    assert_eq!(distinct.total, 2);
    assert_eq!(distinct.data, vec![json!({"category": "c"})]);

    assert!(rows
        .clone()
        .chunk(0, |_| panic!("empty chunk"))
        .await
        .is_err());
    assert!(rows.clone().lazy(0).await.is_err());
    let mut lengths = Vec::new();
    rows.clone()
        .chunk(2, |chunk| {
            lengths.push(chunk.len());
            true
        })
        .await
        .unwrap();
    assert_eq!(lengths, [2, 2, 1]);

    let mut lazy = rows.clone().lazy(2).await.unwrap();
    assert_eq!(lazy.try_next().await.unwrap().unwrap()["id"], 1);
    let rest: Vec<Value> = lazy.try_collect().await.unwrap();
    assert_eq!(rest.len(), 4);
    assert_eq!(rest[0]["id"], 2);
    assert_eq!(rest[3]["id"], 5);
    assert_eq!(rows.lazy(2).await.unwrap().collect().await.len(), 5);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_paging_and_lazy_errors() {
    let _guard = CONNECTION.lock().await;
    DB::connection(":memory:").unwrap();
    seed("rf_paging_rows", false);
    check_paging("rf_paging_rows").await;

    let missing = DB::table("rf_paging_missing").order_by_asc("id");
    let mut lazy = missing.clone().lazy(2).await.unwrap();
    assert!(lazy.try_next().await.is_err());
    assert!(missing
        .clone()
        .lazy(2)
        .await
        .unwrap()
        .try_collect()
        .await
        .is_err());
    assert!(missing.lazy(2).await.unwrap().each(|_| true).await.is_err());

    seed("rf_paging_missing", false);
    assert_eq!(lazy.try_next().await.unwrap().unwrap()["id"], 1);
    assert_eq!(lazy.next().await.unwrap()["id"], 2);
    DB::statement("DROP TABLE rf_paging_missing").unwrap();
    assert!(lazy.try_next().await.is_err());
    assert!(lazy.next().await.is_none());
}

#[tokio::test]
#[ignore = "requires RF_PG_TEST_URL pointing to an isolated PostgreSQL test database"]
async fn postgres_paging() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let _guard = CONNECTION.lock().await;
    let url =
        std::env::var("RF_PG_TEST_URL").expect("set RF_PG_TEST_URL to an isolated test database");
    DB::connection(&url).unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let table = format!("rf_paging_{}_{nonce}", std::process::id());

    // The facade pins a transaction to the current thread, including its
    // temporary schema. Roll back if an assertion unwinds the test.
    struct Rollback;
    impl Drop for Rollback {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let _ = DB::rollback();
            }
        }
    }
    DB::begin_transaction().unwrap();
    let _rollback = Rollback;
    seed(&table, true);
    check_paging(&table).await;
    DB::rollback().unwrap();
}
