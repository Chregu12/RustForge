//! The memo belongs to a handler invocation, never the HTTP connection,
//! thread, previous queue attempt or previous deferred job.
use axum::{
    extract::State,
    routing::{get, post},
    Router,
};
use rf::{
    background::queue::{async_trait, Job, MemoryQueue, Queue, QueueError, WorkOutcome, Worker},
    with_memo_scope, Application, Cache, CacheBackend, Jobs,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{mpsc, Notify},
    time::timeout,
};

const WEB: &str = "http-snapshot";
const WORK: &str = "queue-snapshot";

#[derive(Clone)]
struct Shared {
    reading: Arc<Notify>,
    updated: Arc<Notify>,
    seen: mpsc::UnboundedSender<u32>,
}

#[derive(Serialize, Deserialize)]
struct NextValue {
    #[serde(skip)]
    seen: Option<mpsc::UnboundedSender<u32>>,
}

#[async_trait::async_trait]
impl Job for NextValue {
    fn job_type(&self) -> &'static str {
        "read_cached_value"
    }

    async fn handle(&self) -> Result<(), QueueError> {
        let key = if self.seen.is_some() { WEB } else { WORK };
        let value = read(key).await;
        // Deliberately bypass the memo to expose accidental scope reuse.
        Cache::put(key, value + 1, 120).unwrap();
        assert_eq!(Cache::memo().unwrap().get::<u32>(key).unwrap(), Some(value));
        if let Some(sender) = &self.seen {
            sender.send(value).unwrap();
        } else if value == 10 {
            return Err(QueueError::JobFailed("retry on next attempt".into()));
        }
        Ok(())
    }
}

async fn read(key: &str) -> u32 {
    Cache::memo_async()
        .unwrap()
        .get(key)
        .await
        .unwrap()
        .unwrap()
}

async fn first(State(state): State<Shared>) -> String {
    let before = read(WEB).await;
    state.reading.notify_one();
    state.updated.notified().await;
    let after = read(WEB).await;
    for _ in 0..2 {
        Jobs::dispatch_after_response(NextValue {
            seen: Some(state.seen.clone()),
        })
        .unwrap();
    }
    format!("{before}/{after}")
}

async fn second(State(state): State<Shared>) -> String {
    Cache::put(WEB, 2_u32, 120).unwrap();
    let response = read(WEB).await.to_string();
    state.updated.notify_one();
    response
}

#[tokio::test]
async fn application_isolates_concurrent_cache_memos_and_each_deferred_job() {
    let (seen, mut events) = mpsc::unbounded_channel();
    let state = Shared {
        seen,
        reading: Arc::default(),
        updated: Arc::default(),
    };
    let routes = Router::new()
        .route("/start", get(first))
        .route("/replace", post(second))
        .route("/current", get(|| async { read(WEB).await.to_string() }))
        .with_state(state.clone());
    let router = Application::from_router(routes).into_router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Cache::put(WEB, 1_u32, 120).unwrap();
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    timeout(Duration::from_secs(15), async {
        let (original, replacement) =
            tokio::join!(client.get(format!("{url}/start")).send(), async {
                state.reading.notified().await;
                client.post(format!("{url}/replace")).send().await
            });
        assert_eq!(original.unwrap().text().await.unwrap(), "1/1");
        assert_eq!(replacement.unwrap().text().await.unwrap(), "2");
        assert_eq!(events.recv().await, Some(2));
        assert_eq!(events.recv().await, Some(3));
        let response = client.get(format!("{url}/current")).send().await.unwrap();
        assert_eq!(response.text().await.unwrap(), "4");
    })
    .await
    .expect("HTTP handler or deferred job never completed");
    server.abort();
    assert!(Cache::memo().is_err());
}

#[tokio::test]
async fn worker_gives_each_retry_an_independent_memo() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let worker = Worker::new(queue.clone()).register::<NextValue>();
    Cache::put(WORK, 9_u32, 120).unwrap();
    with_memo_scope(async {
        assert_eq!(read(WORK).await, 9);
        Cache::put(WORK, 10_u32, 120).unwrap();
        NextValue { seen: None }.dispatch(&queue).await.unwrap();
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Retried)
        );
        assert_eq!(
            worker.work_once_outcome().await.unwrap(),
            Some(WorkOutcome::Completed)
        );
        assert_eq!(worker.work_once_outcome().await.unwrap(), None);
        assert_eq!(read(WORK).await, 9);
        assert_eq!(Cache::get::<u32>(WORK).unwrap(), Some(12));
    })
    .await;
    assert!(Cache::memo().is_err());
}
