use async_trait::async_trait;
use reqwest::StatusCode;
use rf_http_client::{
    send_batch, AfterResponseHook, Auth, ClientError, HeaderMiddleware, HttpClient, Middleware,
    RetryConfig,
};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use wiremock::matchers::{body_json, header, headers, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client_builder() -> rf_http_client::HttpClientBuilder {
    HttpClient::builder()
        .no_proxy()
        .retry_config(RetryConfig::new(2).with_delay(Duration::ZERO))
}

#[derive(Clone)]
struct Observe {
    name: &'static str,
    events: Arc<Mutex<Vec<(&'static str, &'static str)>>>,
    reject: bool,
}

impl Observe {
    fn record(&self, event: &'static str) {
        self.events.lock().unwrap().push((self.name, event));
    }
}

#[async_trait]
impl Middleware for Observe {
    async fn process_request(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::RequestBuilder> {
        self.record("request");
        if self.reject {
            anyhow::bail!("private middleware detail");
        }
        Ok(request)
    }

    async fn process_response(
        &self,
        response: reqwest::Response,
    ) -> anyhow::Result<reqwest::Response> {
        self.record("response");
        Ok(response)
    }

    async fn on_error(&self, error: &anyhow::Error) -> anyhow::Result<()> {
        self.record("error");
        assert!(error.downcast_ref::<ClientError>().is_some());
        anyhow::bail!("private observer detail")
    }
}

#[tokio::test]
async fn sends_headers_and_body_with_middleware_in_registration_order() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/resource"))
        .and(query_param("name", "café + tea"))
        .and(headers("x-custom", vec!["request"]))
        .and(header("x-default", "builder"))
        .and(header("x-middleware", "middleware"))
        .and(header("user-agent", "rf-test"))
        .and(headers("authorization", vec!["Bearer fixture-token"]))
        .and(headers("content-type", vec!["application/vnd.test+json"]))
        .and(body_json(serde_json::json!({"count": 3})))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("x-result", "created")
                .set_body_json(serde_json::json!({"id": 8})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let events = Arc::new(Mutex::new(Vec::new()));
    let client = client_builder()
        .user_agent("rf-test")
        .default_header("X-Custom", "builder")
        .default_header("X-Default", "replaced")
        .default_header("x-default", "builder")
        .middleware(Box::new(Observe {
            name: "first",
            events: events.clone(),
            reject: false,
        }))
        .middleware(Box::new(HeaderMiddleware::new(vec![
            ("X-Custom".into(), "middleware".into()),
            ("X-Middleware".into(), "middleware".into()),
        ])))
        .middleware(Box::new(Observe {
            name: "second",
            events: events.clone(),
            reject: false,
        }))
        .build()
        .unwrap();

    let response = client
        .post(format!("{}/resource", server.uri()))
        .query("name", "café + tea")
        .header("X-Custom", "replaced")
        .header("x-custom", "request")
        .header("Content-Type", "application/vnd.test+json")
        .header("Authorization", "Bearer replaced")
        .bearer_auth("fixture-token")
        .json(&serde_json::json!({"count": 3}))
        .unwrap()
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(response.is_success());
    assert_eq!(response.headers()["x-result"], "created");
    assert_eq!(response.json::<serde_json::Value>().await.unwrap()["id"], 8);
    assert_eq!(
        *events.lock().unwrap(),
        [
            ("first", "request"),
            ("second", "request"),
            ("first", "response"),
            ("second", "response"),
        ]
    );
}

#[tokio::test]
async fn retries_transient_statuses_and_reports_terminal_response_once() {
    let server = MockServer::start().await;
    for (index, status) in [429, 503, 200].into_iter().enumerate() {
        Mock::given(method("GET"))
            .and(path("/retry"))
            .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "0"))
            .with_priority((index + 1).try_into().unwrap())
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let events = Arc::new(Mutex::new(Vec::new()));
    let client = client_builder()
        .middleware(Box::new(Observe {
            name: "hook",
            events: events.clone(),
            reject: false,
        }))
        .build()
        .unwrap();

    let response = client
        .get(format!("{}/retry", server.uri()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        *events.lock().unwrap(),
        [("hook", "request"), ("hook", "response")]
    );

    for (route, status, retry_after) in [
        ("/long-wait", 503, "120"),
        ("/dated-wait", 429, "Sat, 26 Dec 2026 16:00:00 GMT"),
        ("/not-found", 404, "0"),
        ("/not-implemented", 501, "0"),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", retry_after)
                    .set_body_string("server response"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let response = client
            .get(format!("{}{route}", server.uri()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.text().await.unwrap(), "server response");
    }

    Mock::given(method("GET"))
        .and(path("/permanent-outage"))
        .respond_with(ResponseTemplate::new(503).set_body_string("still unavailable"))
        .expect(3)
        .mount(&server)
        .await;
    let response = client
        .get(format!("{}/permanent-outage", server.uri()))
        .send()
        .await
        .unwrap();
    assert!(response.is_server_error());
    assert_eq!(response.text().await.unwrap(), "still unavailable");
}

#[tokio::test]
async fn avoids_post_replay_on_status_redirect_and_ambiguous_timeout() {
    let origin = MockServer::start().await;
    let destination = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/do-not-follow"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&destination)
        .await;
    for (route, reply) in [
        ("/error", ResponseTemplate::new(503)),
        (
            "/redirect",
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/do-not-follow", destination.uri())),
        ),
        (
            "/timeout",
            ResponseTemplate::new(200).set_delay(Duration::from_millis(1800)),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(reply)
            .expect(1)
            .mount(&origin)
            .await;
    }
    let client = client_builder().build().unwrap();
    for (route, status) in [("/error", 503), ("/redirect", 307)] {
        let response = client
            .post(format!("{}{route}", origin.uri()))
            .auth(Auth::custom("X-Credential", "local-secret"))
            .text("changes state")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
    }
    let error = client
        .post(format!("{}/timeout", origin.uri()))
        .timeout(1)
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Timeout { attempts: 1 })
    ));
}

#[tokio::test]
async fn explicit_post_retry_replays_identical_body_and_key() {
    let server = MockServer::start().await;
    for (priority, status) in [(1, 503), (2, 200)] {
        Mock::given(method("POST"))
            .and(path("/explicit"))
            .and(header("idempotency-key", "test-write-id"))
            .and(body_json(serde_json::json!({"value": 12})))
            .respond_with(ResponseTemplate::new(status))
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let response = client_builder()
        .build()
        .unwrap()
        .post(format!("{}/explicit", server.uri()))
        .header("Idempotency-Key", "test-write-id")
        .retry(true)
        .json(&serde_json::json!({"value": 12}))
        .unwrap()
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn classifies_and_redacts_client_response_and_middleware_failures() {
    fn assert_safe(value: impl std::fmt::Debug) {
        let debug = format!("{value:#?}");
        for secret in ["private", "query-secret", "body-secret", "token-secret"] {
            assert!(!debug.contains(secret), "unexpected data in {debug}");
        }
    }

    let server = MockServer::start().await;
    Mock::given(path("/private"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("x-secret", "private")
                .set_body_string(r#"{"value":"body-secret"}"#),
        )
        .expect(2)
        .mount(&server)
        .await;

    let client = client_builder().build().unwrap();
    let url = format!("{}/private", server.uri());
    let request = || {
        client
            .get(&url)
            .bearer_auth("token-secret")
            .query("token", "query-secret")
    };
    assert_safe(request());
    assert_safe(Auth::basic("private username", "private password"));
    assert_safe(Auth::custom("private-header", "private value"));

    let response = request().send().await.unwrap();
    assert!(response.is_client_error());
    assert_safe(&response);
    let error = response.error_for_status().unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Status(StatusCode::UNAUTHORIZED))
    ));
    assert_safe(error);

    let error = request()
        .send()
        .await
        .unwrap()
        .json::<std::collections::HashMap<String, u64>>()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Decode)
    ));
    assert_safe(error);

    for request in [
        client.get("private invalid URL"),
        client.get(&url).header("x-secret", "private\nvalue"),
    ] {
        let error = request.send().await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ClientError>(),
            Some(ClientError::Build | ClientError::InvalidHeader)
        ));
        assert_safe(error);
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let guarded = client_builder()
        .middleware(Box::new(Observe {
            name: "blocking",
            events: events.clone(),
            reject: true,
        }))
        .middleware(Box::new(Observe {
            name: "later",
            events: events.clone(),
            reject: false,
        }))
        .build()
        .unwrap();
    let error = guarded.get(&url).send().await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::RequestMiddleware)
    ));
    assert_safe(error);
    assert_eq!(
        *events.lock().unwrap(),
        [
            ("blocking", "request"),
            ("blocking", "error"),
            ("later", "error")
        ]
    );

    Mock::given(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_builder()
        .middleware(Box::new(AfterResponseHook::new(|_| {
            anyhow::bail!("private hook detail")
        })))
        .build()
        .unwrap();
    let error = client
        .get(format!("{}/hook", server.uri()))
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::ResponseMiddleware)
    ));
    assert_safe(error);
}

#[tokio::test]
async fn retries_get_timeouts_with_sanitized_error_and_attempt_count() {
    let server = MockServer::start().await;
    Mock::given(path("/private"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(1800)))
        .expect(2)
        .mount(&server)
        .await;
    let client = client_builder()
        .retry_config(RetryConfig::new(1).with_delay(Duration::ZERO))
        .build()
        .unwrap();
    let error = client
        .get(format!("{}/private", server.uri()))
        .query("private", "never-in-an-error")
        .timeout(1)
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Timeout { attempts: 2 })
    ));
    let debug = format!("{error:#?}");
    assert!(!debug.contains("private"));
    assert!(!debug.contains("never-in-an-error"));
}

async fn accepted_request(listener: &TcpListener) -> (String, TcpStream) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut headers = Vec::new();
        let mut data = [0; 1024];
        while !headers.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut data).await.unwrap();
            assert_ne!(read, 0);
            headers.extend_from_slice(&data[..read]);
            assert!(headers.len() < 8192);
        }
        let head = String::from_utf8(headers).unwrap();
        let route = head.split_ascii_whitespace().nth(1).unwrap().to_owned();
        (route, stream)
    })
    .await
    .expect("local request arrived")
}

async fn reply(mut stream: TcpStream, route: &str) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{route}",
                route.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
}

#[tokio::test]
async fn batch_bounds_in_flight_requests_and_preserves_input_and_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let client = client_builder().build().unwrap();
    let requests = [
        client.get(format!("{url}/one")),
        client.get(format!("{url}/two")),
        client.get("intentionally invalid URL"),
        client.get(format!("{url}/three")),
    ];
    let limit = NonZeroUsize::new(2).unwrap();
    let batch = tokio::spawn(send_batch(requests, limit));

    let (route_a, stream_a) = accepted_request(&listener).await;
    let (route_b, stream_b) = accepted_request(&listener).await;
    assert!(matches!(
        (route_a.as_str(), route_b.as_str()),
        ("/one", "/two") | ("/two", "/one")
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(80), listener.accept())
            .await
            .is_err()
    );

    let (early, late) = if route_a == "/two" {
        (stream_a, stream_b)
    } else {
        (stream_b, stream_a)
    };
    reply(early, "/two").await;
    let (route, stream) = accepted_request(&listener).await;
    assert_eq!(route, "/three");
    reply(stream, &route).await;
    reply(late, "/one").await;

    let mut results = batch.await.unwrap().into_iter();
    assert_eq!(
        results.next().unwrap().unwrap().text().await.unwrap(),
        "/one"
    );
    assert_eq!(
        results.next().unwrap().unwrap().text().await.unwrap(),
        "/two"
    );
    assert!(matches!(
        results
            .next()
            .unwrap()
            .unwrap_err()
            .downcast_ref::<ClientError>(),
        Some(ClientError::Build)
    ));
    assert_eq!(
        results.next().unwrap().unwrap().text().await.unwrap(),
        "/three"
    );
    assert!(results.next().is_none());
    assert!(send_batch([], limit).await.is_empty());
}

#[tokio::test]
async fn respects_retry_after_delta_and_per_request_opt_out() {
    let server = MockServer::start().await;
    Mock::given(path("/wait"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/wait"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/single"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_builder().build().unwrap();

    let start = Instant::now();
    let response = client
        .get(format!("{}/wait", server.uri()))
        .send()
        .await
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(response.status(), StatusCode::OK);

    let response = client
        .get(format!("{}/single", server.uri()))
        .retry(false)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn rejects_invalid_client_configuration_without_retaining_header_values() {
    let invalid_retry = client_builder()
        .retry_config(RetryConfig::new(2).with_backoff(f32::NAN))
        .build()
        .err()
        .unwrap();
    assert!(matches!(
        invalid_retry.downcast_ref::<ClientError>(),
        Some(ClientError::RetryConfiguration)
    ));

    let invalid_header = client_builder()
        .default_header("x-secret", "private\r\nvalue")
        .build()
        .err()
        .unwrap();
    assert!(matches!(
        invalid_header.downcast_ref::<ClientError>(),
        Some(ClientError::InvalidHeader)
    ));
    assert!(!format!("{invalid_header:#?}").contains("private"));
}
