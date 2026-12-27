use axum::{
    extract::{Path, State},
    routing::post,
    Router,
};
use rf::{
    background::queue::{async_trait, Job, JobMetadata, MemoryQueue, Queue, QueueError, Worker},
    current_trace_id, scope_trace_id, Application, Context, Jobs, QueueJobs,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Barrier};

#[derive(Serialize, Deserialize)]
struct Notice(u32);

#[async_trait::async_trait]
impl Job for Notice {
    async fn handle(&self) -> Result<(), QueueError> {
        unreachable!("the worker registers an explicit handler")
    }

    fn job_type(&self) -> &'static str {
        "notice"
    }
}

async fn dispatch(
    State((name, overlap)): State<(&'static str, Arc<Barrier>)>,
    Path(index): Path<u32>,
) -> String {
    let trace = current_trace_id().unwrap();
    Context::add("batch", index).unwrap();
    Context::add("local", "private-value").unwrap();
    Context::add_hidden("account", "private-value").unwrap();
    Context::share("batch").unwrap();
    overlap.wait().await;
    tokio::task::yield_now().await;
    let job = Notice(index);
    let metadata = JobMetadata::new(&job).unwrap();
    assert_eq!(metadata.trace_id, Some(trace));
    let json = serde_json::to_string(&metadata).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap()["context"]["batch"],
        index
    );
    assert!(!json.contains("private-value"));
    Jobs::dispatch_on(job, name, "notices").await.unwrap();
    trace.to_string()
}

async fn exercise(connection: &'static str, driver: Arc<dyn Queue>) {
    Jobs::register_connection(connection, driver).unwrap();
    let app = Application::from_router(
        Router::new()
            .route("/notice/{index}", post(dispatch))
            .with_state((connection, Arc::new(Barrier::new(2)))),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app.into_router()).await.unwrap();
    });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let send = |i| {
        client
            .post(format!("http://{addr}/notice/{i}?private-value"))
            .header("cookie", "session=private-value")
            .header("x-trace-id", "private-value")
            .send()
    };
    let (first, second) = tokio::join!(send(1), send(2));
    let mut expected = BTreeMap::new();
    for (i, response) in [(1, first.unwrap()), (2, second.unwrap())] {
        assert_eq!(response.status(), 200);
        let trace = response.headers()["x-trace-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert_ne!(trace, "private-value");
        assert_eq!(trace, response.text().await.unwrap());
        expected.insert(i, Some(trace));
    }
    assert_ne!(expected[&1], expected[&2]);
    server.abort();
    let _ = server.await;

    // A legacy payload lacks a trace field. Running it within an unrelated
    // context must not make that context visible to the handler.
    let legacy = JobMetadata::new(&Notice(3)).unwrap();
    let bytes = legacy.to_bytes().unwrap();
    assert!(!std::str::from_utf8(&bytes).unwrap().contains("context"));
    assert!(!std::str::from_utf8(&bytes).unwrap().contains("trace_id"));
    assert!(JobMetadata::from_bytes(&bytes).unwrap().trace_id.is_none());
    QueueJobs::dispatch_on(Notice(3), connection, "notices").unwrap();
    expected.insert(3, None);
    let (send, mut recv) = tokio::sync::mpsc::unbounded_channel();
    let worker = Worker::new(Jobs::connection(connection).unwrap())
        .queues(vec!["notices".into()])
        .handle::<Notice>(move |notice| {
            let before = current_trace_id();
            let send = send.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                assert_eq!(current_trace_id(), before);
                assert!(Context::get("local").is_none());
                assert!(Context::get_hidden("account").is_none());
                assert_eq!(
                    Context::get("batch"),
                    (notice.0 != 3).then(|| notice.0.into())
                );
                Context::add("batch", 99).unwrap();
                assert!(tokio::spawn(async { current_trace_id() })
                    .await
                    .unwrap()
                    .is_none());
                send.send((notice.0, before.map(|id| id.to_string())))
                    .unwrap();
                Ok(())
            })
        });
    let outer = expected[&1].as_deref().unwrap().parse().unwrap();
    scope_trace_id(Some(outer), async {
        for _ in 0..3 {
            assert!(worker.work_once().await.unwrap());
            assert_eq!(current_trace_id(), Some(outer));
        }
    })
    .await;
    assert!(current_trace_id().is_none());
    let observed: BTreeMap<_, _> = (0..3).map(|_| recv.try_recv().unwrap()).collect();
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn request_ids_survive_dispatch_without_crossing_job_scopes() {
    exercise("local-traces", Arc::new(MemoryQueue::new())).await;
}

#[cfg(feature = "queue-redis")]
#[tokio::test]
#[ignore = "requires RF_QUEUE_TEST_REDIS_URL on loopback"]
async fn request_ids_survive_redis_reservations_and_worker_dispatch() {
    use rf::background::queue::RedisQueue;
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("missing Redis URL");
    assert!(url.starts_with("redis://127.0.0.1:") || url.starts_with("rediss://127.0.0.1:"));
    let prefix = format!("rf-trace-{}", JobMetadata::new(&Notice(0)).unwrap().id);
    let queue = RedisQueue::new(&url, &prefix)
        .await
        .unwrap()
        .with_reservation_timeout(Duration::from_secs(10))
        .unwrap();
    exercise("redis-traces", Arc::new(queue)).await;
}
