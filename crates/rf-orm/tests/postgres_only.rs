#![cfg(not(feature = "sqlite"))]

use rf_orm::{DBManager, DatabaseConfig, DatabaseManager, DB};

#[test]
fn postgres_only_facade_requires_an_explicit_postgres_connection() {
    assert_eq!(DB::connection_name(), "");
    assert!(DB::select("SELECT 1", &[])
        .unwrap_err()
        .contains("database is not configured"));
    assert!(DB::transaction(|| -> Result<(), String> {
        panic!("an unconfigured transaction must not run")
    })
    .unwrap_err()
    .contains("database is not configured"));

    let mut manager = DBManager::new();
    assert_eq!(manager.connection_name(), "");
    assert!(manager
        .statement("SELECT 1")
        .unwrap_err()
        .contains("database is not configured"));

    for target in [":memory:", "default", "sqlite::memory:", "./local.sqlite"] {
        assert!(DB::connection(target)
            .unwrap_err()
            .contains("SQLite support is disabled"));
        assert!(manager
            .try_set_connection(target.into())
            .unwrap_err()
            .contains("SQLite support is disabled"));
    }
    assert_eq!(DB::connection_name(), "");
    assert_eq!(manager.connection_name(), "");
}

#[tokio::test]
async fn postgres_only_manager_reports_invalid_database_configuration() {
    for (url, expected) in [
        ("", "database is not configured"),
        ("sqlite::memory:", "SQLite support is disabled"),
    ] {
        let result = DatabaseManager::connect(DatabaseConfig {
            url: url.into(),
            ..DatabaseConfig::default()
        })
        .await;
        assert!(result.unwrap_err().to_string().contains(expected));
    }
}
