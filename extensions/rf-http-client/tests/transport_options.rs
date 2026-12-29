use rf_http_client::{
    multipart::{Form, Part},
    ClientError, Http, HttpClient, Method, ProxyMode, RetryConfig, StatusCode, TransportOptions,
};
use std::time::Duration;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn redirect_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", "/finish")
                .insert_header("Set-Cookie", "session=fixture; Path=/; HttpOnly"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/finish"))
        .and(header("Cookie", "session=fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_string("redirected"))
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_scoped_facade_dispatches_with_opt_in_redirect_and_cookie_policy() {
    let server = redirect_server().await;
    let url = format!("{}/start", server.uri());

    let original = Http::get(&url).send().await.unwrap();
    assert_eq!(original.status(), StatusCode::FOUND);

    let mut options = TransportOptions::new();
    options.proxy = ProxyMode::Direct;
    options.cookies = true;
    options.max_redirects = 2;
    let client = Http::builder().with_options(options).build().unwrap();
    let response = Http::with_client(client, async { Http::get(&url).send().await.unwrap() }).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "redirected");
    assert_eq!(
        Http::get(&url).send().await.unwrap().status(),
        StatusCode::FOUND
    );
}

#[tokio::test]
async fn the_same_builder_can_use_a_proxy_or_enforce_https() {
    assert!(matches!(TransportOptions::new().proxy, ProxyMode::Direct));
    let proxy = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/through-proxy"))
        .and(header("Host", "unresolvable.invalid"))
        .respond_with(ResponseTemplate::new(200).set_body_string("proxied"))
        .expect(1)
        .mount(&proxy)
        .await;

    let mut options = TransportOptions::new();
    options.proxy = ProxyMode::All(proxy.uri());
    let strict = HttpClient::builder()
        .with_options(options.clone())
        .build()
        .unwrap();
    let url = "http://unresolvable.invalid/through-proxy";
    let error = strict
        .get(url)
        .bearer_auth("fixture-only")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(ClientError::RemoteCleartext)
    ));
    assert!(strict.inner().get(url).send().await.is_err());

    options.allow_remote_cleartext = true;
    let client = HttpClient::builder()
        .with_options(options.clone())
        .build()
        .unwrap();
    let response = client
        .get("http://unresolvable.invalid/through-proxy")
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "proxied");

    options.https_only = true;
    let client = HttpClient::builder()
        .with_options(options)
        .retry_config(RetryConfig::new(0))
        .build()
        .unwrap();
    let error = client
        .get("http://unresolvable.invalid/through-proxy")
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(ClientError::Transport { attempts: 1 })
    ));
}

#[tokio::test]
async fn read_timeout_and_custom_method_go_through_the_real_transport() {
    let server = MockServer::start().await;
    Mock::given(method("OPTIONS"))
        .and(path("/options"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_millis(500)))
        .expect(1)
        .mount(&server)
        .await;

    let mut options = TransportOptions::new();
    options.proxy = ProxyMode::Direct;
    options.connect_timeout = Some(Duration::from_secs(2));
    options.read_timeout = Some(Duration::from_millis(100));
    let client = HttpClient::builder().with_options(options).build().unwrap();
    let error = client
        .request(Method::OPTIONS, format!("{}/options", server.uri()))
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(ClientError::Timeout { attempts: 1 })
    ));
}

#[tokio::test]
async fn a_multipart_attachment_transmits_metadata_and_bytes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/upload"))
        .and(body_string_contains("filename=\"invoice.txt\""))
        .and(body_string_contains("Content-Type: text/plain"))
        .and(body_string_contains("invoice body"))
        .and(body_string_contains("account-42"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&server)
        .await;

    let form = Form::new().text("account", "account-42").part(
        "upload",
        Part::text("invoice body")
            .file_name("invoice.txt")
            .mime_str("text/plain")
            .unwrap(),
    );
    let response = HttpClient::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(format!("{}/upload", server.uri()))
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
#[ignore = "requires the disposable OpenSSL server in tests/fixtures/mtls.sh"]
async fn mutual_tls_uses_private_trust_and_keeps_client_credentials_in_their_origin() {
    let fixture = std::path::PathBuf::from(std::env::var_os("RF_HTTP_MTLS_FIXTURE_DIR").unwrap());
    let origin = std::env::var("RF_HTTP_MTLS_FIXTURE_ORIGIN").unwrap();
    let port = origin
        .strip_prefix("https://127.0.0.1:")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let mut roots = TransportOptions::new();
    roots.proxy = ProxyMode::Direct;
    roots.key_exchange = match std::env::var("RF_HTTP_MTLS_FIXTURE_GROUP").as_deref() {
        Ok("MLKEM1024") => rf_http_client::TlsKeyExchange::PureMlKem1024,
        Ok("MLKEM768") => rf_http_client::TlsKeyExchange::PureMlKem768,
        other => panic!("invalid OpenSSL fixture group: {other:?}"),
    };

    roots.max_redirects = 2;
    roots.use_custom_roots_only();
    roots
        .add_root_certificates_pem(&std::fs::read(fixture.join("ca.pem")).unwrap())
        .unwrap();

    let client = HttpClient::builder()
        .retry_config(RetryConfig::new(0))
        .with_options(roots.clone())
        .build()
        .unwrap();
    assert!(client.get(format!("{origin}/ok")).send().await.is_err());

    let mut pem = roots.clone();
    pem.set_client_identity_pem(
        &origin,
        &std::fs::read(fixture.join("client.pem")).unwrap(),
        &std::fs::read(fixture.join("client.key")).unwrap(),
    )
    .unwrap();
    assert!(HttpClient::builder()
        .with_options(pem.clone())
        .verify_ssl(false)
        .build()
        .is_err());
    let client = HttpClient::builder()
        .retry_config(RetryConfig::new(0))
        .with_options(pem)
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(format!("{origin}/ok"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        "mtls fixture"
    );
    assert_eq!(
        client
            .get(format!("{origin}/local"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("{origin}/redirect"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FOUND
    );
    let error = client
        .get(format!("https://localhost:{port}/ok"))
        .send()
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(ClientError::ClientIdentityOrigin)
    ));

    assert!(client
        .inner()
        .get(format!("{origin}/ok"))
        .send()
        .await
        .is_err());

    let pkcs12 = std::fs::read(fixture.join("client.p12")).unwrap();
    roots
        .set_client_identity_pkcs12(&origin, &pkcs12, "fixture-only")
        .unwrap();
    let client = HttpClient::builder()
        .with_options(roots.clone())
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(format!("{origin}/ok"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    roots
        .set_client_identity_pkcs12(
            &format!("https://localhost:{port}"),
            &pkcs12,
            "fixture-only",
        )
        .unwrap();
    let client = HttpClient::builder()
        .retry_config(RetryConfig::new(0))
        .with_options(roots)
        .build()
        .unwrap();
    assert!(client
        .get(format!("https://localhost:{port}/ok"))
        .send()
        .await
        .is_err());
}

#[tokio::test]
async fn redirect_requires_separate_opt_in_to_cross_origins() {
    let first = MockServer::start().await;
    let next = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/next", next.uri())),
        )
        .mount(&first)
        .await;
    Mock::given(method("GET"))
        .and(path("/next"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&next)
        .await;

    let mut options = TransportOptions::new();
    options.max_redirects = 2;
    let url = format!("{}/start?query=fixture", first.uri());
    let response = Http::builder()
        .with_options(options.clone())
        .build()
        .unwrap()
        .get(&url)
        .bearer_auth("credential-fixture")
        .header("x-api-key", "custom-credential-fixture")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(next.received_requests().await.unwrap().is_empty());

    options.allow_cross_origin_redirects = true;
    let response = Http::builder()
        .with_options(options)
        .build()
        .unwrap()
        .get(&url)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let requests = next.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("referer"));
}
