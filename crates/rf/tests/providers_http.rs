#![cfg(feature = "providers")]
use axum::{routing::get, Router};
use rf::{
    providers::{async_trait, Application as Services, Container, Result, ServiceProvider},
    App, Application, GlobalRouter, Service,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Barrier};

struct Shared {
    seen: AtomicUsize,
    ready: Barrier,
}
struct RequestId(usize);
struct Missing;

trait Locale: Send + Sync {
    fn name(&self) -> &'static str;
}
struct Swiss;
impl Locale for Swiss {
    fn name(&self) -> &'static str {
        "de-CH"
    }
}

struct Action {
    id: Arc<RequestId>,
    locale: Arc<dyn Locale>,
}
rf::providers::inject!(Action { id: RequestId } contracts { locale: dyn Locale });

struct Provider;

#[async_trait]
impl ServiceProvider for Provider {
    async fn register(&self, app: &mut Services) -> Result<()> {
        let ids = AtomicUsize::new(1);
        app.container()
            .scoped_type(move || RequestId(ids.fetch_add(1, SeqCst)))
            .await;
        app.container()
            .singleton_type(|| Shared {
                seen: AtomicUsize::new(0),
                ready: Barrier::new(2),
            })
            .await;
        app.singleton("region", || Box::new("local")).await;
        app.container().tag("configuration", ["region"]).await;
        app.container()
            .bind_for::<Action, dyn Locale>(rf::providers::Lifetime::Scoped, || Arc::new(Swiss))
            .await;
        Ok(())
    }

    async fn boot(&self, app: &Services) -> Result<()> {
        assert!(app.container().has_type::<Shared>().await);
        Ok(())
    }
}

async fn show(Service(first): Service<RequestId>, shared: Service<Shared>) -> String {
    let action = App::construct::<Action>().await.unwrap();
    assert!(Arc::ptr_eq(&action.id, &first));
    assert!(Arc::ptr_eq(
        &action.locale,
        &App::make_for::<Action, dyn Locale>().await.unwrap()
    ));
    assert_eq!(action.locale.name(), "de-CH");
    assert!(App::contract::<dyn Locale>().await.is_err());
    assert_eq!(
        App::tagged("configuration").await.unwrap()[0].downcast_ref(),
        Some(&"local")
    );
    shared.seen.fetch_add(1, SeqCst);
    shared.ready.wait().await;
    tokio::task::yield_now().await;
    assert_eq!(
        App::named("region").await.unwrap().downcast_ref(),
        Some(&"local")
    );
    assert!(Arc::ptr_eq(
        &first,
        &App::make::<RequestId>().await.unwrap()
    ));
    assert!(Arc::ptr_eq(
        &shared.0,
        &App::make::<Shared>().await.unwrap()
    ));
    assert!(tokio::spawn(async { App::current().is_none() })
        .await
        .unwrap());
    format!("{}-{}", first.0, shared.seen.load(SeqCst))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn facade_and_axum_use_one_container_per_request() {
    let routes = GlobalRouter::new();
    routes.add_get("/facade", show);
    let application = Application::from_routes(&routes)
        .with_providers(Services::new().provider(Provider))
        .await
        .unwrap()
        .merge(Router::new().route("/native", get(show)).route(
            "/missing",
            get(|_: Service<Missing>| async { "handler ran" }),
        ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, application.into_router())
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        let client = rf_tls::http_client_builder()
            .unwrap()
            .no_proxy()
            .build()
            .unwrap();
        let send = |path: &str| client.get(format!("http://{addr}/{path}")).send();
        let (first, second) = tokio::join!(send("facade"), send("native"));
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.status(), 200);
        assert_eq!(second.status(), 200);
        let mut bodies = [first.text().await.unwrap(), second.text().await.unwrap()];
        bodies.sort_unstable();
        assert_eq!(bodies, ["1-2", "2-2"]);
        let missing = send("missing").await.unwrap();
        assert_eq!(missing.status(), 500);
        assert!(!missing.text().await.unwrap().contains("handler ran"));
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
    assert!(App::make::<Shared>().await.is_err());
}

#[tokio::test]
async fn job_scopes_restore_the_previous_context_and_do_not_mutate_the_root() {
    let root = Container::new();
    root.singleton_type(|| 1u32).await;
    App::scope(&root, async {
        App::current().unwrap().singleton_type(|| 2u32).await;
        assert_eq!(*App::make::<u32>().await.unwrap(), 2);
        App::scope(&root, async {
            assert_eq!(*App::make::<u32>().await.unwrap(), 1);
        })
        .await;
        assert_eq!(*App::make::<u32>().await.unwrap(), 2);
    })
    .await;
    assert!(App::current().is_none());
    assert_eq!(*root.make_type::<u32>().await.unwrap(), 1);
}
