//! Exercise the real PostgreSQL TLS upgrade through SQLx, SeaORM, and the DB facade.
use rf_orm::{DatabaseConfig, DatabaseManager, DB};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use sqlx::{Connection, PgConnection};
use std::{env, time::Duration};

const TLS_STATE: &str = "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid()";

fn endpoint(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("set {name} to the disposable loopback fixture"))
}

#[tokio::test]
#[ignore = "requires the isolated PostgreSQL peers from scripts/test-db-tls-postgres.py"]
async fn postgres_pure_tls_validates_ca_hostname_and_has_no_fallback() {
    let url = endpoint("RF_PG_TLS_PURE");
    let mut connection = PgConnection::connect(&url).await.unwrap();
    let state: (bool, String) = sqlx::query_as(TLS_STATE)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(state, (true, "TLSv1.3".into()));
    connection.close().await.unwrap();

    // Legacy spelling still selects full verification and pure TLS.
    let default_url = url.replace("sslmode=verify-full&", "");
    let manager = DatabaseManager::connect(DatabaseConfig {
        url: default_url,
        min_connections: 1,
        connect_timeout: Duration::from_secs(4),
        acquire_timeout: Duration::from_secs(4),
        ..DatabaseConfig::default()
    })
    .await
    .unwrap();
    let row = manager
        .connection()
        .query_one_raw(Statement::from_string(DbBackend::Postgres, TLS_STATE))
        .await
        .unwrap()
        .unwrap();
    assert!(row.try_get::<bool>("", "ssl").unwrap());
    assert_eq!(row.try_get::<String>("", "version").unwrap(), "TLSv1.3");

    DB::register_connection("pq_fixture", &url).unwrap();
    DB::using("pq_fixture", || async {
        let rows = DB::select(TLS_STATE, &[])?;
        assert_eq!(rows[0]["version"], "TLSv1.3");
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("pq_fixture").unwrap();

    for (variable, fragments) in [
        (
            "RF_PG_TLS_WRONG_NAME",
            &["not valid for name", "notvalidforname"][..],
        ),
        ("RF_PG_TLS_UNTRUSTED", &["unknownissuer", "unknown issuer"]),
        (
            "RF_PG_TLS_CLASSICAL",
            &["handshake", "cipher", "key exchange"],
        ),
        ("RF_PG_TLS_HYBRID", &["handshake", "cipher", "key exchange"]),
        ("RF_PG_TLS_UNAVAILABLE", &["server does not support tls"]),
    ] {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            PgConnection::connect(&endpoint(variable)),
        )
        .await
        .unwrap_or_else(|_| panic!("{variable} timed out"));
        let message = match result {
            Ok(_) => panic!("{variable} unexpectedly connected"),
            Err(error) => error.to_string().to_ascii_lowercase(),
        };
        assert!(
            fragments.iter().any(|part| message.contains(part)),
            "{variable} failed for the wrong reason: {message}"
        );
    }

    let mut plaintext = PgConnection::connect(&endpoint("RF_PG_TLS_LOCAL_PLAINTEXT"))
        .await
        .unwrap();
    let is_tls: bool =
        sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .fetch_one(&mut plaintext)
            .await
            .unwrap();
    assert!(!is_tls);
}

#[tokio::test]
async fn patched_sql_drivers_reject_remote_plaintext_before_network_access() {
    for (result, driver) in [
        (
            sqlx::PgConnection::connect(
                "postgres://user@localhost/db?hostaddr=192.0.2.1&sslmode=disable",
            )
            .await
            .err(),
            "PostgreSQL",
        ),
        #[cfg(feature = "mysql")]
        (
            sqlx::MySqlConnection::connect("mysql://user@192.0.2.1/db?ssl-mode=disabled")
                .await
                .err(),
            "MySQL",
        ),
    ] {
        assert!(
            matches!(result, Some(sqlx::Error::Tls(ref error)) if error.to_string().contains(driver)),
            "{driver}: expected the local-plaintext policy to reject the options"
        );
    }
}
