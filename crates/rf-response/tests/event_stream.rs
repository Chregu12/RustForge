use axum::{body::to_bytes, routing::get, Router};
use futures::{stream, StreamExt};
use rf_response::{Response, StreamedEvent};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};

#[tokio::test]
async fn encodes_multiline_updates_and_one_custom_final_event() {
    let data = StreamedEvent::new("one\rtwo\r\n\nid: data\n")
        .event("progress")
        .unwrap()
        .id("α")
        .unwrap()
        .retry(Duration::from_millis(1500));
    let done = StreamedEvent::json(&serde_json::json!({"ok":true}))
        .unwrap()
        .event("done")
        .unwrap();
    let response = Response::event_stream_with(stream::iter([data]), Some(done)).build();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(
        response.headers()["cache-control"],
        "no-cache, no-transform"
    );
    assert_eq!(response.headers()["x-accel-buffering"], "no");
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(bytes,
        "event: progress\nid: α\nretry: 1500\ndata: one\ndata: two\ndata: \ndata: id: data\ndata: \n\nevent: done\ndata: {\"ok\":true}\n\n".as_bytes());
    let empty = Response::event_stream_with(stream::empty::<String>(), None).build();
    assert!(to_bytes(empty.into_body(), 64).await.unwrap().is_empty());
    for field in ["id\nretry: 100", "data\rvalue", "\0"] {
        assert!(StreamedEvent::new("update").id(field).is_err());
        assert!(StreamedEvent::new("update").event(field).is_err());
    }
}

#[tokio::test]
async fn error_ends_body_without_disclosing_source_or_sending_a_success_marker() {
    let source = stream::iter([
        Ok("first"),
        Err("sensitive source"),
        Ok("should never be read"),
    ]);
    let mut body = Response::try_event_stream(source, Some(StreamedEvent::new("complete")))
        .build()
        .into_body()
        .into_data_stream();
    assert_eq!(
        body.next().await.unwrap().unwrap(),
        "event: update\ndata: first\n\n"
    );
    let error = body.next().await.unwrap().unwrap_err();
    assert!(!format!("{error:?}").contains("sensitive"));
    assert!(body.next().await.is_none());
}

#[tokio::test]
async fn dropping_a_body_cancels_the_producer() {
    let (sender, receiver) = futures::channel::mpsc::channel::<String>(1);
    let response = Response::event_stream(receiver).build();
    assert!(!sender.is_closed());
    drop(response);
    assert!(sender.is_closed());
}

#[tokio::test]
async fn tcp_stream_flushes_first_event_before_producer_completes() {
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let router = Router::new().route(
        "/events",
        get(move || async move {
            Response::event_stream(stream::iter(["Zürich"]).chain(stream::once(async move {
                gate.notified().await;
                "second"
            })))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(b"GET /events HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut received = Vec::new();
    timeout(Duration::from_secs(10), async {
        while !received.ends_with(b"\n\n") {
            assert!(received.len() < 4096 && client.read_buf(&mut received).await.unwrap() > 0);
        }
    })
    .await
    .unwrap();
    let first = std::str::from_utf8(&received).unwrap();
    assert!(first.contains("200 OK"));
    assert!(first.ends_with("event: update\ndata: Zürich\n\n"));
    release.notify_one();
    timeout(Duration::from_secs(10), client.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    let body = std::str::from_utf8(&received)
        .unwrap()
        .split_once("\r\n\r\n")
        .unwrap()
        .1;
    assert_eq!(body,"event: update\ndata: Zürich\n\nevent: update\ndata: second\n\nevent: update\ndata: </stream>\n\n");
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
