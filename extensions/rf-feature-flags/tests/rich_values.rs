use rf_feature_flags::{FeatureFlagResult, FlagStorage};
use rf_feature_flags::{FeatureFlags, FlagConfig, FlagScope, MemoryStorage};
use serde_json::{json, Value};
use std::sync::Arc;

const FLAG: &str = "purchase";
#[cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]
const NAMESPACE: &str = "flags-test";

async fn seed(first: &FeatureFlags, second: &FeatureFlags) {
    assert_eq!(first.value(FLAG, FlagScope::Global).await.unwrap(), None);
    first
        .set_config(
            FlagConfig::new(FLAG)
                .for_users(vec!["legacy".to_owned()])
                .for_groups(vec!["beta".to_owned()]),
        )
        .await
        .unwrap();
    assert!(second.is_enabled_for_user(FLAG, "legacy").await.unwrap());
    assert!(!second
        .is_enabled_for_percentage(FLAG, "legacy")
        .await
        .unwrap());
    assert!(first.is_enabled_for_group(FLAG, "beta").await.unwrap());

    let variant =
        json!({"width": 0, "label": "🦀", "variants": ["A", null, false], "long": u64::MAX});
    first
        .set_value(FLAG, FlagScope::Global, variant.clone())
        .await
        .unwrap();
    let (user, group, empty_user, empty_group) = tokio::join!(
        first.set_value(FLAG, FlagScope::User("cohort:x"), json!(false)),
        second.set_value(FLAG, FlagScope::Group("cohort:x"), json!(0)),
        first.set_value(FLAG, FlagScope::User(""), Value::Null),
        second.set_value(FLAG, FlagScope::Group(""), json!("")),
    );
    user.unwrap();
    group.unwrap();
    empty_user.unwrap();
    empty_group.unwrap();

    assert_eq!(
        second
            .value(FLAG, FlagScope::User("missing"))
            .await
            .unwrap(),
        Some(variant)
    );
    assert!(!second.is_enabled_for_user(FLAG, "cohort:x").await.unwrap());
    assert!(second.is_enabled_for_group(FLAG, "cohort:x").await.unwrap());
    assert!(second.is_enabled_for_user(FLAG, "").await.unwrap());

    let scope = FlagScope::User("race");
    let barrier = tokio::sync::Barrier::new(2);
    let (one, two) = tokio::join!(
        async {
            barrier.wait().await;
            first
                .resolve_value(FLAG, scope, json!({"candidate": 1}))
                .await
        },
        async {
            barrier.wait().await;
            second
                .resolve_value(FLAG, scope, json!({"candidate": 2}))
                .await
        },
    );
    let winner = one.unwrap();
    assert_eq!(winner, two.unwrap());
    assert!(winner == json!({"candidate": 1}) || winner == json!({"candidate": 2}));
    assert_eq!(second.value(FLAG, scope).await.unwrap(), Some(winner));
    let null_scope = FlagScope::User("known-null");
    assert_eq!(
        first
            .resolve_value(FLAG, null_scope, Value::Null)
            .await
            .unwrap(),
        Value::Null
    );
    assert_eq!(
        second
            .resolve_value(FLAG, null_scope, json!(true))
            .await
            .unwrap(),
        Value::Null
    );
}

async fn after_reopen(flags: &FeatureFlags, tenant: &FeatureFlags) {
    assert_eq!(
        flags
            .value(FLAG, FlagScope::User("cohort:x"))
            .await
            .unwrap(),
        Some(json!(false))
    );
    assert_eq!(
        flags
            .value(FLAG, FlagScope::Group("cohort:x"))
            .await
            .unwrap(),
        Some(json!(0))
    );
    assert_eq!(
        flags.value(FLAG, FlagScope::User("")).await.unwrap(),
        Some(Value::Null)
    );
    assert_eq!(
        flags.value(FLAG, FlagScope::Group("")).await.unwrap(),
        Some(json!(""))
    );
    assert_eq!(tenant.value(FLAG, FlagScope::Global).await.unwrap(), None);

    // A rich default is cleared by disable, while scoped assignments and
    // existing group/user targeting remain intact.
    flags.disable(FLAG).await.unwrap();
    assert_eq!(
        flags.value(FLAG, FlagScope::Global).await.unwrap(),
        Some(json!(false))
    );
    assert!(flags.is_enabled_for_user(FLAG, "legacy").await.unwrap());
    assert!(flags.is_enabled_for_group(FLAG, "beta").await.unwrap());
    assert!(flags.is_enabled_for_group(FLAG, "cohort:x").await.unwrap());

    flags
        .set_value(FLAG, FlagScope::Global, json!(false))
        .await
        .unwrap();
    flags.enable(FLAG).await.unwrap();
    assert!(flags.is_enabled(FLAG).await.unwrap());
    assert!(!flags.is_enabled_for_user(FLAG, "cohort:x").await.unwrap());
    flags
        .forget_value(FLAG, FlagScope::User("cohort:x"))
        .await
        .unwrap();
    assert!(flags.is_enabled_for_user(FLAG, "cohort:x").await.unwrap());
    let config = flags.get_config(FLAG).await.unwrap().unwrap();
    assert!(config.user_ids.is_empty() && config.groups.is_empty());

    tenant
        .set_value(FLAG, FlagScope::User(""), json!([3, 7]))
        .await
        .unwrap();
    flags.delete(FLAG).await.unwrap();
    assert!(flags.get_config(FLAG).await.unwrap().is_none());
    assert_eq!(flags.value(FLAG, FlagScope::User("")).await.unwrap(), None);
    assert_eq!(
        flags
            .value(FLAG, FlagScope::Group("cohort:x"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        flags.value(FLAG, FlagScope::User("race")).await.unwrap(),
        None
    );
    assert_eq!(
        tenant.value(FLAG, FlagScope::User("")).await.unwrap(),
        Some(json!([3, 7]))
    );
    flags.enable(FLAG).await.unwrap();
    assert_eq!(
        flags.value(FLAG, FlagScope::User("")).await.unwrap(),
        Some(json!(true))
    );
    assert_eq!(
        flags
            .value(FLAG, FlagScope::Group("cohort:x"))
            .await
            .unwrap(),
        Some(json!(true))
    );
}

// This intentionally implements only the pre-existing required methods.
struct LegacyStorage(MemoryStorage);

#[async_trait::async_trait]
impl FlagStorage for LegacyStorage {
    async fn get(&self, name: &str) -> FeatureFlagResult<Option<FlagConfig>> {
        self.0.get(name).await
    }
    async fn set(&self, config: FlagConfig) -> FeatureFlagResult<()> {
        self.0.set(config).await
    }
    async fn delete(&self, name: &str) -> FeatureFlagResult<()> {
        self.0.delete(name).await
    }
    async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>> {
        self.0.list().await
    }
}

#[tokio::test]
async fn legacy_custom_store_keeps_its_boolean_api() {
    let flags = FeatureFlags::with_storage(Arc::new(LegacyStorage(MemoryStorage::new())));
    flags.enable("legacy").await.unwrap();
    assert!(flags.is_enabled("legacy").await.unwrap());
    assert!(flags
        .set_value("legacy", FlagScope::Global, json!(false))
        .await
        .is_err());
    assert!(flags.is_enabled("legacy").await.unwrap());
    flags.disable("legacy").await.unwrap();
    assert!(!flags.is_enabled("legacy").await.unwrap());
}

#[tokio::test]
async fn memory_rich_values_are_scoped_and_concurrent_first_writes_agree() {
    let store = Arc::new(MemoryStorage::new());
    let first = FeatureFlags::with_storage(store.clone());
    let second = FeatureFlags::with_storage(store);
    seed(&first, &second).await;
    after_reopen(&first, &FeatureFlags::new()).await;
}

#[cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]
const OLD_SCHEMA: &str = "CREATE TABLE rf_feature_flags (
    namespace TEXT NOT NULL,
    name TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    percentage DOUBLE PRECISION,
    user_ids_json TEXT NOT NULL,
    groups_json TEXT NOT NULL,
    PRIMARY KEY (namespace, name)
)";

#[cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]
const OLD_FLAG: &str = "INSERT INTO rf_feature_flags VALUES
    ('flags-test', 'legacy-flag', TRUE, 25.5, '[\"old-user\"]', '[\"old-group\"]')";

#[cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]
async fn check_old_flag(storage: Arc<dyn FlagStorage>) {
    let flags = FeatureFlags::with_storage(storage);
    let legacy = flags.get_config("legacy-flag").await.unwrap().unwrap();
    assert_eq!(legacy.percentage, Some(25.5));
    assert_eq!(legacy.user_ids, ["old-user"]);
    assert_eq!(legacy.groups, ["old-group"]);
    assert_eq!(
        flags.value("legacy-flag", FlagScope::Global).await.unwrap(),
        Some(json!(true))
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqlite_rich_values_migrate_and_persist_across_pools() {
    use rf_feature_flags::SqliteFlagStorage;
    use sqlx::{
        sqlite::{SqliteConnectOptions, SqliteJournalMode},
        SqlitePool,
    };
    use std::time::Duration;

    let work = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(work.path().join("rich.sqlite3"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let a = SqlitePool::connect_with(options.clone()).await.unwrap();
    let b = SqlitePool::connect_with(options.clone()).await.unwrap();
    sqlx::query(OLD_SCHEMA).execute(&a).await.unwrap();
    sqlx::query(OLD_FLAG).execute(&a).await.unwrap();
    let (first, second) = tokio::try_join!(
        SqliteFlagStorage::new(a.clone(), NAMESPACE),
        SqliteFlagStorage::new(b.clone(), NAMESPACE),
    )
    .unwrap();
    let first = Arc::new(first);
    check_old_flag(first.clone()).await;
    seed(
        &FeatureFlags::with_storage(first),
        &FeatureFlags::with_storage(Arc::new(second)),
    )
    .await;
    a.close().await;
    b.close().await;

    let pool = SqlitePool::connect_with(options).await.unwrap();
    let restarted = Arc::new(
        SqliteFlagStorage::new(pool.clone(), NAMESPACE)
            .await
            .unwrap(),
    );
    let other = Arc::new(
        SqliteFlagStorage::new(pool.clone(), "other-tenant")
            .await
            .unwrap(),
    );
    check_old_flag(restarted.clone()).await;
    after_reopen(
        &FeatureFlags::with_storage(restarted),
        &FeatureFlags::with_storage(other),
    )
    .await;
    pool.close().await;
}

#[cfg(feature = "storage-postgres")]
#[tokio::test]
#[ignore = "requires RF_FEATURE_FLAGS_TEST_POSTGRES_URL with a disposable PostgreSQL"]
async fn postgres_rich_values_migrate_and_persist_across_pools_required() {
    use rf_feature_flags::PostgresFlagStorage;
    use sqlx::{postgres::PgConnectOptions, AssertSqlSafe, PgPool};

    let url = std::env::var("RF_FEATURE_FLAGS_TEST_POSTGRES_URL")
        .expect("provide a disposable PostgreSQL database");
    let options: PgConnectOptions = url.parse().unwrap();
    let admin = PgPool::connect_with(options.clone()).await.unwrap();
    let xid: i64 = sqlx::query_scalar("SELECT txid_current()")
        .fetch_one(&admin)
        .await
        .unwrap();
    let schema = format!("rf_flag_values_{xid}");
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let options = options.options([("search_path", schema.as_str())]);
    let a = PgPool::connect_with(options.clone()).await.unwrap();
    let b = PgPool::connect_with(options.clone()).await.unwrap();
    sqlx::query(OLD_SCHEMA).execute(&a).await.unwrap();
    sqlx::query(OLD_FLAG).execute(&a).await.unwrap();
    let (first, second) = tokio::try_join!(
        PostgresFlagStorage::new(a.clone(), NAMESPACE),
        PostgresFlagStorage::new(b.clone(), NAMESPACE),
    )
    .unwrap();
    let first = Arc::new(first);
    check_old_flag(first.clone()).await;
    seed(
        &FeatureFlags::with_storage(first),
        &FeatureFlags::with_storage(Arc::new(second)),
    )
    .await;
    a.close().await;
    b.close().await;

    let pool = PgPool::connect_with(options).await.unwrap();
    let restarted = Arc::new(
        PostgresFlagStorage::new(pool.clone(), NAMESPACE)
            .await
            .unwrap(),
    );
    let other = Arc::new(
        PostgresFlagStorage::new(pool.clone(), "other-tenant")
            .await
            .unwrap(),
    );
    check_old_flag(restarted.clone()).await;
    after_reopen(
        &FeatureFlags::with_storage(restarted),
        &FeatureFlags::with_storage(other),
    )
    .await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
