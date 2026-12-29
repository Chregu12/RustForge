#![cfg(feature = "sqlite")]

//! This integration binary owns its global DB. No shared test process uses it.
use rf_orm::{facade::DBManager, DB};
use serde_json::json;

#[test]
fn failed_switch_preserves_the_target_and_data() {
    DB::connection(":memory:").unwrap();
    DB::statement("CREATE TABLE marker (id INTEGER); INSERT INTO marker VALUES (42)").unwrap();
    let mut manager = DBManager::new();
    manager
        .statement("CREATE TABLE marker (id INTEGER)")
        .unwrap();

    // An existing directory cannot be opened as a SQLite database.
    let directory = std::env::temp_dir();
    for invalid in [
        directory.to_str().unwrap(),
        "postgres://test:private-value@localhost:bad-port/db",
        "postgresql://test:private-value@localhost:bad-port/db",
        "mysql://test:private-value@localhost/db",
        " ",
    ] {
        let error = DB::connection(invalid).unwrap_err();
        assert!(!error.contains("private-value"));
        assert_eq!(DB::connection_name(), ":memory:");
        assert_eq!(
            DB::select("SELECT id FROM marker", &[]).unwrap(),
            vec![json!({"id": 42})]
        );
        assert!(manager.try_set_connection(invalid.into()).is_err());
        assert_eq!(manager.connection_name(), "default");
        assert!(manager.select("SELECT id FROM marker", &[]).is_ok());
    }
    DB::connection("default").unwrap();
    assert_eq!(DB::connection_name(), "default");
    assert!(DB::select("SELECT id FROM marker", &[]).is_err());
}
