#![cfg(feature = "helpers")]
use axum::{response::Html, routing::get, Json, Router};
use rf::{
    helpers::url,
    web::{
        sessions::{SessionConfig, SessionMiddleware},
        CsrfMiddleware,
    },
    Application, GlobalRouter,
};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};

#[tokio::test]
async fn navigation_and_redirect_flash_stay_with_the_application_session() {
    let routes = GlobalRouter::new();
    routes.register_route(
        rf::Route::get("/private/{key}", "file")
            .name("files.detail")
            .into_route(),
    );
    routes.bind("file", || async { "private" });
    routes.register_route(rf::Route::get("/reports/{id}", "ReportController@show").into_route());
    routes.bind("ReportController@show", || async { "report" });
    let links = routes.url_generator("https://shop.example.test", "url-test-key");
    let signed = rf::helpers::Uri::temporary_signed_route(
        &links,
        "files.detail",
        HashMap::from([("key".to_owned(), "123".into())]),
        5,
    )
    .unwrap();
    assert!(links.verify_signed_request(
        &signed.value().parse().unwrap(),
        &axum::http::HeaderMap::new()
    ));
    assert!(!links.verify_signed_request(
        &signed.with_path("/other").unwrap().value().parse().unwrap(),
        &axum::http::HeaderMap::new()
    ));
    async fn save() -> rf::RedirectResponse {
        rf::helpers::back()
            .with_success("Saved")
            .with_input(HashMap::from([
                ("title".into(), "A title".into()),
                ("password".into(), "do-not-record".into()),
                ("new_password_confirmation".into(), "do-not-record".into()),
                ("_token".into(), "do-not-record".into()),
            ]))
    }
    async fn show_form() -> Json<Value> {
        let params = HashMap::from([
            ("id".to_owned(), "a/b".to_string()),
            ("q".to_owned(), "1".to_string()),
        ]);
        assert!(url::action("ReportController@show", HashMap::new()).is_none());
        assert!(url::to_action("Missing", HashMap::new()).is_none());
        Json(json!({
            "action": rf::helpers::Uri::action("ReportController@show", &params).unwrap(),
            "page": rf::helpers::Uri::current().unwrap(),
            "old": rf::old("title"),
            "flash": rf::flash(),
            "current": url::current(),
            "full": url::full(),
            "matches": url::is_url("sh*"),
            "previous": url::previous("/home"),
            "link": url::route("files.detail", HashMap::from([("key".to_string(), "a/b".to_string())])),
            "base": url::asset("main.css", None)
        }))
    }
    async fn lookup() -> String {
        let cached = || rf::once(rf::Str::uuid7);
        let value = cached();
        tokio::task::yield_now().await;
        assert_eq!(cached(), value);
        value
    }
    let helpers = Router::new()
        .route("/form", get(|| async { Html("My form") }))
        .route("/save", get(save))
        .route("/memo", get(lookup))
        .route("/show", get(show_form))
        .route(
            "/action",
            get(|| async {
                rf::helpers::to_action(
                    "ReportController@show",
                    HashMap::from([("id".to_owned(), "3".into())]),
                )
                .unwrap()
            }),
        )
        .route(
            "/foreign",
            get(|| async { rf::redirect("//untrusted.invalid") }),
        )
        .route(
            "/invalid",
            get(|| async { rf::redirect("/here\r\nlocation: /other") }),
        )
        .route(
            "/named",
            get(|| async { rf::RedirectResponse::route("files.detail", vec![("key", "a/b")]) }),
        );
    let sessions = SessionMiddleware::memory(
        SessionConfig::new().cookie_name("rf_nav").secure(false),
        Duration::from_secs(300),
    )
    .unwrap();
    let app = Application::from_routes(&routes)
        .merge(helpers)
        .with_public_origin("https://shop.example.test")
        .unwrap()
        .with_web_sessions(sessions, CsrfMiddleware::new());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server =
        tokio::spawn(async move { axum::serve(listener, app.into_router()).await.unwrap() });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let request = |path: &str| {
        client
            .get(format!("http://{addr}{path}"))
            .header("host", "untrusted.invalid")
            .header("referer", "https://elsewhere.invalid/")
    };
    let get_id = || async { request("/memo").send().await.unwrap().text().await.unwrap() };
    let (first, second) = tokio::join!(get_id(), get_id());
    assert!(rf::Str::is_uuid(&first));
    assert_ne!(first, second);
    assert_eq!(rf::Number::default().integer(1234), "1,234");
    let form = request("/form?temporary=secret").send().await.unwrap();
    let cookie = form
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|x| x.to_str().ok())
        .find(|x| x.starts_with("rf_nav="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let saved = request("/save")
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 303);
    assert_eq!(saved.headers()["location"], "/form");
    assert!(!saved
        .headers()
        .get_all("set-cookie")
        .iter()
        .any(|h| h.as_bytes().starts_with(b"session_id=")));
    let other: Value = serde_json::from_slice(
        &request("/show")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(other["previous"], "/home");
    assert!(other["flash"].is_null());
    let show = || request("/show?slot=3").header("cookie", &cookie).send();
    let body: Value =
        serde_json::from_slice(&show().await.unwrap().bytes().await.unwrap()).unwrap();
    assert_eq!(body["flash"]["messages"]["success"], "Saved");
    assert_eq!(body["old"], "A title");
    assert_eq!(body["current"], "https://shop.example.test/show");
    assert_eq!(body["full"], "https://shop.example.test/show?slot=3");
    assert_eq!(body["matches"], true);
    assert_eq!(body["previous"], "/form");
    assert_eq!(body["link"], "/private/a%2Fb");
    assert_eq!(
        body["action"],
        "https://shop.example.test/reports/a%2Fb?q=1"
    );
    assert_eq!(body["page"], body["full"]);
    assert_eq!(body["base"], "https://shop.example.test/assets/main.css");
    assert!(!body.to_string().contains("do-not-record"));
    let next: Value =
        serde_json::from_slice(&show().await.unwrap().bytes().await.unwrap()).unwrap();
    assert!(next["old"].is_null() && next["flash"].is_null());
    for path in ["/foreign", "/invalid"] {
        let invalid = request(path).send().await.unwrap();
        assert_eq!(invalid.status(), 400);
        assert!(invalid.headers().get("location").is_none());
    }
    let named = request("/named").send().await.unwrap();
    assert_eq!(named.headers()["location"], "/private/a%2Fb");
    assert_eq!(
        request("/action").send().await.unwrap().headers()["location"],
        "/reports/3"
    );
    assert!(rf::flash().is_none());
    assert_eq!(url::full(), "/");
    assert_eq!(url::route("files.detail", HashMap::new()), None);
    server.abort();
    let _ = server.await;
}
