use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::StatusCode,
    response::Response,
    routing::{get, post},
    Router,
};
use http_body::{Body as HttpBody, Frame};
use rf::{
    background::queue::{async_trait, Job, QueueError},
    current_trace_id, Application, Jobs,
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};

type Events = mpsc::UnboundedSender<(u8, Option<String>)>;

#[derive(Serialize, Deserialize)]
struct Record {
    step: u8,
    #[serde(skip)]
    events: Option<Events>,
}

impl Record {
    fn new(step: u8, events: &Events) -> Self {
        Self {
            step,
            events: Some(events.clone()),
        }
    }
}

#[async_trait::async_trait]
impl Job for Record {
    fn job_type(&self) -> &'static str {
        "record_delivery"
    }
    fn timeout(&self) -> Duration {
        Duration::from_millis(40)
    }

    async fn handle(&self) -> Result<(), QueueError> {
        let trace = current_trace_id().map(|id| id.to_string());
        self.events
            .as_ref()
            .unwrap()
            .send((self.step, trace))
            .unwrap();
        match self.step {
            1 => Err(QueueError::JobFailed("never returned to the client".into())),
            2 => panic!("failed callback"),
            3 => std::future::pending().await,
            _ => Ok(()),
        }
    }
}

struct Frames(mpsc::UnboundedReceiver<Result<Frame<Bytes>, io::Error>>);

impl HttpBody for Frames {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        ctx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        self.0.poll_recv(ctx)
    }
}

async fn boot(routes: Router) -> (String, tokio::task::JoinHandle<()>) {
    let router = Application::from_router(routes).into_router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, server)
}

#[tokio::test]
async fn deferred_jobs_wait_for_http_stream_completion_and_keep_the_trace() {
    let (frames, stream) = mpsc::unbounded_channel();
    let (events, mut observed) = mpsc::unbounded_channel();
    assert!(Jobs::dispatch_after_response(Record::new(0, &events)).is_err());

    let body = Arc::new(Mutex::new(Some(Frames(stream))));
    let routes = Router::new().route(
        "/export",
        get(move || async move {
            for step in 1..=4 {
                Jobs::dispatch_after_response(Record::new(step, &events)).unwrap();
            }
            Response::new(Body::new(body.lock().unwrap().take().unwrap()))
        }),
    );
    let (base, server) = boot(routes).await;
    frames
        .send(Ok(Frame::data(Bytes::from_static(b"first"))))
        .unwrap();
    let mut response = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .get(format!("{base}/export"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    let trace = response.headers()["x-trace-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(response.chunk().await.unwrap().unwrap(), "first");
    assert!(observed.try_recv().is_err());
    frames
        .send(Ok(Frame::data(Bytes::from_static(b"last"))))
        .unwrap();
    drop(frames);
    assert_eq!(response.text().await.unwrap(), "last");

    // Failure, panic and timeout must each leave subsequent work runnable.
    for step in 1..=4 {
        let value = timeout(Duration::from_secs(5), observed.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(value, (step, Some(trace.clone())));
    }
    assert!(current_trace_id().is_none());
    server.abort();
    let _ = server.await;
}

async fn request(State(events): State<Events>, Path(step): Path<u8>) -> StatusCode {
    Jobs::dispatch_after_response(Record::new(step, &events)).unwrap();
    if step == 5 {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::NO_CONTENT
    }
}

#[tokio::test]
async fn deferred_jobs_skip_failed_responses_and_isolate_concurrent_empty_ones() {
    let (events, mut observed) = mpsc::unbounded_channel();
    let (base, server) = boot(
        Router::new()
            .route("/{step}", post(request))
            .with_state(events),
    )
    .await;
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let send = |step: u8| client.post(format!("{base}/{step}")).send();
    let (denied, one, two) = tokio::join!(send(5), send(6), send(7));
    assert_eq!(denied.unwrap().status(), 403);
    let mut expected = std::collections::HashMap::new();
    for (step, response) in [(6, one.unwrap()), (7, two.unwrap())] {
        assert_eq!(response.status(), 204);
        let trace = response.headers()["x-trace-id"]
            .to_str()
            .unwrap()
            .to_owned();
        expected.insert(step, trace);
    }
    assert_ne!(expected[&6], expected[&7]);
    for _ in 0..2 {
        let (step, trace) = timeout(Duration::from_secs(5), observed.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(expected.remove(&step).unwrap()), trace);
    }
    server.abort();
    let _ = server.await;
    assert_eq!(
        timeout(Duration::from_secs(5), observed.recv())
            .await
            .unwrap(),
        None
    );
}
