use rf_facades::{Cache, Config, Log, DB};
use rf_logging::{LogChannels, Severity};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn facade_macros_share_real_backends_and_preserve_errors() {
    let db = DB!();
    db.connect(":memory:").unwrap();
    assert_eq!(db.connection(), "sqlite");
    db.statement("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
        .unwrap();
    db.table("notes")
        .insert(json!({"id": 1, "title": "O'Reilly"}))
        .await
        .unwrap();
    let selected = db
        .query("SELECT title FROM notes WHERE id = ?")
        .bind(1)
        .first()
        .await
        .unwrap();
    assert_eq!(selected, Some(json!({"title": "O'Reilly"})));
    assert_eq!(
        db.query("SELECT title FROM notes WHERE id = ?")
            .bind(42)
            .first()
            .await
            .unwrap(),
        None
    );
    assert_eq!(db.table("notes").get().await.unwrap().len(), 1);
    assert!(db.query("SELECT * FROM absent").get().await.is_err());
    assert!(db.table("notes").insert(json!({"id": 2})).await.is_err());

    let cache = Cache!();
    assert_eq!(cache.get("facades-test").await.unwrap(), None);
    cache
        .put("facades-test", "stored".into(), 60)
        .await
        .unwrap();
    assert_eq!(
        rf_cache::facade::Cache::get::<String>("facades-test").unwrap(),
        Some("stored".into())
    );
    cache.forget("facades-test").await.unwrap();
    assert_eq!(cache.get("facades-test").await.unwrap(), None);
    rf_cache::facade::Cache::put("facades-test", 42, 60).unwrap();
    assert!(cache.get("facades-test").await.is_err());

    Config!().set("app.env", "testing".into());
    assert_eq!(Config!().env(), "testing");
    assert_eq!(
        rf_config::Config::get("app.env").as_deref(),
        Some("testing")
    );
    rf_config::Config::set("facades.config", "shared");
    assert_eq!(Config!().get("facades.config").as_deref(), Some("shared"));

    let records = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&records);
    LogChannels::new()
        .channel("test", Severity::Debug, move |record| {
            sink.lock()
                .unwrap()
                .push((record.severity, record.message.clone()));
            Ok(())
        })
        .unwrap()
        .scope(async {
            Log!().set_level(Severity::Warning);
            assert_eq!(Log!().level(), "warning");
            Log!().info("filtered").unwrap();
            Log!().warning("recorded").unwrap();
        })
        .await;
    assert_eq!(
        *records.lock().unwrap(),
        [(Severity::Warning, "recorded".into())]
    );

    LogChannels::new()
        .channel("failed", Severity::Debug, |_| {
            Err(std::io::Error::other("sink failed"))
        })
        .unwrap()
        .scope(async {
            assert_eq!(
                Log!().error("fails").unwrap_err().to_string(),
                "sink failed"
            );
        })
        .await;
}
