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

#[test]
fn validation_and_query_builders() {
    let _: ValidatedData = Validator::new(Default::default()).validate();
    let query: QueryBuilder = DB::table("users").where_eq("id", 1);
    assert_eq!(query.table_name(), "users");
    let _: std::sync::Arc<dyn Queue> = std::sync::Arc::new(TransactionalQueue);
}

#[cfg(feature = "sqlite")]
#[test]
fn db_and_lazy_reads_are_synchronous() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE posts (id INTEGER PRIMARY KEY)");
    DB::statement("INSERT INTO posts (id) VALUES (2), (1)");
    DB::begin_transaction();
    DB::table("posts").insert(serde_json::json!({"id": 3}));
    assert_eq!(DB::table("posts").count(), 3);
    DB::rollback();
    let rows = DB::table("posts").orderByAsc("id").get();
    assert_eq!(rows.len(), 2);
    DB::transaction(|| {
        DB::table("posts").insert(serde_json::json!({"id": 3}));
    });
    assert_eq!(DB::table("posts").count(), 3);
    assert!(std::panic::catch_unwind(|| {
        DB::write_transaction(|| {
            DB::table("posts").delete();
            Err::<(), _>(String::from("rollback"))
        });
    })
    .is_err());
    assert_eq!(DB::table("posts").count(), 3);
    DB::table("posts").where_eq("id", 3).delete();
    let mut lazy = DB::table("posts").orderByAsc("id").lazy(1);
    assert_eq!(lazy.try_next(), Some(rows[0].clone()));
    assert_eq!(lazy.try_collect(), rows[1..]);
}

#[cfg(feature = "artifacts")]
#[test]
fn artifact_facades_use_the_script_variants() {
    let _: fn(&str) -> std::path::PathBuf = |path| Crypt::decrypt(path);
    let _: fn(&str) -> std::path::PathBuf = |path| Artifact::encrypt(path);
}

#[test]
fn tagged_cache_returns_values_directly() {
    let tagged = Cache::tags(&["script-sync"]);
    tagged.set("item", &42u32, Duration::from_secs(30));
    assert_eq!(tagged.get::<u32>("item"), Some(42));
    tagged.flush();
    assert_eq!(tagged.get::<u32>("item"), None);
}

#[derive(serde::Serialize, serde::Deserialize, QueueJob)]
#[serde(crate = "serde")]
struct ScriptJob(u32);

#[rf_queue::async_trait::async_trait]
impl JobHandler for ScriptJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Cache::put("script-job", self.0, 60);
        Ok(())
    }
}

#[test]
fn dispatch_and_work_without_a_runtime() {
    let queue = MemoryQueue::new();
    assert_eq!(queue.size("default"), 0);
    Jobs::set_queue(std::sync::Arc::new(queue.clone()));
    let id: String = Jobs::dispatch(ScriptJob(7));
    assert!(!id.is_empty());
    assert_eq!(queue.size("default"), 1);
    let worker = Worker::new(Jobs::queue()).register::<ScriptJob>();
    assert!(worker.work_once());
    assert_eq!(Cache::pull::<u32>("script-job"), Some(7));
    assert!(!worker.work_once());
    Jobs::dispatch(ScriptJob(17));
    assert_eq!(QueueFacade::new(Jobs::queue()).size("default"), 1);
    let worker = Worker::new(Jobs::queue()).handle(|job: ScriptJob| {
        Cache::put("script-sync-handler", job.0, 60);
    });
    assert!(worker.work_once());
    assert_eq!(Cache::pull::<u32>("script-sync-handler"), Some(17));
}

#[cfg(feature = "redis-cache")]
#[test]
fn redis_script_calls_have_synchronous_types() {
    let _: fn(&str) -> RedisCache = |url| Cache::redis(url, "script");
    let _: fn(&RedisCache) -> Option<u32> = |client| client.get("key");
    let _: fn(&RedisCache) -> Option<u32> = |client| client.tags(&["tag"]).get("key");
}

#[test]
fn scripts_accept_plain_cache_callbacks_and_reuse_the_value() {
    let n: u32 = Cache::remember_forever("script-counter", || 7);
    assert_eq!(n, 7);
    assert_eq!(Cache::remember("script-counter", 30, || 8u32), 7);
    Cache::forget("script-counter");
}

#[test]
fn jwt_round_trip_and_regular_middleware_conversion() {
    let manager = JwtManager::new(&"x".repeat(64));
    let claims = Claims::new(42, "test@example.test".into(), vec![], 1);
    let token: String = manager.generate_token(&claims);
    assert_eq!(manager.validate_token(&token), claims);
    let _: rf::JwtManager = manager.into_inner();
}
