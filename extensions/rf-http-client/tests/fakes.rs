use reqwest::StatusCode;
use rf_http_client::{
    send_batch,
    testing::{FakeResponse, HttpFake, RecordedRequest, ResponseSequence},
    AfterResponseHook, ClientError, HeaderMiddleware, HttpClient, RequestMethod, RetryConfig,
};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn fake_sequence_uses_retries_and_records_effective_requests() {
    let fake = HttpFake::new();
    let endpoint = "https://fixture.example.test/items?page=one+two";
    fake.sequence(
        RequestMethod::Put,
        endpoint,
        ResponseSequence::new()
            .push(FakeResponse::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "try again",
            ))
            .push(
                FakeResponse::json(StatusCode::CREATED, &json!({"ok": true}))
                    .unwrap()
                    .header("x-receipt", "one")
                    .unwrap(),
            )
            .when_empty(FakeResponse::new(StatusCode::OK, "fallback")),
    );
    let responses = Arc::new(AtomicUsize::new(0));
    let observed = responses.clone();
    let client = HttpClient::builder()
        .fake(fake.clone())
        .default_header("accept", "application/json")
        .default_header("user-agent", "fixture")
        .default_header("x-mode", "default")
        .middleware(Box::new(HeaderMiddleware::new(vec![(
            "x-mode".into(),
            "middleware".into(),
        )])))
        .middleware(Box::new(AfterResponseHook::new(move |response| {
            assert_eq!(response.url().as_str(), endpoint);
            observed.fetch_add(1, Ordering::SeqCst);
            Ok(response)
        })))
        .retry_config(RetryConfig::new(1).with_delay(Duration::ZERO))
        .build()
        .unwrap();
    let response = client
        .put("https://fixture.example.test/items")
        .query("page", "one two")
        .bearer_auth("private-test-credential")
        .json(&json!({"name": "client fixture"}))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["x-receipt"], "one");
    assert_eq!(
        response.json::<serde_json::Value>().await.unwrap(),
        json!({"ok": true})
    );
    assert_eq!(responses.load(Ordering::SeqCst), 1);

    let expected = |request: &RecordedRequest| {
        request.method() == reqwest::Method::PUT
            && request.url().as_str() == endpoint
            && request.headers()["accept"] == "application/json"
            && request.headers()["user-agent"] == "fixture"
            && request.headers()["x-mode"] == "middleware"
            && request.headers()["authorization"] == "Bearer private-test-credential"
            && request.headers()["authorization"].is_sensitive()
            && serde_json::from_slice::<serde_json::Value>(request.body().unwrap()).unwrap()
                == json!({"name": "client fixture"})
    };
    fake.assert_sent(expected);
    fake.assert_not_sent(|request| request.method() == reqwest::Method::DELETE);
    fake.assert_sent_count(2);
    fake.assert_sent_in_order(&[&expected, &expected]);
    fake.assert_sequences_exhausted();

    let fallback = client.put(endpoint).send().await.unwrap();
    assert_eq!(fallback.text().await.unwrap(), "fallback");
    fake.assert_sent_count(3);
    assert_eq!(responses.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unmatched_and_exhausted_fakes_cannot_use_a_live_loopback_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("live"))
        .mount(&server)
        .await;
    let base = server.uri();
    let known = format!("{base}/known");
    let unmatched = format!("{base}/unexpected?private=hidden-query");
    let fake = HttpFake::new();
    fake.sequence(
        RequestMethod::Get,
        &known,
        ResponseSequence::new().push(
            FakeResponse::new(StatusCode::FOUND, "fake redirect")
                .header("location", &unmatched)
                .unwrap(),
        ),
    );
    // The exhausted sequence must take precedence over the later catch-all.
    fake.respond(
        RequestMethod::Head,
        "*",
        FakeResponse::new(StatusCode::OK, ""),
    );
    let client = HttpClient::builder().fake(fake.clone()).build().unwrap();
    fake.assert_nothing_sent();

    let blocked = client
        .get(&unmatched)
        .bearer_auth("hidden-bearer")
        .header("x-api-key", "hidden-key")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        blocked.downcast_ref::<ClientError>(),
        Some(ClientError::StrayRequest)
    ));
    let diagnostics = format!("{blocked:?} | {blocked}");
    for secret in ["hidden-bearer", "hidden-key", "hidden-query", &base] {
        assert!(!diagnostics.contains(secret));
    }
    fake.assert_nothing_sent();

    let redirect = client.get(&known).send().await.unwrap();
    assert_eq!(redirect.status(), StatusCode::FOUND);
    assert_eq!(redirect.headers()["location"], unmatched);
    fake.respond(
        RequestMethod::Get,
        "*",
        FakeResponse::new(StatusCode::OK, "later catch-all"),
    );
    let exhausted = client.get(&known).send().await.unwrap_err();
    assert!(matches!(
        exhausted.downcast_ref::<ClientError>(),
        Some(ClientError::FakeSequenceExhausted)
    ));
    assert_eq!(
        client.head(&unmatched).send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get(&unmatched)
            .header("x-api-key", "private-fixture")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "later catch-all"
    );
    let history = format!("{:?}", fake.recorded());
    assert!(!history.contains("private-fixture"));
    assert!(!history.contains("hidden-query"));
    assert!(!history.contains(&base));
    fake.assert_sent_count(3);
    fake.assert_sequences_exhausted();

    assert!(client.inner().get(&base).send().await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());

    let live = HttpClient::builder().no_proxy().build().unwrap();
    assert_eq!(
        live.get(&base).send().await.unwrap().text().await.unwrap(),
        "live"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_batches_consume_each_fixtures_own_sequence_once() {
    const URL: &str = "https://fixture.example.test/shared";
    const REPLIES: usize = 12;

    fn fixture(label: &str) -> (HttpFake, HttpClient, Vec<String>) {
        let fake = HttpFake::new();
        let replies = (0..REPLIES)
            .map(|index| format!("{label}-{index:02}"))
            .collect::<Vec<_>>();
        let sequence = replies
            .iter()
            .fold(ResponseSequence::new(), |sequence, body| {
                sequence.push(FakeResponse::new(StatusCode::OK, body.clone()))
            });
        fake.sequence(RequestMethod::Post, URL, sequence);
        let client = HttpClient::builder().fake(fake.clone()).build().unwrap();
        (fake, client, replies)
    }

    async fn send(client: HttpClient, label: &str) -> Vec<String> {
        let builders = (0..REPLIES).map(|_| client.post(URL).text(label));
        let batch = send_batch(builders, NonZeroUsize::new(4).unwrap()).await;
        let mut bodies = Vec::new();
        for response in batch {
            bodies.push(response.unwrap().text().await.unwrap());
        }
        bodies.sort_unstable();
        bodies
    }

    let (left_fake, left, expected_left) = fixture("left");
    let (right_fake, right, expected_right) = fixture("right");
    let (left_results, right_results) = tokio::join!(send(left, "left"), send(right, "right"));
    assert_eq!(left_results, expected_left);
    assert_eq!(right_results, expected_right);
    for (fake, own, foreign) in [(left_fake, "left", "right"), (right_fake, "right", "left")] {
        fake.assert_sent_count(REPLIES);
        fake.assert_sent(|request| request.body() == Some(own.as_bytes()));
        fake.assert_not_sent(|request| request.body() == Some(foreign.as_bytes()));
        fake.assert_sequences_exhausted();
    }
}
