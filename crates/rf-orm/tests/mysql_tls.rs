#![cfg(feature = "mysql")]

//! Drive MySQL's real SSLRequest upgrade through SQLx and the RustForge facade.
use rf_orm::DB;
use sqlx::{mysql::MySqlConnectOptions, Connection, MySqlConnection};
use std::{env, time::Duration};

const TLS_STATE: &str = "SHOW SESSION STATUS LIKE 'Ssl_version'";

#[tokio::test]
#[ignore = "requires a disposable MySQL ML-KEM-768 fixture and its PEM files"]
async fn mysql_verified_pure_tls_round_trip() {
    let url = env::var("RF_MYSQL_TLS_PURE").expect("set the verified loopback URL");
    let wrong_ca = env::var_os("RF_MYSQL_TLS_WRONG_CA").expect("set the wrong CA PEM path");
    let mut connection = MySqlConnection::connect(&url).await.unwrap();
    let state: (String, String) = sqlx::query_as(TLS_STATE)
        .fetch_one(&mut connection)
        .await
        .unwrap();
    assert_eq!(state, ("Ssl_version".into(), "TLSv1.3".into()));
    let group: Option<(String, String)> =
        sqlx::query_as("SHOW SESSION STATUS LIKE 'Tls_key_exchange_algorithm'")
            .fetch_optional(&mut connection)
            .await
            .unwrap();
    if let Some((_, group)) = group {
        assert!(
            group.eq_ignore_ascii_case("MLKEM768"),
            "negotiated group {group}"
        );
    }
    connection.close().await.unwrap();

    DB::register_connection("mysql_pq_fixture", &url).unwrap();
    DB::using("mysql_pq_fixture", || async {
        let rows = DB::select(TLS_STATE, &[])?;
        assert_eq!(rows[0]["Value"], "TLSv1.3");
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection("mysql_pq_fixture").unwrap();

    let options: MySqlConnectOptions = url.parse().unwrap();
    for (settings, fragments) in [
        (
            options.clone().tls_sni_servername("mismatch.invalid"),
            &["not valid for name", "notvalidforname"][..],
        ),
        (
            options.ssl_ca(wrong_ca),
            &["unknownissuer", "unknown issuer"],
        ),
    ] {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            MySqlConnection::connect_with(&settings),
        )
        .await
        .expect("the fixture must respond");
        let message = match result {
            Ok(_) => panic!("the certificate policy accepted an invalid identity"),
            Err(error) => error.to_string().to_ascii_lowercase(),
        };
        assert!(
            fragments.iter().any(|fragment| message.contains(fragment)),
            "connection failed for the wrong reason: {message}"
        );
    }
}
