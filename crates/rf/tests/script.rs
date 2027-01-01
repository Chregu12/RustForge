#![deny(unused_must_use)]
use rf::script::*;

#[test]
fn script_and_regular_facades_share_state_and_keep_optional_values() {
    Cache::put("script-test", "ready", 60);
    assert!(Cache::has("script-test"));
    assert_eq!(
        Cache::get::<String>("script-test").as_deref(),
        Some("ready")
    );
    rf::Cache::forget("script-test").unwrap();
    assert_eq!(Cache::get::<String>("script-test"), None);
    Event::dispatch("script.finished", 1);
    Broadcast::event("events", "finished", serde_json::json!({}));
    let _: jiff::Timestamp = Date::parse("2026-01-01T00:00:00Z");
}

#[test]
fn scoped_auth_and_guard_keep_the_same_user() {
    rf_auth::auth_manager::with_auth_scope_sync(|| {
        Auth::guard("web").login(serde_json::json!({"id": 42}));
        assert_eq!(Auth::id(), Some(42));
        Auth::logout();
        assert!(Auth::guest());
    });
}

#[test]
fn storage_disk_and_mail_chains() {
    let temp = tempfile::tempdir().unwrap();
    Storage::configure_local_disk("script", temp.path());
    let disk: StorageDisk = Storage::disk("script");
    disk.put("example.txt", b"hello".to_vec());
    assert_eq!(disk.get_string("example.txt"), "hello");
    disk.delete("example.txt");
    assert!(!disk.exists("example.txt"));
    Mail::mailbox(temp.path());
    Mail::to("reader@example.org")
        .subject("Test")
        .text("Hello")
        .send();
}

#[test]
fn errors_stop_the_script_but_the_standard_facade_returns_errors() {
    assert!(rf::prelude::Date::parse("invalid").is_err());
    assert!(std::panic::catch_unwind(|| Date::parse("invalid")).is_err());
}

#[tokio::test]
async fn async_results_and_query_builders() {
    let _: ValidatedData = Validator::new(Default::default()).validate().await;
    let query: QueryBuilder = DB::table("users").where_eq("id", 1);
    assert_eq!(query.table_name(), "users");
    let _: std::sync::Arc<dyn Queue> = std::sync::Arc::new(TransactionalQueue);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn db_and_lazy_reads_return_values_without_question_marks() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY)");
    DB::statement("INSERT INTO posts (id) VALUES (2), (1)");
    let rows = DB::table("posts").orderByAsc("id").get().await;
    assert_eq!(rows.len(), 2);
    let mut lazy = DB::table("posts").orderByAsc("id").lazy(1).await;
    assert_eq!(lazy.try_next().await, Some(rows[0].clone()));
    assert_eq!(lazy.try_collect().await, rows[1..]);
}

#[cfg(feature = "artifacts")]
#[test]
fn artifact_facades_use_the_script_variants() {
    let _: fn(&str) -> std::path::PathBuf = |path| Crypt::decrypt(path);
    let _: fn(&str) -> std::path::PathBuf = |path| Artifact::encrypt(path);
}
