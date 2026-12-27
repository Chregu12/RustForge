use rf_providers::{async_trait, Application, Container, Result, ServiceProvider};
use std::any::TypeId;
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};

struct Lazy {
    starts: Arc<AtomicUsize>,
    fail_first: bool,
}

#[async_trait]
impl ServiceProvider for Lazy {
    fn provides(&self) -> Vec<&'static str> {
        vec!["ready"]
    }
    fn provides_types(&self) -> Vec<TypeId> {
        vec![TypeId::of::<usize>(), TypeId::of::<String>()]
    }

    async fn register(&self, app: &mut Application) -> Result<()> {
        self.starts.fetch_add(1, SeqCst);
        tokio::task::yield_now().await;
        let eager = app.container().make_type::<u16>().await.unwrap();
        app.container()
            .singleton_type(move || *eager as usize)
            .await;
        app.container()
            .scoped_type(|| String::from("request"))
            .await;
        app.singleton("ready", || Box::new(true)).await;
        Ok(())
    }

    async fn boot(&self, _: &Application) -> Result<()> {
        if self.fail_first && self.starts.load(SeqCst) == 1 {
            anyhow::bail!("simulated boot failure")
        }
        Ok(())
    }
}

struct Eager(Arc<AtomicUsize>);

#[async_trait]
impl ServiceProvider for Eager {
    async fn register(&self, app: &mut Application) -> Result<()> {
        self.0.fetch_add(1, SeqCst);
        app.container().singleton_type(|| 42u16).await;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lazy_initialization_is_shared_and_scoped_values_are_isolated() {
    let starts = Arc::new(AtomicUsize::new(0));
    let eager = Arc::new(AtomicUsize::new(0));
    let app = Application::new()
        .provider(Lazy {
            starts: starts.clone(),
            fail_first: false,
        })
        .provider(Eager(eager.clone()))
        .boot()
        .await
        .unwrap();
    assert!(app.container().has("ready").await);
    assert!(app.container().has_type::<usize>().await);
    assert_eq!(starts.load(SeqCst), 0);
    let mut handles = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let scope = app.container().new_scope().await;
        handles.spawn(async move {
            let shared = scope.try_make_type::<usize>().await.unwrap().unwrap();
            let owned = scope.make_type::<String>().await.unwrap();
            assert!(Arc::ptr_eq(
                &owned,
                &scope.make_type::<String>().await.unwrap()
            ));
            assert_eq!(
                scope.make("ready").await.unwrap().downcast_ref(),
                Some(&true)
            );
            (shared, owned)
        });
    }
    let mut values = Vec::new();
    while let Some(value) = handles.join_next().await {
        values.push(value.unwrap());
    }
    for pair in values.windows(2) {
        assert_eq!(*pair[0].0, 42);
        assert!(Arc::ptr_eq(&pair[0].0, &pair[1].0));
        assert!(!Arc::ptr_eq(&pair[0].1, &pair[1].1));
    }
    assert_eq!(starts.load(SeqCst), 1);
    assert_eq!(eager.load(SeqCst), 1);
    let app = app.boot().await.unwrap();
    assert_eq!(eager.load(SeqCst), 1);
    let app = app.provider(Eager(eager.clone()));
    assert!(!app.is_booted());
    assert!(app.boot().await.unwrap().is_booted());
    assert_eq!(eager.load(SeqCst), 2);
}

#[tokio::test]
async fn deferred_failures_do_not_publish_partial_services_or_replace_overrides() {
    let starts = Arc::new(AtomicUsize::new(0));
    let app = Application::new()
        .provider(Eager(Arc::default()))
        .provider(Lazy {
            starts: starts.clone(),
            fail_first: true,
        })
        .boot()
        .await
        .unwrap();
    let scope = app.container().new_scope().await;
    scope.singleton_type(|| 999usize).await;
    assert!(scope.try_make("ready").await.is_err());
    assert_eq!(starts.load(SeqCst), 1);
    assert!(scope.try_make("ready").await.unwrap().is_some());
    assert_eq!(starts.load(SeqCst), 2);
    assert_eq!(*scope.make_type::<usize>().await.unwrap(), 999);
    assert_eq!(*app.container().make_type::<usize>().await.unwrap(), 42);
}

#[tokio::test]
async fn duplicate_declarations_are_rejected_and_latest_binding_wins() {
    let duplicate = Application::new()
        .provider(Lazy {
            starts: Arc::default(),
            fail_first: false,
        })
        .provider(Lazy {
            starts: Arc::default(),
            fail_first: false,
        });
    assert!(duplicate.boot().await.is_err());
    let container = Container::new();
    container.singleton_type(|| 1usize).await;
    container.bind_type(|| 2usize).await;
    let first = container.make_type::<usize>().await.unwrap();
    assert_eq!(*first, 2);
    assert!(!Arc::ptr_eq(
        &first,
        &container.make_type::<usize>().await.unwrap()
    ));
    container.singleton("key", || Box::new(3usize)).await;
    container.scoped("key", || Box::new(4usize)).await;
    let first = container.make("key").await.unwrap();
    assert_eq!(first.downcast_ref(), Some(&4usize));
    assert!(Arc::ptr_eq(&first, &container.make("key").await.unwrap()));
    assert!(!Arc::ptr_eq(
        &first,
        &container.new_scope().await.make("key").await.unwrap()
    ));
}

async fn register_macro(app: &mut Application) -> Result<()> {
    app.singleton("macro", || Box::new(1u8)).await;
    Ok(())
}

rf_providers::service_provider!(MacroProvider,register:register_macro);

#[tokio::test]
async fn provider_macro_boots_in_a_consumer() {
    let app = Application::new()
        .provider(MacroProvider)
        .boot()
        .await
        .unwrap();
    assert!(app.container().has("macro").await);
}
