#![cfg(feature = "sqlite")]

//! Multiple callers racing for a single, tenant-qualified unique key.
use rf_orm::DB;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Barrier;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn concurrent_first_or_create_returns_the_winner_to_every_caller() {
    let name = "same_identity";
    DB::register_connection(name, ":memory:").unwrap();
    DB::using_sync(name, || {
        DB::statement(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, tenant INT NOT NULL,
            slug TEXT NOT NULL, value INT NOT NULL, UNIQUE(tenant,slug))",
        )?;
        Ok(())
    })
    .unwrap();
    for tenant in 1..=4 {
        let barrier = Arc::new(Barrier::new(6));
        let mut callers = Vec::new();
        for worker in 1..=6 {
            let barrier = barrier.clone();
            callers.push(tokio::spawn(DB::using(name, move || async move {
                barrier.wait().await;
                DB::table("items")
                    .first_or_create(
                        json!({"tenant":tenant,"slug":"shared"}),
                        json!({"value":worker}),
                    )
                    .await
            })));
        }
        let mut results = Vec::new();
        for caller in callers {
            results.push(caller.await.unwrap());
        }
        DB::using(name, || async {
            let winner = DB::table("items")
                .where_eq("tenant", tenant)
                .first()
                .await?
                .unwrap();
            assert_eq!(DB::table("items").count().await?, tenant);
            for row in results {
                assert_eq!(row?, winner);
            }
            Ok(())
        })
        .await
        .unwrap();
    }
    DB::unregister_connection(name).unwrap();
}
