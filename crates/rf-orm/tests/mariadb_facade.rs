#![cfg(feature = "mysql")]

use rf_orm::DB;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::test]
#[ignore = "requires a disposable MariaDB database via mysql:// in RF_ORM_TEST_MARIADB_URL"]
async fn mariadb_query_builder_transactions_and_upsert_on_live_database() {
    let url = std::env::var("RF_ORM_TEST_MARIADB_URL").expect("set RF_ORM_TEST_MARIADB_URL");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("rf_mariadb_{}_{stamp}", std::process::id());
    DB::register_connection(&name, &url).unwrap();
    DB::using(&name, || async {
        assert_eq!(DB::driver_name(), "mysql");
        assert!(
            DB::select("SELECT VERSION() AS version", &[])?[0]["version"]
                .as_str()
                .unwrap()
                .contains("MariaDB")
        );
        DB::statement(&format!(
            "CREATE TABLE {name} (
                id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
                label VARCHAR(150) NOT NULL UNIQUE,
                score INT NOT NULL DEFAULT 0
             ) ENGINE=InnoDB"
        ))?;
        let first = DB::table(&name)
            .insert(json!({ "label": "Zürich 50%" }))
            .await?;
        assert_eq!(first, 1);
        DB::table(&name)
            .upsert(
                vec![
                    json!({ "label": "Zürich 50%", "score": 4 }),
                    json!({ "label": "Basel", "score": 7 }),
                ],
                &["label"],
                &["score"],
            )
            .await?;
        let page = DB::table(&name)
            .order_by_desc("score")
            .paginate(1, 1)
            .await?;
        assert_eq!(page.total, 2);
        assert_eq!(page.data[0]["label"], "Basel");
        let row = DB::table(&name)
            .where_like_escaped("label", "50%")
            .first()
            .await?
            .unwrap();
        assert_eq!(row["score"], 4);

        DB::transaction(|| async {
            let failure: Result<(), String> = DB::savepoint(|| async {
                DB::table(&name).r#where("id", first).delete().await?;
                Err("discard transaction savepoint".into())
            })
            .await;
            assert!(failure.is_err());
            assert_eq!(DB::table(&name).count().await?, 2);
            Ok::<_, String>(())
        })
        .await?;
        DB::statement(&format!("DROP TABLE {name}"))?;
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection(&name).unwrap();
}
