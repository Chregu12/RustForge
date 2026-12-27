use axum::{
    http::header,
    middleware,
    routing::{get, post},
    Router,
};
use reqwest::{Client, Response, StatusCode};
use rf_web::{current_csrf_token, session_scope, CsrfLayer, CsrfOriginPolicy, SessionFacade};
use tokio::{net::TcpListener, sync::oneshot};

const PUBLIC_ORIGIN: &str = "https://app.example.com";
const SAME_SITE_ORIGIN: &str = "https://dashboard.example.com";

struct TestApp {
    base: String,
    client: Client,
    shutdown: oneshot::Sender<()>,
}

impl TestApp {
    async fn start(layer: CsrfLayer) -> Self {
        let token_layer = layer.clone();
        let router = Router::new()
            .route(
                "/token",
                get(move || {
                    let token_layer = token_layer.clone();
                    async move {
                        let token = token_layer.session_token().expect("session token");
                        assert_eq!(current_csrf_token().unwrap().token(), token.token());
                        ([(header::CACHE_CONTROL, "no-store")], token.to_string())
                    }
                }),
            )
            .route("/save", post(|body: String| async move { body }))
            .route(
                "/regenerate",
                post(|| async { SessionFacade::regenerate() }),
            )
            .layer(layer)
            .layer(middleware::from_fn(session_scope));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (shutdown, stopped) = oneshot::channel();
        tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        Self {
            base,
            client: Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap(),
            shutdown,
        }
    }

    async fn token(&self) -> (String, String) {
        let response = self
            .client
            .get(format!("{}/token", self.base))
            .send()
            .await
            .unwrap();
        let cookie = session_cookie(&response);
        (
            cookie,
            response.error_for_status().unwrap().text().await.unwrap(),
        )
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.post(format!("{}{path}", self.base))
    }
}

fn session_cookie(response: &Response) -> String {
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn browser_origin_and_session_fallback_through_http() {
    let policy = CsrfOriginPolicy::new(PUBLIC_ORIGIN)
        .unwrap()
        .allow_same_site(SAME_SITE_ORIGIN)
        .unwrap();
    let app = TestApp::start(CsrfLayer::new().with_origin_policy(policy)).await;

    let same_origin = app
        .post("/save")
        .header(header::ORIGIN, PUBLIC_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .body("title=unchanged")
        .send()
        .await
        .unwrap();
    assert_eq!(same_origin.status(), StatusCode::OK);
    assert_eq!(same_origin.text().await.unwrap(), "title=unchanged");

    let distinct_site = app
        .post("/save")
        .header(header::ORIGIN, SAME_SITE_ORIGIN)
        .header("Sec-Fetch-Site", "same-site")
        .send()
        .await
        .unwrap();
    assert_eq!(distinct_site.status(), StatusCode::OK);

    for (origin, site) in [
        ("https://unlisted.example.com", "same-site"),
        ("https://other.example.net", "same-origin"),
        (PUBLIC_ORIGIN, "cross-site"),
        (PUBLIC_ORIGIN, "none"),
        ("null", "same-origin"),
    ] {
        let response = app
            .post("/save")
            .header(header::ORIGIN, origin)
            .header("Sec-Fetch-Site", site)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{origin} + {site}"
        );
    }

    let unverified = app
        .post("/save")
        .header(header::ORIGIN, PUBLIC_ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(unverified.status(), StatusCode::FORBIDDEN);
    let duplicate = app
        .post("/save")
        .header(header::ORIGIN, PUBLIC_ORIGIN)
        .header(header::ORIGIN, "https://other.example.net")
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::FORBIDDEN);

    let (first_cookie, first_token) = app.token().await;
    let (second_cookie, second_token) = app.token().await;
    assert_ne!(first_cookie, second_cookie);
    assert_ne!(first_token, second_token);

    let form = format!("_token={first_token}&title=preserved");
    let response = app
        .post("/save")
        .header(header::COOKIE, &first_cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), form);

    let wrong_session = app
        .post("/save")
        .header(header::COOKIE, second_cookie)
        .header("X-CSRF-TOKEN", &first_token)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_session.status(), StatusCode::FORBIDDEN);

    let regenerated = app
        .post("/regenerate")
        .header(header::COOKIE, &first_cookie)
        .header("X-CSRF-TOKEN", &first_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let new_cookie = session_cookie(&regenerated);
    assert_ne!(first_cookie, new_cookie);
    for cookie in [first_cookie, new_cookie] {
        let response = app
            .post("/save")
            .header(header::COOKIE, cookie)
            .header("X-CSRF-TOKEN", &first_token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    app.shutdown.send(()).unwrap();
}

#[tokio::test]
async fn origin_only_mode_requires_verified_origin() {
    let policy = CsrfOriginPolicy::new(PUBLIC_ORIGIN).unwrap().origin_only();
    let app = TestApp::start(CsrfLayer::new().with_origin_policy(policy)).await;
    let (cookie, token) = app.token().await;

    let response = app
        .post("/save")
        .header(header::COOKIE, cookie)
        .header("X-CSRF-TOKEN", token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.text().await.unwrap(),
        "Request origin could not be verified"
    );

    let allowed = app
        .post("/save")
        .header(header::ORIGIN, PUBLIC_ORIGIN)
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);

    app.shutdown.send(()).unwrap();
}

#[test]
fn origin_policy_requires_an_https_origin() {
    assert!(CsrfOriginPolicy::new("https://app.example.com:8443").is_ok());
    for invalid in [
        "http://app.example.com",
        "https://user:password@app.example.com",
        "https://app.example.com/path",
        "https://app.example.com?query",
        "https://app.example.com#fragment",
        "*",
    ] {
        assert!(CsrfOriginPolicy::new(invalid).is_err(), "{invalid}");
    }
}
