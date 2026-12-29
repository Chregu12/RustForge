use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Extension, Router,
};
use rf_view::reactive::{client_router, Reactive, ReactiveComponent, ReactiveSession};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

struct Counter;

#[derive(Deserialize)]
#[serde(tag = "type", content = "fields", rename_all = "snake_case")]
enum Action {
    Add { amount: String },
}

impl ReactiveComponent for Counter {
    const QUERY_FIELDS: &'static [&'static str] = &["count"];
    type Model = u32;
    type Action = Action;

    async fn act(count: &mut u32, action: Action) -> Result<(), StatusCode> {
        tokio::task::yield_now().await;
        let Action::Add { amount } = action;
        let amount: u32 = amount
            .parse()
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        *count = count
            .checked_add(amount)
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        Ok(())
    }

    async fn act_validated(
        count: &mut u32,
        action: Action,
    ) -> Result<(), rf_view::reactive::ReactiveError> {
        Self::act(count, action).await.map_err(|_| {
            rf_view::reactive::ReactiveError::Invalid(
                [("amount".to_owned(), vec!["Use a valid amount".to_owned()])].into(),
            )
        })
    }

    fn render(count: &u32) -> Result<String, StatusCode> {
        Ok(format!(
            "{}{}",
            counter_fragment(count, "fixture-token"),
            child_placeholder()
        ))
    }

    fn render_query(count: &u32, query: &BTreeMap<String, String>) -> Result<String, StatusCode> {
        Self::render(&display_count(count, query, "count"))
    }
}

fn child_placeholder() -> String {
    let child = counter_fragment(&0, "fixture-token");
    format!(
        r#"<section data-rf-component="/child-action" data-rf-key="child" data-rf-revision="0">{child}</section>"#
    )
}

fn display_count(count: &u32, query: &BTreeMap<String, String>, name: &str) -> u32 {
    query
        .get(name)
        .and_then(|value| value.parse().ok())
        .filter(|value| *value < 100)
        .unwrap_or(*count)
}

struct ChildCounter;

impl ReactiveComponent for ChildCounter {
    const QUERY_FIELDS: &'static [&'static str] = &["child_count"];
    type Model = u32;
    type Action = Action;

    async fn act(count: &mut u32, action: Action) -> Result<(), StatusCode> {
        Counter::act(count, action).await
    }

    fn render(count: &u32) -> Result<String, StatusCode> {
        Ok(counter_fragment(count, "fixture-token")
            .replace("data-rf-query=\"count\"", "data-rf-query=\"child_count\""))
    }

    fn render_query(count: &u32, query: &BTreeMap<String, String>) -> Result<String, StatusCode> {
        Self::render(&display_count(count, query, "child_count"))
    }
}

fn counter_fragment(count: &u32, token: &str) -> String {
    format!(
        r#"<output id="count">{count}</output><input type="hidden" data-rf-query="count" value="{count}"><form data-rf-action="add" data-rf-history="push">
<input name="amount" value="2"><input name="_token" value="{token}" type="hidden">
<button>Add</button></form>"#
    )
}

async fn guard(mut request: Request, next: Next) -> Response {
    let session = if request.uri().path() == "/other" {
        "other"
    } else {
        "fixture"
    };
    if request.method() == "POST"
        && request
            .headers()
            .get("x-csrf-token")
            .is_none_or(|token| token != "fixture-token")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    request
        .extensions_mut()
        .insert(ReactiveSession(session.into()));
    next.run(request).await
}

#[tokio::test]
#[ignore = "requires Python and ChromeDriver or Playwright Chrome/WebKit"]
async fn server_actions_reconcile_browser_state_without_document_reload() {
    let component = Reactive::<Counter>::new(4);
    let child = Reactive::<ChildCounter>::new(4);
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut folio = rf_view::Folio::load(fixtures.join("reactive_pages")).unwrap();
    let pages = component.clone();
    let children = child.clone();
    folio
        .set_page_handler("index.tera", move |request, mut data| {
            let pages = pages.clone();
            let children = children.clone();
            async move {
                let session = request
                    .extensions
                    .get::<ReactiveSession>()
                    .ok_or_else(|| StatusCode::UNAUTHORIZED.into_response())?;
                let Html(counter) = pages
                    .mount("/action", session)
                    .await
                    .map_err(IntoResponse::into_response)?;
                let Html(child) = children
                    .mount_keyed("/child-action", session, "child")
                    .await
                    .map_err(IntoResponse::into_response)?;
                data.context
                    .insert("counter", &counter.replace(&child_placeholder(), &child));
                Ok(data)
            }
        })
        .unwrap();
    let site = Router::new()
        .route(
            "/other",
            get(
                |State(component): State<Reactive<Counter>>,
                 Extension(session): Extension<ReactiveSession>| async move {
                    component.mount("/action", &session).await
                },
            ),
        )
        .with_state(component.clone())
        .merge(folio.into_router())
        .merge(component.router("/action"))
        .merge(child.router("/child-action"))
        .route_layer(middleware::from_fn(guard))
        .merge(client_router("/reactive.mjs"))
        .route(
            "/check.mjs",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("fixtures/reactive_browser.mjs"),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    let driver = std::env::var_os("RF_REACTIVE_CHROMEDRIVER").unwrap_or_default();
    let python = std::env::var_os("RF_REACTIVE_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let script = fixtures.join("reactive_browser.py");
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(python)
            .arg(script)
            .arg(driver)
            .arg(origin)
            .arg("/?count=9&child_count=7&private=900")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    task.abort();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(feature = "reactive-sqlite")]
mod shared {
    use super::*;
    use axum::{http::HeaderValue, routing::post};
    use rf_web::{session_scope_with, CsrfLayer, SessionConfig, SessionFacade, SessionMiddleware};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::{path::PathBuf, process::Stdio};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        process::{Child, Command},
        time::timeout,
    };

    struct SessionCounter;

    impl ReactiveComponent for SessionCounter {
        type Model = u32;
        type Action = Action;

        async fn act(count: &mut u32, action: Action) -> Result<(), StatusCode> {
            Counter::act(count, action).await
        }

        fn render(count: &u32) -> Result<String, StatusCode> {
            let token = CsrfLayer::new()
                .bind_to_session()
                .session_token()
                .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok(counter_fragment(count, &token.to_string()))
        }
    }

    async fn authenticate(mut request: Request, next: Next) -> Response {
        let Some(session) = SessionFacade::id() else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if SessionFacade::get("fixture_role").is_none() {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        request.extensions_mut().insert(ReactiveSession(session));
        next.run(request).await
    }

    async fn page(
        State(component): State<Reactive<SessionCounter>>,
        Extension(session): Extension<ReactiveSession>,
    ) -> Result<Html<String>, StatusCode> {
        let Html(component) = component.mount("/action", &session).await?;
        Ok(Html(format!(
            r#"<!doctype html><meta charset="utf-8"><output id="result">waiting</output>
            {component}<script type="module" src="/shared.mjs"></script>"#
        )))
    }

    async fn login(
        State(component): State<Reactive<SessionCounter>>,
        Extension(session): Extension<ReactiveSession>,
    ) -> Result<StatusCode, StatusCode> {
        SessionFacade::regenerate();
        let next = ReactiveSession(SessionFacade::id().ok_or(StatusCode::INTERNAL_SERVER_ERROR)?);
        if !component.renew(&session, &next).await? {
            return Err(StatusCode::CONFLICT);
        }
        SessionFacade::put("fixture_role", serde_json::json!("member"));
        Ok(StatusCode::NO_CONTENT)
    }

    #[tokio::test]
    #[ignore = "worker spawned by the browser integration test"]
    async fn reactive_sqlite_server_worker() {
        let Some(path) = std::env::var_os("RF_REACTIVE_WORKER_DB") else {
            return;
        };
        let replica = std::env::var("RF_REACTIVE_WORKER_REPLICA").expect("worker replica");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        let component = Reactive::<SessionCounter>::with_sqlite(pool.clone(), "browser-counter")
            .await
            .unwrap();
        let sessions = SessionMiddleware::sqlite(
            pool,
            "reactive-browser",
            SessionConfig::new().cookie_name("session").session_cookie(),
            Duration::from_secs(300),
        )
        .await
        .unwrap();
        let app = Router::new()
            .route("/page", get(page))
            .route("/login", post(login))
            .with_state(component.clone())
            .merge(component.clone().router("/action"))
            .merge(component.router("/left-action"))
            .route_layer(middleware::from_fn(authenticate))
            .route(
                "/",
                get(|| async {
                    SessionFacade::put("fixture_role", serde_json::json!("guest"));
                    ([(header::LOCATION, "/page")], StatusCode::SEE_OTHER)
                }),
            )
            .layer(CsrfLayer::new().bind_to_session())
            .layer(middleware::from_fn_with_state(sessions, session_scope_with))
            .merge(client_router("/reactive.mjs"))
            .route(
                "/shared.mjs",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript")],
                        include_str!("fixtures/reactive_shared_browser.mjs"),
                    )
                }),
            )
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                let replica = replica.clone();
                async move {
                    let mut response = next.run(request).await;
                    response.headers_mut().insert(
                        "x-fixture-replica",
                        HeaderValue::from_str(&replica).unwrap(),
                    );
                    response
                        .headers_mut()
                        .insert(header::CONNECTION, HeaderValue::from_static("close"));
                    response
                }
            }));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        // Publish the address after binding. libtest can prefix worker stdout
        // with the test name, depending on its formatting and thread count.
        let ready = PathBuf::from(
            std::env::var_os("RF_REACTIVE_WORKER_READY").expect("worker readiness file"),
        );
        let pending = ready.with_extension("pending");
        std::fs::write(&pending, listener.local_addr().unwrap().to_string()).unwrap();
        std::fs::rename(pending, ready).unwrap();
        axum::serve(listener, app).await.unwrap();
    }

    async fn worker(db: &std::path::Path, replica: &str) -> (Child, std::net::SocketAddr) {
        let ready = db.with_extension(format!("{replica}-{}.ready", rand::random::<u64>()));
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "shared::reactive_sqlite_server_worker",
                "--nocapture",
            ])
            .env("RF_REACTIVE_WORKER_DB", db)
            .env("RF_REACTIVE_WORKER_REPLICA", replica)
            .env("RF_REACTIVE_WORKER_READY", &ready)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let address = timeout(Duration::from_secs(10), async {
            loop {
                match tokio::fs::read_to_string(&ready).await {
                    Ok(address) => {
                        let address: std::net::SocketAddr = address.parse().unwrap();
                        assert!(address.ip().is_loopback());
                        break address;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        panic!("could not read reactive worker {replica} readiness: {error}")
                    }
                }
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "reactive worker {replica} exited before binding"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("reactive worker {replica} timed out before binding"));
        (child, address)
    }

    async fn http_request(
        address: std::net::SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        csrf: Option<&str>,
        body: &str,
    ) -> String {
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(cookie) = cookie {
            request.push_str(&format!("Cookie: {cookie}\r\n"));
        }
        if let Some(csrf) = csrf {
            request.push_str(&format!("X-CSRF-Token: {csrf}\r\n"));
        }
        if method == "POST" {
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        request.push_str("\r\n");
        request.push_str(body);
        let mut http = TcpStream::connect(address).await.unwrap();
        http.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        timeout(Duration::from_secs(5), http.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        response
    }

    fn response_cookie(http: &str) -> &str {
        http.lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if !key.eq_ignore_ascii_case("set-cookie") {
                    return None;
                }
                value.trim().split(';').next()
            })
            .expect("fixture did not issue a session cookie")
    }

    async fn cycle_http_session(left: std::net::SocketAddr, right: std::net::SocketAddr) -> String {
        let start = http_request(left, "GET", "/", None, None, "").await;
        let old = response_cookie(&start);
        let page = http_request(left, "GET", "/page", Some(old), None, "").await;
        let token = page
            .split_once(r#"name="_token" value=""#)
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let updated = http_request(
            right,
            "POST",
            "/action",
            Some(old),
            Some(token),
            r#"{"revision":0,"action":{"type":"add","fields":{"amount":"7"}}}"#,
        )
        .await;
        assert!(updated.starts_with("HTTP/1.1 200"));
        let login = http_request(right, "POST", "/login", Some(old), Some(token), "").await;
        assert!(login.starts_with("HTTP/1.1 204"));
        let current = response_cookie(&login);
        assert!(
            old != current,
            "login did not rotate the HTTP session cookie"
        );
        for replica in [left, right] {
            let rejected = http_request(replica, "GET", "/action", Some(old), None, "").await;
            assert!(rejected.starts_with("HTTP/1.1 401"));
        }
        current.to_owned()
    }

    async fn proxy(
        mut browser: TcpStream,
        left: std::net::SocketAddr,
        right: std::net::SocketAddr,
    ) -> std::io::Result<()> {
        let mut preface = Vec::new();
        let target = loop {
            let mut chunk = [0; 1024];
            let received = browser.read(&mut chunk).await?;
            if received == 0 || preface.len() >= 16 * 1024 {
                return Ok(());
            }
            preface.extend_from_slice(&chunk[..received]);
            if let Some(end) = preface.windows(2).position(|slice| slice == b"\r\n") {
                let request_line = std::str::from_utf8(&preface[..end]).unwrap_or("");
                let path = request_line.split_ascii_whitespace().nth(1).unwrap_or("");
                break match path {
                    "/action" | "/login" => right,
                    _ => left,
                };
            }
        };
        let mut upstream = TcpStream::connect(target).await?;
        upstream.write_all(&preface).await?;
        tokio::io::copy_bidirectional(&mut browser, &mut upstream).await?;
        Ok(())
    }

    struct TempDirectory(PathBuf);

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    #[ignore = "requires Python and ChromeDriver or Playwright Chrome/WebKit"]
    async fn shared_sqlite_coordinates_real_browser_across_processes() {
        let temp = TempDirectory(std::env::temp_dir().join(format!(
            "rf-reactive-shared-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        )));
        std::fs::create_dir(&temp.0).unwrap();
        let db = temp.0.join("state.sqlite");
        let (mut left_worker, left) = worker(&db, "left").await;
        let (mut right_worker, right) = worker(&db, "right").await;
        assert_ne!(left_worker.id(), right_worker.id());
        let gateway = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let origin = format!("http://{}", gateway.local_addr().unwrap());
        let serve = tokio::spawn(async move {
            while let Ok((socket, _)) = gateway.accept().await {
                tokio::spawn(proxy(socket, left, right));
            }
        });
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let driver = std::env::var_os("RF_REACTIVE_CHROMEDRIVER").unwrap_or_default();
        let python = std::env::var_os("RF_REACTIVE_PYTHON").unwrap_or_else(|| {
            if cfg!(windows) {
                "python".into()
            } else {
                "python3".into()
            }
        });
        let result = timeout(
            Duration::from_secs(60),
            Command::new(python)
                .arg(fixtures.join("reactive_browser.py"))
                .arg(driver)
                .arg(origin)
                .kill_on_drop(true)
                .output(),
        )
        .await;
        serve.abort();
        let result = result.unwrap().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let current = cycle_http_session(left, right).await;
        let _ = left_worker.kill().await;
        let _ = right_worker.kill().await;
        let (mut restarted_worker, restarted) = worker(&db, "restarted").await;
        let response = http_request(restarted, "GET", "/action", Some(&current), None, "").await;
        let _ = restarted_worker.kill().await;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains(r#""revision":2"#));
        assert!(response.contains(">7</output>"));
    }
}
