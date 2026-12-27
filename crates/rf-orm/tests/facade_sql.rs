//! Run the same synchronous facade and async query builder against actual drivers.
use rf_orm::{DBManager, DB};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

// DB::connection selects a process-wide backend. Tests are isolated in this
// integration-test binary and never change a sibling test's active pool.
static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn server(key: &str, scheme: &str) -> String {
    let url = std::env::var(key).unwrap_or_else(|_| panic!("missing {key}"));
    #[cfg(feature = "mysql")]
    if scheme == "mysql://" {
        let options: sqlx::mysql::MySqlConnectOptions = url.parse().unwrap();
        if let Some(socket) = options.get_socket() {
            assert!(socket.is_absolute() && socket.exists());
            return url;
        }
    }
    let host = url.strip_prefix(scheme).unwrap().split('/').next().unwrap();
    assert!(host.rsplit('@').next().unwrap().starts_with("127.0.0.1:"));
    url
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_facade_roundtrip() {
    exercise(":memory:", "INTEGER PRIMARY KEY").await;
}

#[tokio::test]
#[ignore = "requires RF_ORM_TEST_PG_URL on loopback"]
async fn postgres_facade_roundtrip() {
    exercise(
        &server("RF_ORM_TEST_PG_URL", "postgres://"),
        "BIGSERIAL PRIMARY KEY",
    )
    .await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires RF_ORM_TEST_MYSQL_URL on loopback"]
async fn mysql_facade_roundtrip() {
    exercise(
        &server("RF_ORM_TEST_MYSQL_URL", "mysql://"),
        "BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY",
    )
    .await;
}

async fn exercise(url: &str, key: &str) {
    let _test = DATABASE.lock().await;
    let mysql = url.starts_with("mysql:");
    let postgres = url.starts_with("postgres:");
    let table = format!(
        "rf_slice_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    // Use a named pool without changing the default writer. Exercise the
    // selected SQL dialect inside a scoped transaction.
    let default_driver = DB::driver_name();
    if mysql || postgres {
        // Two independent pools against one server. The separate SQLite
        // fixtures in named_connections also model a delayed replica.
        DB::register_read_write("reporting", url, url, true).unwrap();
    } else {
        DB::register_connection("reporting", url).unwrap();
    }
    DB::using("reporting", || async {
        assert_eq!(DB::connection_name(), "reporting");
        assert_eq!(DB::select("SELECT 1 AS probe", &[])?[0]["probe"], 1);
        assert_eq!(
            DB::select_from_write_connection("SELECT 1 AS probe", &[])?[0]["probe"],
            1
        );
        let name = format!("{table}_named");
        let expected = if postgres {
            "pgsql"
        } else if mysql {
            "mysql"
        } else {
            "sqlite"
        };
        assert_eq!(DB::driver_name(), expected);
        DB::statement(&format!(
            "CREATE TABLE {name} (id {key}, label VARCHAR(32) NOT NULL)"
        ))?;
        let result: Result<(), String> = DB::transaction(|| async {
            assert_eq!(DB::driver_name(), expected);
            DB::table(&name).insert(json!({"label":"trial"})).await?;
            tokio::task::yield_now().await;
            assert_eq!(DB::table(&name).count().await?, 1);
            Err("rollback named transaction".into())
        })
        .await;
        assert_eq!(result.unwrap_err(), "rollback named transaction");
        exercise_savepoints(&name).await?;
        if postgres {
            // PostgreSQL answers COMMIT on an aborted transaction with
            // ROLLBACK. Treat a swallowed statement error as a failed unit.
            let aborted = DB::transaction(|| async {
                DB::after_commit(|| panic!("an aborted transaction notified a listener"))?;
                DB::table(&name)
                    .insert(json!({"id":60, "label":"abort"}))
                    .await?;
                assert!(DB::table(&name)
                    .insert(json!({"id":60, "label":"duplicate"}))
                    .await
                    .is_err());
                Ok(())
            })
            .await;
            assert_eq!(DB::table(&name).count().await?, 0);
            assert!(
                aborted.is_err(),
                "a server-side rollback was reported as a commit"
            );
        }
        if mysql || postgres {
            let lost = DB::transaction(|| async {
                DB::after_commit(|| panic!("a lost transaction notified a listener"))?;
                DB::table(&name)
                    .insert(json!({"id":61, "label":"lost"}))
                    .await?;
                // Simulate loss of the server transaction behind the facade.
                DB::statement("ROLLBACK")?;
                Ok(())
            })
            .await;
            assert!(lost.is_err());
            assert_eq!(DB::table(&name).count().await?, 0);
        }
        assert_eq!(DB::table(&name).count().await?, 0);
        DB::statement(&format!("DROP TABLE {name}"))?;
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("reporting").unwrap();
    assert_eq!(DB::driver_name(), default_driver);
    DB::connection(url).unwrap();
    attribute_helpers(&format!("{table}_search"), key)
        .await
        .unwrap();
    assert_eq!(
        DB::driver_name(),
        if postgres {
            "pgsql"
        } else if mysql {
            "mysql"
        } else {
            "sqlite"
        }
    );
    if !mysql {
        assert!(DB::select("SELECT ? AS too_large", &[json!(u64::MAX)]).is_err());
    }
    if postgres {
        let rows = DB::select(
            "SELECT 4294967295::oid AS object_id,
                    12345678901234567890.123400::numeric AS exact,
                    '2026-02-17'::date AS day, '13:05:33'::time AS moment,
                    '2026-02-17 13:05:33+02'::timestamptz AS instant,
                    '3c8a0ddb-618d-43a2-92bb-23b1253a253a'::uuid AS uid,
                    ARRAY[7,NULL,3]::int[] AS items, ?::BIGINT AS missing,
                    decode('00ff','hex') AS binary_data",
            &[json!(null)],
        )
        .unwrap();
        assert_eq!(
            rows[0],
            json!({
                "object_id": 4294967295_u64, "exact": "12345678901234567890.123400",
                "day": "2026-02-17", "moment": "13:05:33",
                "instant": "2026-02-17T11:05:33+00:00",
                "uid": "3c8a0ddb-618d-43a2-92bb-23b1253a253a",
                "items": [7,null,3], "missing": null, "binary_data": [0,255],
            })
        );
        let quoted = DB::select(
            r#"SELECT '{"active":true}'::jsonb ?? ? AS "enabled?", /* ? */
               $tag$why?$tag$::text AS literal, ?::int AS value -- ?"#,
            &[json!("active"), json!(47)],
        )
        .unwrap();
        assert_eq!(
            quoted[0],
            json!({"enabled?":true, "literal":"why?", "value":47})
        );
        // Temporary tables require the same physical connection for every call.
        DB::transaction(|| async {
            DB::statement("CREATE TEMP TABLE serial_insert (id SERIAL PRIMARY KEY, val BIGINT) ON COMMIT DROP")?;
            assert_eq!(DB::insert("INSERT INTO serial_insert (val) VALUES (?); -- RETURNING ?", &[json!(null)])?, 1);
            assert_eq!(DB::select("SELECT * FROM serial_insert", &[])?[0], json!({"id":1,"val":null}));
            Ok(())
        }).await.unwrap();
    }
    DB::statement(&format!(
        "CREATE TABLE {table} (
            id {key}, slug VARCHAR(80) UNIQUE, name VARCHAR(128),
            amount BIGINT NOT NULL DEFAULT 1 CHECK (amount>=0),
            recorded_at TIMESTAMP NOT NULL DEFAULT '2026-02-17 13:05:33'
        )"
    ))
    .unwrap();
    let query = || DB::table(&table);
    let first = query()
        .insert(json!({"name":"Zürich 50%_","amount":7,"slug":"one"}))
        .await
        .unwrap();
    assert_eq!(first, 1);
    let defaults = query().insert(json!({})).await.unwrap();
    assert_eq!(defaults, 2);
    let empty = query().where_eq("id", 2).first().await.unwrap().unwrap();
    let ranked = query()
        .select(&["id"])
        .select_raw(
            "CASE WHEN amount = ? THEN 'yes' ELSE 'no' END AS selected",
            vec![json!(7)],
        )
        .where_op("amount", ">", 0)
        .order_by_raw("CASE WHEN id = ? THEN 0 ELSE 1 END", vec![json!(2)])
        .order_by_asc("id");
    assert_eq!(ranked.clone().count().await.unwrap(), 2);
    assert_eq!(
        ranked.clone().get().await.unwrap(),
        [
            json!({"id":2, "selected":"no"}),
            json!({"id":1, "selected":"yes"})
        ]
    );
    assert!(ranked.delete().await.is_err());
    assert_eq!(empty["amount"], 1);
    assert!(empty["slug"].is_null());
    if mysql {
        assert_eq!(empty["recorded_at"], "2026-02-17T13:05:33+00:00");
    } else if postgres {
        assert_eq!(empty["recorded_at"], "2026-02-17 13:05:33");
    }
    assert_eq!(
        query()
            .whereDate("recorded_at", "2026-02-17")
            .whereYear("recorded_at", "2026")
            .whereMonth("recorded_at", "02")
            .whereDay("recorded_at", 17)
            .whereTime("recorded_at", ">", "13:00:00")
            .whereColumn("amount", ">", "id")
            .count()
            .await
            .unwrap(),
        1
    );
    let mixed = query()
        .where_eq("id", 1)
        .or_where("id", 2)
        .where_eq("amount", 7);
    assert_eq!(mixed.build_sql().1, vec![json!(1), json!(2), json!(7)]);
    assert_eq!(
        mixed.to_sql(),
        format!("SELECT * FROM {table} WHERE id = ? OR id = ? AND amount = ?")
    );
    assert_eq!(mixed.first().await.unwrap().unwrap()["id"], 1);
    let nested = query()
        .where_nested(|q| q.where_eq("id", 1).or_where("id", 2))
        .where_eq("amount", 7);
    assert_eq!(nested.clone().count().await.unwrap(), 1);
    assert_eq!(nested.update(json!({"slug":"updated"})).await.unwrap(), 1);
    assert_eq!(
        query()
            .where_eq("slug", "updated")
            .update(json!({"slug":"one"}))
            .await
            .unwrap(),
        1
    );
    let second = query().order_by_asc("id").offset(1).get().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["id"], 2);
    assert!(query().limit(0).first().await.unwrap().is_none());
    assert!(!query().offset(2).exists().await.unwrap());
    assert!(query().paginate(usize::MAX, 3).await.is_err());
    assert_eq!(query().paginate(10, 0).await.unwrap().current_page, 1);
    let failed = DB::transaction(|| async {
        query().where_eq("id", 1).increment("amount", 11).await?;
        tokio::task::yield_now().await;
        assert_eq!(
            query().where_eq("id", 1).value("amount").await?,
            Some(json!(18))
        );
        assert!(DB::begin_transaction().is_err());
        assert!(DB::commit().is_err());
        assert!(DB::rollback().is_err());
        assert!(DB::transaction(|| async { Ok(()) }).await.is_err());
        Err::<(), _>("deliberate rollback".into())
    })
    .await;
    assert_eq!(failed.unwrap_err(), "deliberate rollback");
    assert_eq!(
        query().where_eq("id", 1).value("amount").await.unwrap(),
        Some(json!(7))
    );

    // The task holds its transaction across a suspension. A second request
    // sharing this thread must see committed data. In-memory SQLite has only
    // one connection so we check the value there once cancellation completes.
    let (started, ready) = tokio::sync::oneshot::channel();
    let child_table = table.clone();
    let task = tokio::spawn(async move {
        assert!(DB::begin_transaction().is_err());
        DB::transaction(|| async {
            DB::table(&child_table)
                .where_eq("id", 1)
                .increment("amount", 2)
                .await?;
            started.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        })
        .await
    });
    ready.await.unwrap();
    if url != ":memory:" {
        assert_eq!(
            query().where_eq("id", 1).value("amount").await.unwrap(),
            Some(json!(7))
        );
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        query().where_eq("id", 1).value("amount").await.unwrap(),
        Some(json!(7))
    );
    DB::transaction(|| async {
        query().where_eq("id", 1).increment("amount", 2).await?;
        tokio::task::yield_now().await;
        query().where_eq("id", 1).decrement("amount", 2).await?;
        query()
            .where_eq("id", 2)
            .update(json!({"name":"commit"}))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        query().where_eq("id", 2).value("name").await.unwrap(),
        Some(json!("commit"))
    );
    assert_eq!(
        query()
            .where_like_escaped("name", "50%_")
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        query()
            .where_raw("amount > ? AND slug = ?", vec![json!(5), json!("one")])
            .or_where_raw("id = ?", vec![json!(2)])
            .count()
            .await
            .unwrap(),
        2
    );

    DB::begin_transaction().unwrap();
    assert!(DB::begin_transaction().is_err());
    assert!(DB::connection(":memory:").is_err());
    assert_eq!(
        query()
            .where_eq("id", 1)
            .increment("amount", 3)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        query().where_eq("id", 1).first().await.unwrap().unwrap()["amount"],
        10
    );
    if url != ":memory:" {
        let mut reader = DBManager::new();
        reader.try_set_connection(url.to_owned()).unwrap();
        assert!(!format!("{reader:?}").contains(url));
        let select = format!("SELECT amount FROM {table} WHERE id=?");
        assert_eq!(reader.select(&select, &[json!(1)]).unwrap()[0]["amount"], 7);
        reader.begin_transaction().unwrap();
        assert_eq!(
            reader
                .update(
                    &format!("UPDATE {table} SET amount=? WHERE id=?"),
                    &[json!(18), json!(2)]
                )
                .unwrap(),
            1
        );
        reader.rollback().unwrap();
        if postgres {
            reader.begin_transaction().unwrap();
            assert!(reader.select("SELECT 1 / 0", &[]).is_err());
            assert!(reader.commit().is_err());
        }
        assert_eq!(reader.select(&select, &[json!(2)]).unwrap()[0]["amount"], 1);
    }
    if mysql {
        let update = format!("UPDATE {table} SET amount = ? WHERE id = ?");
        {
            let mut abandoned = DBManager::new();
            abandoned.try_set_connection(url.into()).unwrap();
            abandoned.begin_transaction().unwrap();
            assert_eq!(
                abandoned.update(&update, &[json!(18), json!(2)]).unwrap(),
                1
            );
        }
        let mut observer = DBManager::new();
        observer.try_set_connection(url.into()).unwrap();
        observer.begin_transaction().unwrap();
        observer
            .statement("SET SESSION innodb_lock_wait_timeout = 2")
            .unwrap();
        assert_eq!(observer.update(&update, &[json!(19), json!(2)]).unwrap(), 1);
        observer.rollback().unwrap();
    }
    DB::rollback().unwrap();
    assert_eq!(
        query().where_eq("id", 1).first().await.unwrap().unwrap()["amount"],
        7
    );
    DB::begin_transaction().unwrap();
    query()
        .where_eq("id", 2)
        .update(json!({"name":"O'Connor","slug":"two"}))
        .await
        .unwrap();
    DB::commit().unwrap();
    assert_eq!(
        query()
            .where_eq("slug", "two")
            .first()
            .await
            .unwrap()
            .unwrap()["name"],
        "O'Connor"
    );

    let values = vec![
        json!({"slug":"one","amount":4}),
        json!({"slug":"three","amount":6}),
    ];
    assert!(query()
        .upsert(values.clone(), &[], &["amount"])
        .await
        .is_err());
    assert!(query()
        .upsert(values.clone(), &[""], &["amount"])
        .await
        .is_err());
    assert_eq!(query().count().await.unwrap(), 2);
    query()
        .upsert(values.clone(), &["slug"], &["amount"])
        .await
        .unwrap();
    assert_eq!(query().count().await.unwrap(), 3);
    query()
        .upsert(vec![json!({"slug":"one","amount":999})], &["slug"], &[])
        .await
        .unwrap();
    assert_eq!(
        query()
            .where_eq("slug", "one")
            .first()
            .await
            .unwrap()
            .unwrap()["amount"],
        4
    );
    let invalid = vec![
        json!({"slug":"four","amount":1}),
        json!({"slug":"five","amount":-1}),
    ];
    assert!(query()
        .upsert(invalid.clone(), &["slug"], &["amount"])
        .await
        .is_err());
    assert!(query().insert_many(invalid).await.is_err());
    assert_eq!(query().count().await.unwrap(), 3);
    assert_eq!(
        query()
            .insert_many(vec![
                json!({"slug":"four","amount":1}),
                json!({"slug":"five","amount":1})
            ])
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        query()
            .select(&["amount"])
            .distinct()
            .count()
            .await
            .unwrap(),
        3
    );
    let grouped = query()
        .select(&["amount"])
        .groupBy("amount")
        .having("COUNT(*)", ">", 1);
    assert_eq!(grouped.count().await.unwrap(), 1);
    assert_eq!(
        query()
            .where_eq("slug", "four")
            .or_where_nested(|q| q.where_eq("slug", "five").where_eq("amount", 1))
            .delete()
            .await
            .unwrap(),
        2
    );

    assert!(query().offset(1).delete().await.is_err());
    let limited = query().order_by_desc("amount").limit(1).delete().await;
    if mysql {
        assert_eq!(limited.unwrap(), 1);
        assert_eq!(query().where_eq("slug", "three").count().await.unwrap(), 0);
        assert_eq!(query().count().await.unwrap(), 2);
        let version = DB::select("SELECT VERSION() AS version", &[]).unwrap();
        let mariadb = version[0]["version"].as_str().unwrap().contains("MariaDB");
        // MariaDB JSON is a text alias, and does not support CAST(... AS JSON).
        let json_expression = if mariadb {
            "JSON_EXTRACT(?, '$')"
        } else {
            "CAST(? AS JSON)"
        };
        let row = DB::select(
            &format!("SELECT CAST(? AS UNSIGNED) AS big_id, CAST(? AS DECIMAL(20,4)) AS total, {json_expression} AS doc, CAST(? AS DATE) AS moment"),
            &[json!(u64::MAX),json!("1234567890123.1456"),json!({"enabled":true}),json!("2026-01-31")],
        ).unwrap();
        assert_eq!(row[0]["big_id"], json!(u64::MAX));
        assert_eq!(row[0]["total"], "1234567890123.1456");
        if mariadb {
            let parsed: serde_json::Value =
                serde_json::from_str(row[0]["doc"].as_str().unwrap()).unwrap();
            assert_eq!(parsed["enabled"], true);
        } else {
            assert_eq!(row[0]["doc"]["enabled"], true);
        }
        assert_eq!(row[0]["moment"], "2026-01-31");
    } else {
        assert!(limited.is_err());
        assert!(query().limit(1).update(json!({"amount":0})).await.is_err());
        assert_eq!(query().count().await.unwrap(), 3);
    }
    DB::statement(&format!("DROP TABLE {table}")).unwrap();
    #[cfg(feature = "sqlite")]
    DB::connection(":memory:").unwrap();
}

async fn attribute_helpers(table: &str, key: &str) -> Result<(), String> {
    DB::statement(&format!(
        "CREATE TABLE {table} (id {key}, tenant INTEGER NOT NULL, email VARCHAR(80) NOT NULL,
         label VARCHAR(80) NOT NULL, tag VARCHAR(20) NULL, UNIQUE(tenant, email))"
    ))?;
    let unrelated = json!({"tenant":1,"email":"match@example.test","label":"first"});
    let other_id = DB::table(table).insert(unrelated.clone()).await?;
    let search = json!({"tenant":2,"email":"match@example.test","tag":null});
    let created = DB::table(table)
        .first_or_create(&search, json!({"label":"new"}))
        .await?;
    assert_eq!(created["tenant"], 2);
    assert_eq!(created["label"], "new");
    let id = created["id"].as_u64().unwrap();
    assert_ne!(id, other_id);
    let existing = DB::table(table)
        .firstOrCreate(&search, json!({"label":"ignored"}))
        .await?;
    assert_eq!(existing["id"], id);
    assert_eq!(existing["label"], "new");

    // A unique-key conflict is recoverable only for the exact scoped row.
    DB::transaction(|| async {
        let raced = DB::table(table)
            .create_or_first_with_status(&search, json!({"label":"from loser"}))
            .await?;
        assert!(!raced.was_recently_created());
        assert_eq!(raced.into_row(), existing);
        assert!(DB::table(table)
            .where_eq("tenant", 1)
            .createOrFirst(&search, json!({"label":"wrong scope"}))
            .await
            .is_err());
        assert!(DB::table(table)
            .create_or_first(
                json!({"tenant":2, "email":"match@example.test", "tag":"not-null"}),
                json!({"label":"different identity"})
            )
            .await
            .is_err());
        // A NOT NULL error must not be mistaken for the unique violation,
        // even when a matching record would be found by a follow-up read.
        assert!(DB::table(table)
            .create_or_first(&search, json!({"label":null}))
            .await
            .is_err());
        assert_eq!(DB::table(table).count().await?, 2);
        Ok(())
    })
    .await?;
    let query = || DB::table(table).where_eq("tenant", 1).or_where("tenant", 2);
    let saved = query()
        .update_or_create(&search, json!({"label":"updated"}))
        .await?;
    assert_eq!(saved["id"], id);
    assert_eq!(saved["label"], "updated");
    let draft = DB::table(table)
        .first_or_new(
            json!({"tenant":3,"email":"match@example.test"}),
            json!({"label":"draft"}),
        )
        .await;
    assert_eq!(draft["tenant"], 3);
    assert!(draft.get("id").is_none());
    assert_eq!(DB::table(table).count().await?, 2);
    for _ in 0..2 {
        assert!(
            query()
                .updateOrInsert(&search, json!({"label":"final"}))
                .await?
        );
    }
    let wrong = json!({"label":"wrong"});
    for bad in [json!([]), json!({}), json!(null), json!(false)] {
        assert!(DB::table(table)
            .first_or_create(&bad, &wrong)
            .await
            .is_err());
        assert!(DB::table(table)
            .update_or_create(&bad, &wrong)
            .await
            .is_err());
        assert!(DB::table(table).updateOrInsert(&bad, &wrong).await.is_err());
    }
    assert_eq!(
        DB::table(table).find(other_id).await?.unwrap()["label"],
        "first"
    );
    assert_eq!(DB::table(table).find(id).await?.unwrap()["label"], "final");
    assert_eq!(DB::table(table).count().await?, 2);
    concurrent_creators(table).await?;
    DB::statement(&format!("DROP TABLE {table}"))?;
    Ok(())
}

async fn concurrent_creators(table: &str) -> Result<(), String> {
    // The facade executes a statement synchronously. Use distinct workers so
    // the database sees competing inserts even on a current-thread runtime.
    let ready = std::sync::Arc::new(std::sync::Barrier::new(4));
    let mut writers = Vec::new();
    for worker in 1..=4 {
        let ready = ready.clone();
        let table = table.to_owned();
        writers.push(tokio::task::spawn_blocking(move || {
            ready.wait();
            tokio::runtime::Handle::current().block_on(async {
                DB::table(&table)
                    .create_or_first_with_status(
                        json!({"tenant":3, "email":"match@example.test"}),
                        json!({"label": format!("writer-{worker}")}),
                    )
                    .await
            })
        }));
    }
    let mut results = Vec::new();
    for writer in writers {
        results.push(writer.await.unwrap());
    }
    assert_eq!(DB::table(table).count().await?, 3);
    let winner = DB::table(table)
        .where_eq("tenant", 3)
        .first()
        .await?
        .unwrap();
    let mut creators = 0;
    for result in results {
        let outcome = result?;
        creators += usize::from(outcome.was_recently_created());
        let row = outcome.into_row();
        assert_eq!(row["id"], winner["id"]);
        assert_eq!(row["label"], winner["label"]);
        assert_eq!(row["tenant"], 3);
    }
    assert_eq!(creators, 1);
    Ok(())
}

async fn exercise_savepoints(table: &str) -> Result<(), String> {
    assert_eq!(DB::transaction_level(), 0);
    assert!(DB::savepoint(|| async { Ok(()) }).await.is_err());

    let rows = || DB::table(table);
    let (tx, rx) = std::sync::mpsc::channel();
    DB::transaction(|| async {
        assert_eq!(DB::transaction_level(), 1);
        rows().insert(json!({"id":51, "label":"before"})).await?;
        let failed = DB::savepoint(|| async {
            DB::after_commit(|| panic!("rollback notified a listener"))?;
            assert_eq!(DB::transaction_level(), 2);
            rows().insert(json!({"id":52, "label":"discard"})).await?;
            DB::savepoint(|| async {
                assert_eq!(DB::transaction_level(), 3);
                DB::after_commit(|| panic!("discarded child notified a listener"))?;
                rows()
                    .insert(json!({"id":53, "label":"discard too"}))
                    .await?;
                tokio::task::yield_now().await;
                Ok(())
            })
            .await?;
            // PostgreSQL needs ROLLBACK TO after a statement error before
            // it will accept further queries on the same transaction.
            rows().insert(json!({"id":51, "label":"duplicate"})).await
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(DB::transaction_level(), 1);
        assert_eq!(rows().count().await?, 1);

        DB::savepoint(|| async {
            let failed = DB::savepoint(|| async {
                rows().insert(json!({"id":54, "label":"rollback"})).await?;
                Err::<(), _>("business rule".to_owned())
            })
            .await;
            assert_eq!(failed.unwrap_err(), "business rule");
            rows().insert(json!({"id":55, "label":"keep"})).await?;
            DB::after_commit(move || tx.send(DB::transaction_level()).unwrap())?;
            Ok(())
        })
        .await?;
        assert!(rx.try_recv().is_err());
        assert_eq!(rows().count().await?, 2);
        Ok(())
    })
    .await?;
    assert_eq!(DB::transaction_level(), 0);
    assert_eq!(rx.try_recv().unwrap(), 0);
    assert_eq!(rows().count().await?, 2);
    assert_eq!(
        rows().where_eq("id", 55).first().await?.unwrap()["label"],
        "keep"
    );

    let rolled_back = DB::transaction(|| async {
        DB::savepoint(|| async {
            DB::after_commit(|| panic!("discarded child notified a listener"))?;
            rows().where_eq("id", 55).delete().await?;
            Ok(())
        })
        .await?;
        assert_eq!(rows().count().await?, 1);
        Err::<(), _>("outer rollback".into())
    })
    .await;
    assert_eq!(rolled_back.unwrap_err(), "outer rollback");
    assert_eq!(rows().count().await?, 2);
    rows().where_op("id", ">=", 51).delete().await?;
    Ok(())
}
