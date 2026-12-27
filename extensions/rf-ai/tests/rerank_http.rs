use std::{net::SocketAddr, time::Duration};

use rf_ai::{
    rerank::{
        MAX_DOCUMENTS, MAX_DOCUMENT_BYTES, MAX_INPUT_BYTES, MAX_QUERY_BYTES, MAX_RESPONSE_BYTES,
    },
    LoopbackRerankProvider, RerankDocument, RerankError, RerankProvider, RerankRequest,
    RerankScore, Reranker,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);

async fn fixture(reply: String) -> (SocketAddr, JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        timeout(WAIT, async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut block = [0; 4096];
            let header_end = loop {
                let read = stream.read(&mut block).await.unwrap();
                assert!(read > 0 && request.len() < 16 * 1024);
                request.extend_from_slice(&block[..read]);
                if let Some(offset) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break offset + 4;
                }
            };
            let header = std::str::from_utf8(&request[..header_end])
                .unwrap()
                .to_owned();
            let content_len: usize = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .expect("fixture expects a JSON request with a content length");
            while request.len() < header_end + content_len {
                let read = stream.read(&mut block).await.unwrap();
                assert!(read > 0 && request.len() < 16 * 1024);
                request.extend_from_slice(&block[..read]);
            }
            let json =
                serde_json::from_slice(&request[header_end..header_end + content_len]).unwrap();
            // The client may close an oversized response early.
            let _ = stream.write_all(reply.as_bytes()).await;
            (header, json)
        })
        .await
        .expect("fixture HTTP timeout")
    });
    (address, task)
}

fn wire(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    )
}

fn candidates() -> [RerankDocument<u64, String>; 4] {
    std::array::from_fn(|index| RerankDocument {
        id: 9_007_199_254_740_993 + index as u64,
        text: format!("Texte {index} 🦀"),
        metadata: format!("private-team-{index}"),
    })
}

#[tokio::test]
async fn loopback_reorders_only_original_candidates_and_preserves_equal_score_order() {
    let scores = r#"{"results":[
      {"index":2,"score":0.0,"id":"forged","document":"forged","metadata":"forged"},
      {"index":1,"score":-0.0},
      {"index":0,"score":0.9}
    ]}"#;
    let (address, received) = fixture(wire("200 OK", "", scores)).await;
    let reranker = Reranker::new(LoopbackRerankProvider::new(address).unwrap());
    let candidates = candidates();
    let results = reranker.rerank("search 🦀", &candidates, 3).await.unwrap();
    assert_eq!(
        results.iter().map(|item| item.index).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(results[0].score, 0.9);
    assert_eq!(results[2].document.id, 9_007_199_254_740_995);
    assert_eq!(results[2].document.metadata, "private-team-2");
    for item in results {
        assert!(std::ptr::eq(item.document, &candidates[item.index]));
    }

    let (header, json) = received.await.unwrap();
    assert!(header.starts_with("POST /rerank HTTP/1.1\r\n"));
    assert!(!header.to_ascii_lowercase().contains("authorization:"));
    assert_eq!(
        json,
        json!({
            "query":"search 🦀",
            "documents":candidates.iter().map(|item| &item.text).collect::<Vec<_>>(),
            "limit":3,
        }),
    );
}

#[tokio::test]
async fn loopback_rejects_invalid_results_and_sanitizes_http_errors() {
    let candidates = candidates();
    for (status, body, expected) in [
        (
            "200 OK",
            r#"{"results":[{"index":4,"score":0.9}]}"#,
            RerankError::UnknownIndex(4),
        ),
        (
            "200 OK",
            r#"{"results":[{"index":0,"score":0.9},{"index":0,"score":1}]}"#,
            RerankError::DuplicateIndex(0),
        ),
        (
            "200 OK",
            r#"{"results":[{"index":0,"score":1},{"index":1,"score":1},{"index":2,"score":1}]}"#,
            RerankError::TooManyResults,
        ),
        (
            "200 OK",
            r#"{"results":[{"index":-1,"score":1}]}"#,
            RerankError::InvalidResponse,
        ),
        (
            "200 OK",
            r#"{"results":[{"index":0,"score":1e999}]}"#,
            RerankError::InvalidResponse,
        ),
        (
            "200 OK",
            r#"{"error":"arbitrary diagnostics"}"#,
            RerankError::InvalidResponse,
        ),
        (
            "503 Service Unavailable",
            "private response text",
            RerankError::HttpStatus(503),
        ),
    ] {
        let (address, received) = fixture(wire(status, "", body)).await;
        let reranker = Reranker::new(LoopbackRerankProvider::new(address).unwrap());
        let err = reranker.rerank("search", &candidates, 2).await.unwrap_err();
        assert_eq!(err, expected);
        assert!(!format!("{err:?} {err}").contains("private response text"));
        received.await.unwrap();
    }
}

#[tokio::test]
async fn loopback_rejects_fixed_length_and_chunked_oversized_responses() {
    let large = " ".repeat(MAX_RESPONSE_BYTES / 2);
    let body = format!("{large}{large}{{}}");
    let fixed = wire("200 OK", "", &body);
    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{large}\r\n{:x}\r\n{large}\r\n2\r\n{{}}\r\n0\r\n\r\n",
        large.len(),
        large.len(),
    );
    let candidates = candidates();
    for reply in [fixed, chunked] {
        let (address, received) = fixture(reply).await;
        let reranker = Reranker::new(LoopbackRerankProvider::new(address).unwrap());
        assert_eq!(
            reranker.rerank("search", &candidates, 2).await.unwrap_err(),
            RerankError::ResponseTooLarge,
        );
        received.await.unwrap();
    }
}

#[tokio::test]
async fn loopback_does_not_follow_redirects_and_invalid_addresses_are_rejected() {
    for addr in ["0.0.0.0:8080", "127.0.0.1:0", "192.0.2.1:8080", "[::]:8080"] {
        assert!(matches!(
            LoopbackRerankProvider::new(addr.parse().unwrap()),
            Err(RerankError::InvalidEndpoint),
        ));
    }
    let destination = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let location = format!(
        "Location: http://{}/rerank\r\n",
        destination.local_addr().unwrap()
    );
    let (address, received) = fixture(wire("307 Temporary Redirect", &location, "")).await;
    let reranker = Reranker::new(LoopbackRerankProvider::new(address).unwrap());
    assert_eq!(
        reranker
            .rerank("search", &candidates(), 2)
            .await
            .unwrap_err(),
        RerankError::HttpStatus(307),
    );
    received.await.unwrap();
    assert!(timeout(Duration::from_millis(100), destination.accept())
        .await
        .is_err());
}

#[tokio::test]
async fn loopback_applies_deadline_and_transport_errors_are_typed() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let reranker =
        Reranker::new(LoopbackRerankProvider::new(listener.local_addr().unwrap()).unwrap())
            .with_timeout(Duration::from_secs(1))
            .unwrap();
    let documents = candidates();
    let (finished, rerank_done) = oneshot::channel();
    let (error, ()) = tokio::join!(
        async {
            let result = reranker.rerank("search", &documents, 2).await;
            finished.send(()).unwrap();
            result
        },
        async {
            let (_socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
            rerank_done.await.unwrap();
        },
    );
    assert_eq!(error.unwrap_err(), RerankError::Timeout);

    let (address, received) = fixture(String::new()).await;
    let reranker = Reranker::new(LoopbackRerankProvider::new(address).unwrap());
    assert_eq!(
        reranker.rerank("search", &documents, 2).await.unwrap_err(),
        RerankError::Transport,
    );
    received.await.unwrap();
}

struct NeverCalled;

#[async_trait::async_trait]
impl RerankProvider for NeverCalled {
    async fn score(&self, _: &RerankRequest<'_>) -> Result<Vec<RerankScore>, RerankError> {
        panic!("invalid or empty input reached the scoring provider");
    }
}

#[tokio::test]
async fn bounds_are_enforced_before_sending_input() {
    let reranker = Reranker::new(NeverCalled);
    let candidates = candidates();
    for query in [" ".to_owned(), "é".repeat(MAX_QUERY_BYTES / 2 + 1)] {
        assert!(matches!(
            reranker.rerank(&query, &candidates, 2).await,
            Err(RerankError::InvalidInput(_))
        ));
    }
    for limit in [0, MAX_DOCUMENTS + 1] {
        assert!(matches!(
            reranker.rerank("search", &candidates, limit).await,
            Err(RerankError::InvalidInput(_))
        ));
    }
    for (count, text) in [
        (MAX_DOCUMENTS + 1, "valid".to_owned()),
        (1, " ".to_owned()),
        (1, "é".repeat(MAX_DOCUMENT_BYTES / 2 + 1)),
        (
            MAX_INPUT_BYTES / MAX_DOCUMENT_BYTES,
            "x".repeat(MAX_DOCUMENT_BYTES),
        ),
    ] {
        let candidates = vec![
            RerankDocument {
                id: 1,
                text,
                metadata: ()
            };
            count
        ];
        assert!(matches!(
            reranker.rerank("search", &candidates, 2).await,
            Err(RerankError::InvalidInput(_))
        ));
    }
    assert!(reranker
        .rerank::<u64, String>("search", &[], 2)
        .await
        .unwrap()
        .is_empty());
    for duration in [Duration::ZERO, Duration::from_secs(121)] {
        assert!(matches!(
            Reranker::new(NeverCalled).with_timeout(duration),
            Err(RerankError::InvalidInput(_))
        ));
    }
}

struct FakeScorer(Result<Vec<RerankScore>, RerankError>);

#[async_trait::async_trait]
impl RerankProvider for FakeScorer {
    async fn score(&self, request: &RerankRequest<'_>) -> Result<Vec<RerankScore>, RerankError> {
        assert_eq!(request.query(), "rust");
        assert_eq!(request.documents()[0], "Texte 0 🦀");
        assert_eq!(request.limit(), 4);
        match &self.0 {
            Ok(scores) => Ok(scores.clone()),
            Err(_) => Err(RerankError::ProviderFailure),
        }
    }
}

#[tokio::test]
async fn provider_trait_preserves_failures_and_rejects_non_finite_scores() {
    let documents = candidates();
    for score in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let reranker = Reranker::new(FakeScorer(Ok(vec![RerankScore { index: 0, score }])));
        assert_eq!(
            reranker.rerank("rust", &documents, 6).await.unwrap_err(),
            RerankError::NonFiniteScore(0),
        );
    }
    let reranker = Reranker::new(FakeScorer(Err(RerankError::ProviderFailure)));
    assert_eq!(
        reranker.rerank("rust", &documents, 6).await.unwrap_err(),
        RerankError::ProviderFailure,
    );
}
