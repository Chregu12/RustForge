#![cfg(feature = "packages")]
use axum::{response::Html, routing::get, Extension, Router};
use rf::{
    packages::{Module, Package, PackageEvent, Runtime},
    Application,
};
use serde_json::json;
use std::{
    fs,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

async fn card(Extension(runtime): Extension<Runtime>) -> Html<String> {
    let config = runtime.config("catalog::catalog.json").unwrap();
    Html(runtime.render("catalog::card.html", config).unwrap())
}

#[tokio::test]
async fn packages_mount_routes_and_reload_resources_without_losing_the_last_valid_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let lib = root.join("packages/catalog");
    for child in ["views", "lang", "config"] {
        fs::create_dir_all(lib.join(child)).unwrap();
    }
    fs::write(lib.join("config/catalog.json"), r#"{"title":"<local>"}"#).unwrap();
    fs::write(lib.join("lang/en.json"), r#"{"title":"Books"}"#).unwrap();
    fs::write(
        lib.join("views/card.html"),
        r#"{% include "catalog::header.html" %}<b>{{ title }}</b>"#,
    )
    .unwrap();
    fs::write(lib.join("views/header.html"), "Books").unwrap();
    let pkg = Package::new("catalog")
        .base_path(&lib)
        .config("config/catalog.json")
        .view("views")
        .build()
        .unwrap();
    let activated = Arc::new(AtomicUsize::new(0));
    let count = activated.clone();
    let module = Module::new(pkg)
        .about("Category", "Books")
        .routes(Router::new().route("/catalog", get(card)))
        .command(
            "sync",
            |args| async move { Ok(json!({"book":args.first()})) },
        )
        .unwrap()
        .on(PackageEvent::Reload, move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        });
    let registry = Runtime::new(root, [module]).unwrap();
    let another = Runtime::new(root, []).unwrap();
    assert!(another.commands().is_empty());
    assert!(another.config("catalog::catalog.json").is_err());
    assert_eq!(registry.about()[0]["details"]["Category"], "Books");
    assert_eq!(registry.commands(), ["catalog:sync"]);
    assert_eq!(
        registry.translations("catalog", "en").unwrap()["title"],
        "Books"
    );
    assert_eq!(
        registry
            .run("catalog:sync", vec!["Rust for Readers".into()])
            .await
            .unwrap()["book"],
        "Rust for Readers"
    );
    assert!(registry.run("not:registered", vec![]).await.is_err());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Application::from_router(Router::new().route("/host", get(card)))
        .with_packages(registry.clone());
    let server =
        tokio::spawn(async move { axum::serve(listener, app.into_router()).await.unwrap() });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let fetch = |path: &str| {
        let request = client.get(format!("{base}{path}"));
        async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    assert_eq!(fetch("/catalog").await, "Books<b>&lt;local&gt;</b>");
    assert_eq!(fetch("/host").await, "Books<b>&lt;local&gt;</b>");
    let custom = root.join("resources/views/vendor/catalog");
    fs::create_dir_all(&custom).unwrap();
    fs::create_dir(root.join("config")).unwrap();
    fs::write(root.join("config/catalog.json"), r#"{"title":"Edition"}"#).unwrap();
    fs::write(custom.join("header.html"), "{{").unwrap();
    assert!(registry.dispatch(PackageEvent::Reload).await.is_err());
    assert_eq!(activated.load(Ordering::Relaxed), 0);
    assert_eq!(fetch("/catalog").await, "Books<b>&lt;local&gt;</b>");
    fs::write(custom.join("header.html"), "New").unwrap();
    registry.dispatch(PackageEvent::Reload).await.unwrap();
    assert_eq!(activated.load(Ordering::Relaxed), 1);
    assert_eq!(fetch("/catalog").await, "New<b>Edition</b>");
    server.abort();
    let _ = server.await;
}
