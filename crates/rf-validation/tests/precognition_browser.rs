use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use rf_validation::{
    precognitive_files, precognitive_form_data, precognitive_form_request,
    precognitive_json_nested, precognitive_multipart, precognitive_uploads,
    rules::{EmailRule, RequiredRule, UploadRule},
    FilePreviewRule, FilePreviewRules, FormRequest, FormRequestResult, Rule, Validated,
    ValidationRules, PRECOGNITION_CLIENT_JS,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::Notify};

#[derive(Default)]
struct Fixture {
    writes: AtomicUsize,
    file_requests: AtomicUsize,
    mixed_requests: AtomicUsize,
    blocked_file_leaks: AtomicUsize,
    forbidden: AtomicUsize,
    slow_started: Notify,
    release_slow: Notify,
}

const SCRIPT: &str = include_str!("fixtures/precognition_browser.mjs");
const PAGE: &str = r#"<!doctype html>
<meta charset="utf-8"><title>Precognition integration test</title>
<output id="result">pending</output>
<script type="module" src="/test.mjs"></script>"#;

fn json_rules() -> ValidationRules {
    [(
        "account.email",
        vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)],
    )]
    .into()
}

#[derive(serde::Deserialize)]
struct PreviewAccount {
    email: Option<String>,
}

#[derive(serde::Deserialize)]
struct PreviewForm {
    account: Option<PreviewAccount>,
}

#[async_trait::async_trait]
impl FormRequest for PreviewForm {
    type Validated = Self;

    fn authorize(&self) -> bool {
        self.account
            .as_ref()
            .and_then(|account| account.email.as_deref())
            != Some("denied@example.test")
    }

    fn rules(&self) -> ValidationRules {
        json_rules()
    }

    async fn validate(self) -> FormRequestResult<Self::Validated> {
        Ok(self)
    }
}

fn file_rules() -> FilePreviewRules {
    fn avatar(bytes: Option<&[u8]>) -> Result<(), String> {
        match bytes {
            Some(b"preview avatar") => Ok(()),
            Some(_) => Err("Invalid fixture file".into()),
            None => Err("Choose a file".into()),
        }
    }
    [("avatar", avatar as FilePreviewRule)].into()
}

async fn submit(State(fixture): State<Arc<Fixture>>) -> StatusCode {
    fixture.writes.fetch_add(1, Ordering::SeqCst);
    StatusCode::CREATED
}

async fn check_request(
    State(fixture): State<Arc<Fixture>>,
    request: Request,
    next: Next,
) -> Response {
    if !["x-csrf-token", "x-xsrf-token"].iter().any(|name| {
        request
            .headers()
            .get(*name)
            .is_some_and(|token| token == "fixture-csrf")
    }) {
        fixture.forbidden.fetch_add(1, Ordering::SeqCst);
        return StatusCode::FORBIDDEN.into_response();
    }

    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, 2 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if let Some(requests) = match parts.uri.path() {
        "/files" => Some(&fixture.file_requests),
        "/mixed" => Some(&fixture.mixed_requests),
        _ => None,
    } {
        requests.fetch_add(1, Ordering::SeqCst);
    }
    if matches!(parts.uri.path(), "/files" | "/mixed" | "/typed-upload") {
        const OMITTED: &[u8] = b"private-unselected-fixture";
        if bytes.windows(OMITTED.len()).any(|window| window == OMITTED) {
            fixture.blocked_file_leaks.fetch_add(1, Ordering::SeqCst);
        }
    }
    if parts.uri.path() == "/race" && bytes.windows(4).any(|window| window == b"slow") {
        fixture.slow_started.notify_one();
        fixture.release_slow.notified().await;
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

async fn module(source: &'static str) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        source,
    )
}

fn site(fixture: Arc<Fixture>) -> Router {
    let json_routes = Router::new()
        .route("/json", post(submit))
        .route("/race", post(submit))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_json_nested(request, next, json_rules)
        }));
    let files = Router::new()
        .route("/files", post(submit))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_files(request, next, file_rules)
        }));
    let mixed = Router::new()
        .route("/mixed", post(submit))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_multipart(request, next, || (json_rules(), file_rules()))
        }));
    let form_data =
        Router::new()
            .route("/form-data", post(submit))
            .route_layer(middleware::from_fn(|request, next| {
                precognitive_form_data(request, next, || (json_rules(), file_rules()))
            }));
    let typed_form = Router::new()
        .route("/typed-form", post(
            |State(fixture): State<Arc<Fixture>>, Validated(_): Validated<PreviewForm>| async move {
                submit(State(fixture)).await
            },
        ))
        .route_layer(middleware::from_fn(precognitive_form_request::<PreviewForm>));
    let typed_upload = Router::new()
        .route("/typed-upload", post(submit))
        .route_layer(middleware::from_fn(|request, next| {
            precognitive_uploads(request, next, || {
                (
                    json_rules(),
                    [(
                        "avatar",
                        vec![
                            UploadRule::Required,
                            UploadRule::Extensions(vec!["png".into()]),
                            UploadRule::Image { allow_svg: false },
                        ],
                    )]
                    .into(),
                )
            })
        }));
    let previews = json_routes
        .merge(files)
        .merge(mixed)
        .merge(form_data)
        .merge(typed_form)
        .merge(typed_upload)
        .route_layer(middleware::from_fn_with_state(
            fixture.clone(),
            check_request,
        ));

    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/precognition.mjs", get(|| module(PRECOGNITION_CLIENT_JS)))
        .route("/test.mjs", get(|| module(SCRIPT)))
        .route(
            "/fixture.png",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    Bytes::from_static(include_bytes!("fixtures/validation-upload.png")),
                )
            }),
        )
        .merge(previews)
        .route("/write", post(submit))
        .route(
            "/redirect",
            post(|| async { Redirect::temporary("/write") }),
        )
        .route(
            "/missing-marker",
            post(|| async { (StatusCode::NO_CONTENT, [("precognition-success", "true")]) }),
        )
        .route(
            "/missing-success",
            post(|| async { (StatusCode::NO_CONTENT, [("precognition", "true")]) }),
        )
        .route(
            "/bad-errors",
            post(|| async {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    [("precognition", "true")],
                    r#"{"errors":{"account.email":[42]}}"#,
                )
            }),
        )
        .route(
            "/race-started",
            get(|State(fixture): State<Arc<Fixture>>| async move {
                fixture.slow_started.notified().await;
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/release-race",
            get(|State(fixture): State<Arc<Fixture>>| async move {
                fixture.release_slow.notify_one();
                StatusCode::NO_CONTENT
            }),
        )
        .with_state(fixture)
}

#[tokio::test]
#[ignore = "requires Python 3 and either ChromeDriver or Playwright Chrome or WebKit with Node"]
async fn browser_precognition_uses_real_json_and_multipart_routes_without_writes() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let fixture = Arc::new(Fixture::default());
    let app = site(fixture.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = std::env::var_os("RF_PRECOGNITION_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let mut browser = Command::new(python);
    if std::env::var_os("RF_REACTIVE_PLAYWRIGHT").is_some() {
        // Use the same private loopback-only Playwright runner as the reactive views.
        browser
            .arg(manifest.join("../rf-view/tests/fixtures/reactive_browser.py"))
            .arg("");
    } else {
        let driver = std::env::var_os("RF_PRECOGNITION_CHROMEDRIVER")
            .expect("set RF_PRECOGNITION_CHROMEDRIVER");
        browser
            .arg(manifest.join("tests/fixtures/precognition_browser.py"))
            .arg(driver);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(60),
        browser.arg(origin).kill_on_drop(true).output(),
    )
    .await
    .expect("browser test deadline")
    .expect("run Python fixture");
    server.abort();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(fixture.writes.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.file_requests.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.mixed_requests.load(Ordering::SeqCst), 4);
    assert_eq!(fixture.blocked_file_leaks.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.forbidden.load(Ordering::SeqCst), 1);
}
