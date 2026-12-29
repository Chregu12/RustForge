#![cfg(feature = "sqlserver")]

use futures::FutureExt;
use rf_orm::{ModelFacade, DB};
use serde_json::json;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct SessionNote;
impl ModelFacade for SessionNote {
    const TABLE: &'static str = "#rf_session_notes";
}

#[tokio::test]
#[ignore = "requires an existing disposable SQL Server database in RF_ORM_TEST_SQLSERVER_CONNECTION"]
async fn sql_server_facade_supports_crud_pagination_savepoints_and_scoped_wipe() {
    let connection = std::env::var("RF_ORM_TEST_SQLSERVER_CONNECTION")
        .expect("set RF_ORM_TEST_SQLSERVER_CONNECTION to a SQL Server ADO connection string");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("rf_test_{}_{stamp}", std::process::id());
    let table = format!("[{schema}].[notes]");
    let scoped = format!("sqlserver:{connection}");
    DB::register_connection(&schema, &scoped).expect("connect to disposable SQL Server");
    let schema_owned = AtomicBool::new(false);
    let outcome = AssertUnwindSafe(DB::using(&schema, || async {
        assert_eq!(DB::driver_name(), "sqlserver");
        let database = DB::select("SELECT DB_NAME() AS name", &[])?[0]["name"]
            .as_str()
            .expect("database name")
            .to_owned();
        assert!(!["master", "tempdb", "model", "msdb"].iter()
            .any(|name| name.eq_ignore_ascii_case(&database)));
        let calendar = DB::select(
            "SELECT CAST('1899-12-31' AS date) AS day,
                    CAST('07:01:02.003' AS time(7)) AS clock,
                    CAST('1899-12-31T07:01:02.1234567' AS datetime2(7)) AS wall,
                    CAST('2026-12-27T00:00:01.1234-03:30' AS datetimeoffset(7)) AS instant",
            &[],
        )?;
        assert_eq!(
            calendar,
            [json!({
                "day": "1899-12-31",
                "clock": "07:01:02.003",
                "wall": "1899-12-31T07:01:02.123456700",
                "instant": "2026-12-27T00:00:01.123400-03:30",
            })]
        );
        DB::statement(&format!("CREATE SCHEMA [{schema}]"))?;
        schema_owned.store(true, Ordering::Relaxed);

        let rolled_back: Result<(), String> = DB::transaction(|| async {
            DB::statement(&format!("CREATE TABLE [{schema}].[rollback_probe] (id INT NOT NULL)"))?;
            let columns = DB::sqlserver_columns(&schema, "rollback_probe")?;
            assert_eq!(columns[0]["name"], "id");
            Err("rollback synthetic migration".into())
        }).await;
        assert_eq!(rolled_back.unwrap_err(), "rollback synthetic migration");
        assert!(DB::sqlserver_columns(&schema, "rollback_probe")?.is_empty());

        DB::transaction(|| async {
            DB::statement("CREATE TABLE #rf_session_notes (id BIGINT IDENTITY(1, 1) PRIMARY KEY, label NVARCHAR(50))")?;
            let note = SessionNote::create(json!({ "label": "facade model" })).await?;
            assert_eq!(SessionNote::find(note["id"].clone()).await?.unwrap()["label"], "facade model");
            DB::statement("DROP TABLE #rf_session_notes")?;
            Ok::<_, String>(())
        }).await?;
        DB::statement(&format!(
            "CREATE TABLE {table} (
                id BIGINT IDENTITY(1, 1) PRIMARY KEY,
                label NVARCHAR(150) NOT NULL UNIQUE,
                enabled BIT NOT NULL DEFAULT 1,
                created DATE NOT NULL DEFAULT CAST('2026-11-01' AS DATE),
                score DECIMAL(20, 4) NOT NULL DEFAULT 0
             )"
        ))?;
        let columns = DB::sqlserver_columns(&schema, "notes")?;
        assert_eq!(columns[0]["is_identity"], true);
        assert_eq!(columns[1]["max_length_bytes"], 300);
        assert_eq!(columns[4]["precision"], 20);
        assert_eq!(columns[4]["scale"], 4);
        assert!(DB::sqlserver_columns(&schema, "notes' OR 1=1 --")?.is_empty());
        let first = DB::table(&table)
            .insert(json!({ "label": "Zürich 50% [" }))
            .await?;
        assert_eq!(first, 1);
        DB::table(&table)
            .insert_many(vec![
                json!({ "label": "Basel" }),
                json!({ "label": "Geneva" }),
            ])
            .await?;
        let matches = DB::table(&table)
            .where_like_escaped("label", "50% [")
            .whereDate("created", "2026-11-01")
            .whereYear("created", 2026)
            .get()
            .await?;
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["label"], "Zürich 50% [");
        assert_eq!(matches[0]["created"], "2026-11-01");
        assert_eq!(matches[0]["enabled"], true);
        assert_eq!(matches[0]["score"], "0.0000");
        let page = DB::table(&table).order_by_asc("id").paginate(1, 2).await?;
        assert_eq!(page.total, 3);
        assert_eq!(page.data[0]["label"], "Basel");
        use rf_orm::query_builder::KeysetOrder;
        let cursor = DB::table(&table)
            .cursor_paginate_by("id", 1, KeysetOrder::Ascending, None)
            .await?;
        let next = DB::table(&table)
            .cursor_paginate_by("id", 1, KeysetOrder::Ascending, cursor.next)
            .await?;
        assert_eq!(next.data[0]["label"], "Basel");

        DB::transaction(|| async {
            assert_eq!(
                DB::table(&table)
                    .r#where("id", first)
                    .update(json!({ "enabled": false }))
                    .await?,
                1
            );
            let failed: Result<(), String> = DB::savepoint(|| async {
                DB::table(&table).r#where("id", first).delete().await?;
                Err("discard SQL Server savepoint".into())
            })
            .await;
            assert!(failed.is_err());
            assert_eq!(DB::table(&table).count().await?, 3);
            Ok::<_, String>(())
        })
        .await?;

        DB::table(&table)
            .upsert(
                vec![
                    json!({ "label": "Basel", "enabled": false }),
                    json!({ "label": "Bern", "enabled": true }),
                ],
                &["label"],
                &["enabled"],
            )
            .await?;
        assert_eq!(DB::table(&table).count().await?, 4);
        let basel = DB::table(&table)
            .r#where("label", "Basel")
            .first()
            .await?
            .unwrap();
        assert_eq!(basel["enabled"], false);

        assert!(DB::wipe_sqlserver_schema("master", &schema).is_err());
        assert_eq!(DB::table(&table).count().await?, 4);
        DB::wipe_sqlserver_schema(&database, &schema)?;
        assert!(DB::table(&table).count().await.is_err());
        DB::statement(&format!("DROP SCHEMA [{schema}]"))?;
        schema_owned.store(false, Ordering::Relaxed);
        Ok(())
    })).catch_unwind().await;
    let cleanup = DB::using(&schema, || async {
        if !schema_owned.load(Ordering::Relaxed) {
            return Ok(());
        }
        DB::statement(&format!(
            "IF OBJECT_ID(N'{table}', N'U') IS NOT NULL DROP TABLE {table};
             IF OBJECT_ID(N'[{schema}].[rollback_probe]', N'U') IS NOT NULL DROP TABLE [{schema}].[rollback_probe];
             IF SCHEMA_ID(N'{schema}') IS NOT NULL EXEC(N'DROP SCHEMA [{schema}]')"
        ))?;
        Ok::<_, String>(())
    }).await;
    let unregister = DB::unregister_connection(&schema);
    cleanup.expect("clean up only the generated fixture schema");
    unregister.expect("unregister the fixture connection");
    match outcome {
        Ok(result) => result.unwrap(),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
