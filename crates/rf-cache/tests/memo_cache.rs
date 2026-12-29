use rf_cache::{with_memo_scope, with_memo_scope_sync, Cache as AsyncCache, CacheFacade as Cache};

#[tokio::test]
async fn keeps_hits_and_misses_for_only_one_execution() {
    let key = "memo-lifetime";
    Cache::forget(key).unwrap();
    assert!(Cache::memo().is_err());

    let escaped = with_memo_scope(async {
        let first = Cache::memo().unwrap();
        assert_eq!(first.get::<u128>(key).unwrap(), None);
        Cache::put(key, u128::MAX, 60).unwrap();
        let second = Cache::memo_async().unwrap();
        assert_eq!(second.get::<u128>(key).await.unwrap(), None);
        assert!(!first.has(key).unwrap());

        // Tokio child tasks do not inherit memo state.
        let clone = first.clone();
        assert!(tokio::spawn(
            async move { Cache::memo().is_err() && clone.get::<u128>(key).is_err() }
        )
        .await
        .unwrap());

        with_memo_scope(async {
            assert!(first.get::<u128>(key).is_err());
            let nested = Cache::memo_async().unwrap();
            assert_eq!(nested.get::<u128>(key).await.unwrap(), Some(u128::MAX));
            Cache::put(key, 42u128, 60).unwrap();
            assert_eq!(nested.get::<u128>(key).await.unwrap(), Some(u128::MAX));
        })
        .await;

        assert_eq!(first.get::<u128>(key).unwrap(), None);
        first
    })
    .await;

    assert!(escaped.get::<u128>(key).is_err());
    with_memo_scope(async {
        let fresh = Cache::memo_async().unwrap();
        assert_eq!(fresh.get::<u128>(key).await.unwrap(), Some(42));
    })
    .await;
    Cache::forget(key).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requests_never_share_their_memo() {
    let key = "memo-overlapping-requests";
    let (read, first_read) = tokio::sync::oneshot::channel();
    let (changed, second_read) = tokio::sync::oneshot::channel();
    Cache::put(key, "first", 60).unwrap();
    let a = tokio::spawn(with_memo_scope(async move {
        let cache = Cache::memo_async().unwrap();
        assert_eq!(
            cache.get::<String>(key).await.unwrap().as_deref(),
            Some("first")
        );
        read.send(()).unwrap();
        second_read.await.unwrap();
        assert_eq!(
            cache.get::<String>(key).await.unwrap().as_deref(),
            Some("first")
        );
    }));
    let b = tokio::spawn(with_memo_scope(async move {
        first_read.await.unwrap();
        Cache::put(key, "second", 60).unwrap();
        assert_eq!(
            Cache::memo()
                .unwrap()
                .get::<String>(key)
                .unwrap()
                .as_deref(),
            Some("second")
        );
        changed.send(()).unwrap();
    }));
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        a.await.unwrap();
        b.await.unwrap();
    })
    .await
    .unwrap();
    Cache::forget(key).unwrap();
}

#[test]
fn sync_mutations_invalidate_without_caching_the_mutation_result() {
    let key = "memo-sync-mutation";
    let isolated = "memo-unrelated";
    Cache::put(key, 1i64, 60).unwrap();
    Cache::put(isolated, 9i64, 60).unwrap();
    with_memo_scope_sync(|| {
        let memo = Cache::memo().unwrap();
        assert_eq!(memo.get::<i64>(key).unwrap(), Some(1));
        assert_eq!(memo.get::<i64>(isolated).unwrap(), Some(9));
        memo.put(key, 2i64, 60).unwrap();
        Cache::put(key, 3i64, 60).unwrap();
        // The mutator leaves the slot cold, exactly like Laravel's memo.
        assert_eq!(memo.get::<i64>(key).unwrap(), Some(3));
        assert!(!memo.add(key, 99i64, 60).unwrap());
        Cache::put(key, 4i64, 60).unwrap();
        assert_eq!(memo.get::<i64>(key).unwrap(), Some(4));
        assert_eq!(memo.increment(key, 5).unwrap(), 9);
        assert_eq!(memo.get::<i64>(key).unwrap(), Some(9));
        assert!(memo.touch(key, 60).unwrap());
        Cache::put(key, 21i64, 60).unwrap();
        assert_eq!(memo.pull::<i64>(key).unwrap(), Some(21));
        assert!(!memo.has(key).unwrap());
        assert_eq!(
            memo.remember(key, 60, || {
                // User code reenters the same memo. No lock spans the factory.
                assert!(!memo.has(key)?);
                Ok(17i64)
            })
            .unwrap(),
            17
        );
        assert_eq!(memo.get::<i64>(key).unwrap(), Some(17));
        Cache::put(isolated, 30i64, 60).unwrap();
        assert_eq!(memo.get::<i64>(isolated).unwrap(), Some(9));
        memo.forget(key).unwrap();
        assert_eq!(memo.get::<i64>(key).unwrap(), None);
    });
    Cache::forget(isolated).unwrap();
}

#[tokio::test]
async fn async_mutations_share_invalidation_and_allow_reentrant_callbacks() {
    let key = "memo-async-mutation";
    Cache::forget(key).unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        with_memo_scope(async {
            let asynchronous = Cache::memo_async().unwrap();
            let blocking = Cache::memo().unwrap();
            assert!(!blocking.has(key).unwrap());
            let value = asynchronous
                .remember(key, std::time::Duration::from_secs(60), || async {
                    assert_eq!(asynchronous.get::<i64>(key).await?, None);
                    assert!(!blocking.has(key)?);
                    Ok(19i64)
                })
                .await
                .unwrap();
            assert_eq!(value, 19);
            assert_eq!(blocking.get::<i64>(key).unwrap(), Some(19));
            asynchronous
                .set(key, &29i64, std::time::Duration::from_secs(60))
                .await
                .unwrap();
            assert_eq!(blocking.get::<i64>(key).unwrap(), Some(29));
            asynchronous.delete(key).await.unwrap();
            assert!(!blocking.has(key).unwrap());
        }),
    )
    .await
    .unwrap();
}
