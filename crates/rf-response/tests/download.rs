use axum::{body::to_bytes, routing::get, Router};
use bytes::Bytes;
use futures::StreamExt;
use rf_response::{download_async, Response};
use std::time::Duration;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const CHUNK: usize = 64 * 1024;

#[tokio::test]
async fn download_macro_accepts_owned_paths_and_evaluates_them_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("invoice.pdf");
    fs::write(&path, b"report").await.unwrap();
    let mut calls = 0;
    let response = rf_response::download!({
        calls += 1;
        path.to_str().unwrap().to_owned()
    })
    .build();
    assert_eq!(calls, 1);
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"invoice.pdf\""
    );
    assert_eq!(to_bytes(response.into_body(), 6).await.unwrap(), "report");
}

#[tokio::test]
async fn download_streams_bounded_chunks_from_an_open_file_and_detects_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("Report Zürich %.csv");
    let data: Vec<_> = (0..CHUNK * 3 + 3).map(|n| n as u8).collect();
    fs::write(&path, &data).await.unwrap();
    let response = download_async(&path).await.build();
    assert_eq!(response.headers()["content-length"], data.len().to_string());
    assert_eq!(response.headers()["content-disposition"],
        "attachment; filename=\"Report Z_rich _.csv\"; filename*=UTF-8''Report%20Z%C3%BCrich%20%25.csv");
    let mut body = response.into_body().into_data_stream();
    let mut received = Vec::new();
    while let Some(part) = body.next().await {
        let part = part.unwrap();
        assert!(part.len() <= CHUNK);
        received.extend_from_slice(&part);
    }
    assert_eq!(data, received);
    let truncated = Response::download(path.to_str().unwrap(), "report.csv").build();
    fs::write(&path, b"shorter").await.unwrap();
    assert!(to_bytes(truncated.into_body(), data.len()).await.is_err());
    let original = download_async(&path).await.build();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .await
        .unwrap();
    file.write_all(b"later").await.unwrap();
    file.flush().await.unwrap();
    assert_eq!(to_bytes(original.into_body(), 10).await.unwrap(), "shorter");
}

#[tokio::test]
async fn invalid_names_and_missing_files_do_not_serve_a_previous_body() {
    let tmp = tempfile::tempdir().unwrap();
    for path in [tmp.path().to_path_buf(), tmp.path().join("missing")] {
        let response = Response::text("old")
            .download_async(path, "file.csv")
            .await
            .build();
        assert_eq!(response.status(), 404);
        assert!(to_bytes(response.into_body(), 1).await.unwrap().is_empty());
    }
    let file = tmp.path().join("empty");
    fs::write(&file, b"").await.unwrap();
    let empty = download_async(&file).await.build();
    assert_eq!(empty.status(), 200);
    assert_eq!(empty.headers()["content-length"], "0");
    assert!(to_bytes(empty.into_body(), 1).await.unwrap().is_empty());
    let invalid = Response::download_async(file, "report\r\nx-key: private")
        .await
        .build();
    assert_eq!(invalid.status(), 500);
    assert!(!invalid.headers().contains_key("content-disposition"));
    assert!(to_bytes(invalid.into_body(), 1).await.unwrap().is_empty());
}

#[tokio::test]
async fn generated_download_preserves_backpressure_and_reports_stream_errors() {
    let (mut sender, receiver) = futures::channel::mpsc::channel(1);
    let response = Response::stream_download(receiver, "daily.csv").build();
    assert!(!response.headers().contains_key("content-length"));
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=\"daily.csv\""
    );
    sender.try_send(Ok(Bytes::from_static(b"row1\n"))).unwrap();
    sender
        .try_send(Err(std::io::Error::other("read failed")))
        .unwrap();
    assert!(sender.try_send(Ok(Bytes::from_static(b"more"))).is_err());
    let mut body = response.into_body().into_data_stream();
    assert_eq!(body.next().await.unwrap().unwrap(), "row1\n");
    assert!(body.next().await.unwrap().is_err());
    drop(body);
    assert!(sender.is_closed());
}

#[tokio::test]
async fn utf8_download_headers_and_file_bytes_reach_an_http_client() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("internal-id");
    let data = vec![0xa5; CHUNK * 2 + 109];
    fs::write(&file, &data).await.unwrap();
    let router = Router::new().route(
        "/file",
        get(move || async move { Response::download_async(file, "résumé 2026.pdf").await }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut client = TcpStream::connect(addr).await.unwrap();
    client
        .write_all(b"GET /file HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(10), client.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let split = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split]).unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("content-type: application/octet-stream"));
    assert!(headers.contains(&format!("content-length: {}", data.len())));
    assert!(headers.contains("filename*=UTF-8''r%C3%A9sum%C3%A9%202026.pdf"));
    assert_eq!(data, &response[split + 4..]);
    server.abort();
    let _ = server.await;
}
