use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    body::{to_bytes, Bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use serde_json::Value;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use uuid::Uuid;

pub struct Server {
    pub url: String,
    task: JoinHandle<()>,
}

impl Server {
    pub async fn start(router: Router) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, task }
    }

    pub async fn stop(self) {
        self.task.abort();
        // The test may immediately reopen the database from another worker.
        while !self.task.is_finished() {
            tokio::task::yield_now().await;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Scratch {
    pub path: PathBuf,
}

impl Scratch {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("rf-ai-fixture-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self { path }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct Recorded {
    pub path: String,
    #[allow(dead_code)]
    pub query: Option<String>,
    #[allow(dead_code)]
    pub method: axum::http::Method,
    pub headers: HeaderMap,
    pub bytes: Bytes,
}

impl Recorded {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap()
    }
}

#[derive(Clone)]
struct Replies {
    scripted: Arc<Mutex<VecDeque<Response>>>,
    recorded: mpsc::UnboundedSender<Recorded>,
}

pub struct HttpFixture {
    pub server: Server,
    requests: mpsc::UnboundedReceiver<Recorded>,
    scripted: Arc<Mutex<VecDeque<Response>>>,
}

impl HttpFixture {
    pub async fn start(responses: impl IntoIterator<Item = Response>) -> Self {
        let (recorded, requests) = mpsc::unbounded_channel();
        let scripted = Arc::new(Mutex::new(responses.into_iter().collect()));
        let state = Replies {
            scripted: scripted.clone(),
            recorded,
        };
        let server = Server::start(Router::new().fallback(record).with_state(state)).await;
        Self {
            server,
            requests,
            scripted,
        }
    }

    #[allow(dead_code)]
    pub fn respond(&self, responses: impl IntoIterator<Item = Response>) {
        self.scripted.lock().unwrap().extend(responses);
    }

    pub fn request(&mut self, path: &str) -> Recorded {
        let request = self
            .requests
            .try_recv()
            .expect("expected a recorded request");
        assert_eq!(request.path, path);
        request
    }

    pub fn finished(&mut self) {
        assert!(self.requests.try_recv().is_err());
    }
}

async fn record(State(state): State<Replies>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 1_048_576).await.unwrap();
    state
        .recorded
        .send(Recorded {
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().map(str::to_owned),
            method: parts.method,
            headers: parts.headers,
            bytes,
        })
        .unwrap();
    state
        .scripted
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
