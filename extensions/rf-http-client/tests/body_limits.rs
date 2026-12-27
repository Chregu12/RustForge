use rf_http_client::{
    testing::FakeResponse, ClientError, Http, HttpClient, Method, StatusCode,
    DEFAULT_MAX_RESPONSE_BYTES,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

fn oversized(error: anyhow::Error, cap: usize) {
    assert!(
        matches!(error.downcast_ref::<ClientError>(),Some(ClientError::ResponseTooLarge{limit}) if *limit==cap),
        "{error}"
    );
    assert!(!format!("{error:?}").contains("sensitive"));
}

// Deliberately use a raw HTTP/1.1 fixture to exercise chunked transfer coding,
// missing lengths, aborted transfers and decompression in the real transport.
async fn reply(headers: &str, body: &[u8], cap: usize) -> rf_http_client::Response {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sensitive", socket.local_addr().unwrap());
    let mut response =
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{headers}\r\n\r\n").into_bytes();
    response.extend_from_slice(body);
    let server = tokio::spawn(async move {
        let (mut connection, _) = socket.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|b| b == b"\r\n\r\n") {
            assert!(request.len() < 16384 && connection.read_buf(&mut request).await.unwrap() > 0);
        }
        connection.write_all(&response).await.unwrap();
        connection.shutdown().await.unwrap();
    });
    let client = HttpClient::builder()
        .no_proxy()
        .timeout(5)
        .max_response_bytes(cap)
        .build()
        .unwrap();
    let response = Http::with_client(client, async {
        Http::get(url).retry(false).send().await.unwrap()
    })
    .await;
    server.await.unwrap();
    response
}

#[tokio::test]
async fn unknown_chunked_and_declared_lengths_obey_the_same_limit() {
    let chunked = b"3\r\nfoo\r\n3\r\nbar\r\n0\r\n\r\n";
    let header = "Transfer-Encoding: chunked";
    assert_eq!(
        reply(header, chunked, 6).await.bytes().await.unwrap(),
        b"foobar"
    );
    oversized(
        reply(header, chunked, 5).await.bytes().await.unwrap_err(),
        5,
    );
    oversized(
        reply("Content-Type: text/plain", b"sensitive", 4)
            .await
            .text()
            .await
            .unwrap_err(),
        4,
    );
    oversized(
        reply("Content-Length: 700000000", b"", 5)
            .await
            .bytes()
            .await
            .unwrap_err(),
        5,
    );
    assert_eq!(
        reply("Content-Length: 0", b"", 0)
            .await
            .text()
            .await
            .unwrap(),
        ""
    );
    let error = reply("Content-Length: 4", b"a", 4)
        .await
        .bytes()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::ResponseBody)
    ));
}

#[tokio::test]
async fn limit_applies_to_decoded_gzip_and_preserves_text_charsets() {
    // gzip.compress(b"x" * 8192, mtime=0)
    let compressed = [
        31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 237, 193, 1, 13, 0, 0, 0, 194, 160, 218, 143, 111, 14,
        55, 160, 0, 0, 0, 0, 0, 0, 0, 128, 119, 3, 197, 5, 57, 18, 0, 32, 0, 0,
    ];
    let headers = format!(
        "Content-Encoding: gzip\r\nContent-Length: {}",
        compressed.len()
    );
    oversized(
        reply(&headers, &compressed, 256)
            .await
            .text()
            .await
            .unwrap_err(),
        256,
    );
    assert_eq!(
        reply(&headers, &compressed, 8192)
            .await
            .bytes()
            .await
            .unwrap(),
        vec![b'x'; 8192]
    );
    assert_eq!(
        reply(
            "Content-Type: text/plain; charset=windows-1252",
            b"Z\xfcrich",
            6
        )
        .await
        .text()
        .await
        .unwrap(),
        "Zürich"
    );
}

#[tokio::test]
async fn bounded_json_and_fake_requests_obey_per_request_overrides() {
    let payload = br#"{"sensitive":true}"#;
    let valid = reply("Content-Type: application/json", payload, payload.len())
        .await
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(valid["sensitive"], true);
    oversized(
        reply("Content-Type: application/json", payload, 2)
            .await
            .json::<serde_json::Value>()
            .await
            .unwrap_err(),
        2,
    );

    Http::with_fake(|fake| async move {
        let url = "https://example.test/sensitive";
        fake.respond(
            Method::GET,
            url,
            FakeResponse::new(StatusCode::OK, payload.to_vec()),
        );
        oversized(
            Http::get(url)
                .max_response_bytes(0)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap_err(),
            0,
        );
        assert_eq!(
            Http::get(url)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap(),
            valid
        );
        fake.respond(
            Method::GET,
            "https://example.test/long",
            FakeResponse::new(StatusCode::OK, vec![0; DEFAULT_MAX_RESPONSE_BYTES + 1]),
        );
        oversized(
            Http::get("https://example.test/long")
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap_err(),
            DEFAULT_MAX_RESPONSE_BYTES,
        );
    })
    .await;
}
