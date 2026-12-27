#![cfg(feature = "cache-redis")]
use axum::{extract::Path, http::StatusCode, routing::get, Router};
use rf::{Application, Cache, CacheStore};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{net::TcpListener, process::Command};

const CHILD: &str = "RF_TEST_CACHE_READER_NAMESPACE";
const TEST: &str = "named_cache_persists_across_http_processes";

async fn read(Path(name): Path<String>) -> Result<String, StatusCode> {
    tokio::task::spawn_blocking(move || {
        let store: CacheStore = Cache::store(&name).map_err(|_| StatusCode::NOT_FOUND)?;
        store
            .get::<String>("page")
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .ok_or(StatusCode::NOT_FOUND)
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL on loopback"]
async fn named_cache_persists_across_http_processes() {
    let url = std::env::var("RF_CACHE_TEST_REDIS_URL").expect("missing Redis URL");
    assert!(url.starts_with("redis://127.0.0.1:") || url.starts_with("rediss://127.0.0.1:"));
    let child = std::env::var(CHILD).ok();
    let namespace = child.clone().unwrap_or_else(|| {
        format!(
            "rf-http-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    });
    for store in ["en", "de"] {
        Cache::register_redis_store(store, &url, &namespace).unwrap();
    }

    if child.is_none() {
        Cache::put("page", "process-local", 120).unwrap();
        Cache::store("en")
            .unwrap()
            .put("page", "welcome", 120)
            .unwrap();
        Cache::store("de")
            .unwrap()
            .put("page", "willkommen", 120)
            .unwrap();
        let output = tokio::time::timeout(
            Duration::from_secs(90),
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--ignored", "--nocapture"])
                .env(CHILD, &namespace)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("cache reader verified"));
        Cache::store("de").unwrap().forget("page").unwrap();
        assert!(!Cache::store("de").unwrap().has("page").unwrap());
        assert!(Cache::store("en").unwrap().has("page").unwrap());
        Cache::store("en").unwrap().forget("page").unwrap();
        assert_eq!(
            Cache::get::<String>("page").unwrap().as_deref(),
            Some("process-local")
        );
        return;
    }

    assert!(Cache::get::<String>("page").unwrap().is_none());
    let app = Application::from_router(Router::new().route("/{store}", get(read)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server =
        tokio::spawn(async move { axum::serve(listener, app.into_router()).await.unwrap() });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for (store, value) in [("de", "willkommen"), ("en", "welcome")] {
        let response = client
            .get(format!("http://{addr}/{store}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), value);
    }
    assert_eq!(
        client
            .get(format!("http://{addr}/missing"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    server.abort();
    let _ = server.await;
    println!("cache reader verified");
}
