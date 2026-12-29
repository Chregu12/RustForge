use rf_feature_flags::{Feature, FeatureFlags};
use serde_json::{json, Value};
use std::{future::pending, time::Duration};

#[tokio::test]
async fn scoped_variants_preserve_identity_and_handle_explicit_false_and_null() {
    assert!(Feature::active("experiment").await.is_err());
    let flags = FeatureFlags::new();
    Feature::with_store(flags.clone(), async {
        let user = Feature::for_user("one");
        let team = Feature::for_group("one");
        assert_eq!(Feature::value("experiment").await.unwrap(), None);
        Feature::activate("experiment").await.unwrap();
        assert!(user.active("experiment").await.unwrap());
        user.deactivate("experiment").await.unwrap();
        assert!(!user.active("experiment").await.unwrap());
        assert!(team.active("experiment").await.unwrap());
        Feature::set("experiment", json!("default")).await.unwrap();
        assert_eq!(
            team.value("experiment").await.unwrap(),
            Some(json!("default"))
        );
        team.set("experiment", Value::Null).await.unwrap();
        assert_eq!(
            team.resolve("experiment", json!("B")).await.unwrap(),
            Value::Null
        );
        assert!(team.active("experiment").await.unwrap());
        assert!(!user.active("experiment").await.unwrap());
        user.forget("experiment").await.unwrap();
        assert_eq!(
            user.value("experiment").await.unwrap(),
            Some(json!("default"))
        );
        Feature::deactivate("experiment").await.unwrap();
        assert!(!user.active("experiment").await.unwrap());
        assert!(team.active("experiment").await.unwrap());
    })
    .await;
    assert!(Feature::store().is_err());
    Feature::with_store(flags, async {
        assert!(Feature::for_group("one")
            .active("experiment")
            .await
            .unwrap());
        Feature::purge("experiment").await.unwrap();
        assert_eq!(
            Feature::for_group("one").value("experiment").await.unwrap(),
            None
        );
    })
    .await;
}

#[tokio::test]
async fn stores_are_isolated_on_one_thread_and_restored_after_nested_cancellation() {
    let check = |value: &'static str| {
        Feature::with_store(FeatureFlags::new(), async move {
            Feature::set("variant", json!(value)).await.unwrap();
            tokio::task::yield_now().await;
            let never = Feature::with_store(FeatureFlags::new(), async {
                assert_eq!(Feature::value("variant").await.unwrap(), None);
                pending::<()>().await;
            });
            assert!(tokio::time::timeout(Duration::from_millis(10), never)
                .await
                .is_err());
            assert_eq!(Feature::value("variant").await.unwrap(), Some(json!(value)));
            assert!(tokio::spawn(async { Feature::store().is_err() })
                .await
                .unwrap());
        })
    };
    tokio::join!(check("A"), check("B"));
    assert!(Feature::store().is_err());
}
