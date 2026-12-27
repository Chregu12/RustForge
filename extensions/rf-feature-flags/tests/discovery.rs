use rf_feature_flags::{
    register_feature, resolver_trait, Feature, FeatureFlagResult, FeatureFlags, FeatureResolver,
    FlagScope,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    Arc,
};

mod experiments {
    use super::*;

    #[derive(Default)]
    pub struct Banner;

    #[resolver_trait]
    impl FeatureResolver for Banner {
        fn name(&self) -> &'static str {
            "banner"
        }

        async fn resolve(&self, viewer: FlagScope<'_>) -> FeatureFlagResult<Value> {
            Ok(match viewer {
                FlagScope::Global => json!("guest"),
                FlagScope::Group(id) => json!({"group": id}),
                FlagScope::User(id) => json!({"user": id}),
            })
        }
    }

    register_feature!(Banner);
}

struct Preview {
    calls: Arc<AtomicUsize>,
    temporarily_off: Arc<AtomicBool>,
}

#[resolver_trait]
impl FeatureResolver for Preview {
    fn name(&self) -> &'static str {
        "preview"
    }

    async fn before(&self, _: FlagScope<'_>) -> FeatureFlagResult<Option<Value>> {
        Ok(self.temporarily_off.load(SeqCst).then(|| json!(false)))
    }

    async fn resolve(&self, _: FlagScope<'_>) -> FeatureFlagResult<Value> {
        self.calls.fetch_add(1, SeqCst);
        Ok(json!(true))
    }
}

async fn exercise(store: FeatureFlags) -> FeatureFlagResult<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let disabled = Arc::new(AtomicBool::new(false));
    let features = store.clone().discover()?.define(Preview {
        calls: calls.clone(),
        temporarily_off: disabled.clone(),
    })?;
    assert!(store.defined().is_empty());
    assert!(features.clone().define(experiments::Banner).is_err());
    assert_eq!(features.defined(), vec!["banner", "preview"]);
    Feature::with_store(features, async {
        let user = Feature::for_user("2");
        let group = Feature::for_group("2");
        assert_eq!(Feature::defined()?, ["banner", "preview"]);
        assert_eq!(Feature::all().await?["banner"], json!("guest"));
        assert_eq!(user.value("banner").await?, Some(json!({"user":"2"})));
        assert_eq!(group.value("banner").await?, Some(json!({"group":"2"})));
        assert!(user.all_active(&["preview", "banner"]).await?);
        assert!(user.some_active(&["missing", "banner"]).await?);
        assert!(Feature::inactive("missing").await?);
        assert_eq!(
            user.when("banner", |value| value, || panic!("inactive"))
                .await?,
            json!({"user":"2"})
        );
        disabled.store(true, SeqCst);
        assert!(user.inactive("preview").await?);
        disabled.store(false, SeqCst);
        assert!(user.active("preview").await?);
        assert_eq!(calls.load(SeqCst), 2);
        user.forget("preview").await?;
        assert!(user.active("preview").await?);
        assert_eq!(calls.load(SeqCst), 3);
        Feature::activate("other").await?;
        user.set("local", json!(null)).await?;
        assert_eq!(user.all().await?["local"], Value::Null);
        assert!(!group.all().await?.contains_key("local"));
        assert_eq!(Feature::deactivate_for_everyone("banner").await?, 3);
        assert!(group.inactive("banner").await?);
        assert!(user.inactive("banner").await?);
        assert!(Feature::inactive("banner").await?);
        assert!(Feature::for_user("new").active("banner").await?);
        assert_eq!(
            Feature::activate_for_everyone("banner", json!("sale")).await?,
            4
        );
        assert_eq!(user.value("banner").await?, Some(json!("sale")));
        Feature::purge("banner").await?;
        assert_eq!(group.value("banner").await?, Some(json!({"group": "2"})));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn discover_linked_definitions_and_keep_manual_overrides() -> FeatureFlagResult<()> {
    exercise(FeatureFlags::new()).await
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqlite_discovery_and_bulk_updates() -> FeatureFlagResult<()> {
    use rf_feature_flags::SqliteFlagStorage;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let store = SqliteFlagStorage::new(pool, "discovery").await?;
    exercise(FeatureFlags::with_storage(Arc::new(store))).await
}

#[cfg(feature = "storage-postgres")]
#[tokio::test]
#[ignore = "needs RF_FEATURE_FLAGS_TEST_POSTGRES_URL on disposable PostgreSQL"]
async fn postgres_discovery_and_bulk_updates() -> FeatureFlagResult<()> {
    use rf_feature_flags::PostgresFlagStorage;
    let url = std::env::var("RF_FEATURE_FLAGS_TEST_POSTGRES_URL").unwrap();
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let sequence: i64 = sqlx::query_scalar("SELECT txid_current()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let store = PostgresFlagStorage::new(pool, format!("discovery-{sequence}")).await?;
    exercise(FeatureFlags::with_storage(Arc::new(store))).await
}
