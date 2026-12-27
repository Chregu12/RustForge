use rf_orm::{facade::ReplicaFallback, DB};

async fn read_source(name: &str) -> String {
    DB::using(name, || async {
        let rows = DB::select("SELECT current_setting('application_name') AS source", &[])?;
        Ok(rows[0]["source"].as_str().unwrap().to_owned())
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server in RF_ORM_TEST_PG_URL"]
async fn postgres_read_replicas_rotate_and_fail_over_before_executing_queries() {
    let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let configured = |name| {
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}application_name={name}")
    };
    let writer = configured("123");
    let first = configured("first_replica");
    let second = configured("second_replica");
    DB::register_read_replicas(
        "rotate",
        &writer,
        &[&first, &second],
        true,
        ReplicaFallback::Primary,
    )
    .unwrap();
    assert_eq!(read_source("rotate").await, "first_replica");
    assert_eq!(read_source("rotate").await, "second_replica");

    // A query error on a healthy replica must not be replayed on the primary.
    // The otherwise equivalent primary query would successfully cast "123".
    DB::using("rotate", || async {
        assert!(DB::select(
            "SELECT CAST(current_setting('application_name') AS bigint) AS result",
            &[]
        )
        .is_err());
        let primary = DB::select_from_write_connection(
            "SELECT CAST(current_setting('application_name') AS bigint) AS result",
            &[],
        )?;
        assert_eq!(primary[0]["result"], 123);
        Ok(())
    })
    .await
    .unwrap();

    let reserved = tokio::net::TcpSocket::new_v4().unwrap();
    reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let endpoint = reserved.local_addr().unwrap();
    let down = format!("postgres://postgres@{endpoint}/unavailable");
    DB::register_read_replicas(
        "replica_failover",
        &writer,
        &[&down, &first],
        true,
        ReplicaFallback::Error,
    )
    .unwrap();
    assert_eq!(read_source("replica_failover").await, "first_replica");
    DB::register_read_replicas(
        "primary_fallback",
        &writer,
        &[&down],
        false,
        ReplicaFallback::Primary,
    )
    .unwrap();
    assert_eq!(read_source("primary_fallback").await, "123");

    for name in ["rotate", "replica_failover", "primary_fallback"] {
        DB::unregister_connection(name).unwrap();
    }
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL primary and hot standby with physical replication"]
async fn postgres_physical_replica_serves_reads_and_sticky_writes_stay_on_primary() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let primary = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let replica =
        std::env::var("RF_ORM_TEST_PG_REPLICA_URL").expect("set RF_ORM_TEST_PG_REPLICA_URL");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let table = format!("rf_replicated_{}_{stamp}", std::process::id());
    DB::register_read_replicas(
        "physical_replica",
        &primary,
        &[&replica],
        true,
        ReplicaFallback::Error,
    )
    .unwrap();

    DB::using("physical_replica", || async {
        let recovery = "SELECT pg_is_in_recovery() AS replica";
        assert_eq!(DB::select(recovery, &[])?[0]["replica"], true);
        assert_eq!(
            DB::select_from_write_connection(recovery, &[])?[0]["replica"],
            false
        );
        DB::statement(&format!(
            "CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, label TEXT NOT NULL)"
        ))?;
        DB::transaction(|| async {
            DB::table(&table)
                .insert(serde_json::json!({"label": "WAL replay"}))
                .await?;
            assert_eq!(DB::select(recovery, &[])?[0]["replica"], false);
            Ok::<_, String>(())
        })
        .await?;
        assert_eq!(DB::select(recovery, &[])?[0]["replica"], false);
        Ok(())
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let recovered = DB::using("physical_replica", || async {
                let row = DB::table(&table).first().await?;
                assert_eq!(
                    DB::select("SELECT pg_is_in_recovery() AS replica", &[])?[0]["replica"],
                    true
                );
                Ok(row.is_some_and(|row| row["label"] == "WAL replay"))
            })
            .await;
            if matches!(recovered, Ok(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("standby must replay the committed write");

    DB::using("physical_replica", || async {
        DB::statement(&format!("DROP TABLE {table}"))?;
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("physical_replica").unwrap();
}
