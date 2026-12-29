use rf_providers::{inject, Container, Lifetime, Result};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};

trait Disk: Send + Sync {
    fn root(&self) -> &'static str;
}
struct Directory(&'static str);

impl Disk for Directory {
    fn root(&self) -> &'static str {
        self.0
    }
}

struct Report {
    disk: Arc<dyn Disk>,
    limit: Arc<usize>,
}

inject!(Report { limit: usize } contracts { disk: dyn Disk });

struct Avatar;
#[tokio::test]
async fn constructor_prefers_contextual_contract_then_registered_instance() -> Result<()> {
    let root = Container::new();
    assert!(root.construct::<Report>().await.is_err());
    root.instance(64usize).await;
    root.bind_contract::<dyn Disk>(Lifetime::Singleton, || Arc::new(Directory("shared")))
        .await;
    root.bind_for::<Report, dyn Disk>(Lifetime::Scoped, || Arc::new(Directory("reports")))
        .await;
    let scoped = root.new_scope().await;
    let report = scoped.construct::<Report>().await?;
    assert_eq!(report.disk.root(), "reports");
    assert_eq!(*report.limit, 64);
    assert!(Arc::ptr_eq(
        &report.disk,
        &scoped.make_for::<Report, dyn Disk>().await?
    ));
    assert!(!Arc::ptr_eq(
        &report.disk,
        &root.make_for::<Report, dyn Disk>().await?
    ));
    let default = root.contract::<dyn Disk>().await?;
    assert!(Arc::ptr_eq(
        &default,
        &scoped.make_for::<Avatar, dyn Disk>().await?
    ));

    let override_report = scoped
        .instance(Report {
            disk: default,
            limit: Arc::new(7),
        })
        .await;
    assert!(
        scoped
            .call(|resolved: Arc<Report>| Arc::ptr_eq(&resolved, &override_report))
            .await?
    );
    assert_eq!(root.construct::<Report>().await?.disk.root(), "reports");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn bind_if_is_atomic_and_a_singleton_is_constructed_only_once() -> Result<()> {
    let root = Container::new();
    let constructed = Arc::new(AtomicUsize::new(0));
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..32usize {
        let counter = constructed.clone();
        let app = root.clone();
        tasks.spawn(async move {
            app.bind_if(Lifetime::Singleton, move || {
                counter.fetch_add(1, SeqCst);
                i
            })
            .await
            .then_some(i)
        });
    }
    let mut winners = vec![];
    while let Some(outcome) = tasks.join_next().await {
        if let Some(index) = outcome? {
            winners.push(index);
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(constructed.load(SeqCst), 0);
    let scoped = root.new_scope().await;
    let left = scoped.require::<usize>().await?;
    assert_eq!(*left, winners[0]);
    assert!(Arc::ptr_eq(&left, &root.require::<usize>().await?));
    assert_eq!(constructed.load(SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn decorators_keep_lifetimes_and_events_are_scoped() -> Result<()> {
    let app = Container::new();
    let resolved = Arc::new(AtomicUsize::new(0));
    let changed = Arc::new(AtomicUsize::new(0));
    let counter = resolved.clone();
    app.resolving::<u64>(move |value| {
        assert!(*value > 0);
        counter.fetch_add(1, SeqCst);
    })
    .await;
    let counter = changed.clone();
    app.rebinding::<u64>(move || {
        counter.fetch_add(1, SeqCst);
    })
    .await;
    assert!(app.extend::<u64>(|v| *v + 1).await.is_err());
    app.instance(3u64).await;
    app.extend::<u64>(|v| *v + 7).await?;
    app.extend::<u64>(|v| *v * 2).await?;
    let request = app.new_scope().await;
    assert_eq!(changed.load(SeqCst), 2);
    let first = app.require::<u64>().await?;
    assert_eq!(*first, 20);
    assert!(Arc::ptr_eq(&first, &request.require::<u64>().await?));
    request.instance(5u64).await;
    assert_eq!(*request.require::<u64>().await?, 5);
    assert_eq!(changed.load(SeqCst), 3);
    assert_eq!(resolved.load(SeqCst), 3);
    assert_eq!(*app.require::<u64>().await?, 20);

    app.scoped_type(|| 4u8).await;
    app.extend::<u8>(|value| *value * 2).await?;
    let a = app.require::<u8>().await?;
    assert_eq!(*a, 8);
    assert!(Arc::ptr_eq(&a, &app.require::<u8>().await?));
    assert!(!Arc::ptr_eq(
        &a,
        &app.new_scope().await.require::<u8>().await?
    ));
    app.bind_type(|| 6i16).await;
    app.extend::<i16>(|v| *v + 1).await?;
    assert!(!Arc::ptr_eq(
        &app.require::<i16>().await?,
        &app.require::<i16>().await?
    ));
    Ok(())
}

#[tokio::test]
async fn tagged_services_resolve_in_order_and_missing_entries_are_errors() -> Result<()> {
    let app = Container::new();
    app.tag("reports", ["activity", "billing", "activity"])
        .await;
    app.scoped("activity", || Box::new(4usize)).await;
    assert!(app.tagged("reports").await.is_err());
    app.bind("billing", || Box::new(8usize)).await;
    let request = app.new_scope().await;
    let values = request.tagged("reports").await?;
    assert_eq!(values.len(), 2);
    assert_eq!(values[0].downcast_ref(), Some(&4usize));
    assert_eq!(values[1].downcast_ref(), Some(&8usize));
    assert!(Arc::ptr_eq(
        &values[0],
        &request.try_make("activity").await?.unwrap()
    ));
    assert!(request.tagged("missing").await?.is_empty());
    app.tag("reports", ["additional"]).await;
    assert!(app.tagged("reports").await.is_err());
    assert_eq!(request.tagged("reports").await?.len(), 2);
    Ok(())
}
