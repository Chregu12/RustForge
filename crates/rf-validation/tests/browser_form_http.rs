#![cfg(feature = "browser-forms")]

use axum::{
    extract::State,
    http::StatusCode,
    middleware,
    response::Html,
    routing::{get, post},
    Router,
};
use rf_validation::{
    precognitive_form_request,
    rules::{EmailRule, RequiredRule},
    BrowserFormConfig, BrowserFormConfigError, BrowserFormFeedback, BrowserFormRequest,
    BrowserValidated, FormRequest, FormRequestResult, Rule, ValidationRules,
};
use rf_web::{session_scope_with, CsrfLayer, SessionConfig, SessionMiddleware};
use serde::Deserialize;
use std::{
    net::SocketAddr,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    process::Command,
    task::JoinHandle,
};

#[derive(Deserialize)]
struct Signup {
    email: Option<String>,
}

#[async_trait::async_trait]
impl FormRequest for Signup {
    type Validated = Self;
    fn rules(&self) -> ValidationRules {
        [(
            "email",
            vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)],
        )]
        .into()
    }
    async fn validate(self) -> FormRequestResult<Self::Validated> {
        Ok(self)
    }
}

impl BrowserFormRequest for Signup {
    fn browser_form() -> Result<BrowserFormConfig, BrowserFormConfigError> {
        BrowserFormConfig::new("/signup")?
            .bag("signup")?
            .flash_fields(&["email"])
    }
}

#[derive(Clone)]
struct Fixture {
    csrf: CsrfLayer,
    writes: Arc<AtomicUsize>,
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn signup(State(fixture): State<Fixture>) -> Html<String> {
    let token = fixture.csrf.session_token().unwrap();
    let feedback = BrowserFormFeedback::current("signup");
    assert!(BrowserFormFeedback::current("unrelated").is_none());
    let old = feedback
        .as_ref()
        .and_then(|data| data.old_input.get("email"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let error = feedback
        .as_ref()
        .and_then(|data| data.errors.get("email"))
        .and_then(|errors| errors.first())
        .map(|error| error.message.as_str())
        .unwrap_or_default();
    Html(format!(
        r#"<!doctype html><meta charset="utf-8">
<form action="/signup" method="post">
<input name="_token" value="{token}" type="hidden">
<input id="email" name="email" value="{}">
<input id="password" name="password" type="password">
<button>Sign up</button>
</form>
<output id="email-error">{}</output>"#,
        escape(old),
        escape(error)
    ))
}

async fn submit(
    State(fixture): State<Fixture>,
    BrowserValidated(form): BrowserValidated<Signup>,
) -> StatusCode {
    assert!(form.email.is_some());
    fixture.writes.fetch_add(1, Ordering::SeqCst);
    StatusCode::CREATED
}

struct Server {
    addr: SocketAddr,
    task: JoinHandle<()>,
    writes: Arc<AtomicUsize>,
}

impl Server {
    async fn start() -> Self {
        let csrf = CsrfLayer::new().bind_to_session();
        let writes = Arc::new(AtomicUsize::new(0));
        let sessions =
            SessionMiddleware::memory(SessionConfig::new(), Duration::from_secs(60)).unwrap();
        let fixture = Fixture {
            csrf: csrf.clone(),
            writes: writes.clone(),
        };
        let app = Router::new()
            .route("/signup", get(signup).merge(post(submit).layer(middleware::from_fn(precognitive_form_request::<Signup>))))
            .layer(csrf)
            .layer(middleware::from_fn_with_state(sessions, session_scope_with))
            .route("/browser", get(|| async {
                Html(r#"<!doctype html><meta charset="utf-8"><output id="result">pending</output><script type="module" src="/check.mjs"></script>"#)
            }))
            .route("/check.mjs", get(|| async {
                ([("content-type", "text/javascript")], include_str!("fixtures/browser_form_flow.mjs"))
            }))
            .with_state(fixture);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, task, writes }
    }

    async fn call(&self, method: &str, headers: &str, body: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let wire = format!("{method} /signup HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len());
        stream.write_all(wire.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        (
            headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
            headers.to_owned(),
            body.to_owned(),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[tokio::test]
async fn invalid_native_forms_redirect_once_and_flash_only_allowlisted_inputs() {
    let server = Server::start().await;
    let (200, headers, initial) = server.call("GET", "", "").await else {
        panic!("form did not load");
    };
    let cookie = headers
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let token = initial
        .split_once("name=\"_token\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let browser_headers = format!("Cookie: {cookie}\r\nContent-Type: application/x-www-form-urlencoded\r\nAccept: text/html\r\n");
    let invalid_body = format!("_token={token}&email=%3Cno-at-sign%3E&password=discard-secret");
    let missing_token = server.call("POST", &browser_headers, "email=invalid").await;
    assert_eq!(missing_token.0, 403);
    let preview = server
        .call(
            "POST",
            &format!("{browser_headers}Precognition: true\r\n"),
            &invalid_body,
        )
        .await;
    assert_eq!(preview.0, 422);
    assert!(preview.1.contains("precognition: true"));
    let unflashed = server
        .call("GET", &format!("Cookie: {cookie}\r\n"), "")
        .await;
    assert!(unflashed
        .2
        .contains(r#"<output id="email-error"></output>"#));
    let json = server.call("POST", &format!("Cookie: {cookie}\r\nContent-Type: application/x-www-form-urlencoded\r\nAccept: text/html;q=0.7, application/problem+json\r\n"), &invalid_body).await;
    assert_eq!(json.0, 422);
    assert!(!json.1.contains("location:"));
    let failed = server.call("POST", &browser_headers, &invalid_body).await;
    assert_eq!(failed.0, 303);
    assert!(failed.1.contains("location: /signup"));
    assert!(failed.1.contains("cache-control: no-store"));
    let independent = server.call("GET", "", "").await;
    assert!(!independent.2.contains("no-at-sign"));
    let follow = server
        .call("GET", &format!("Cookie: {cookie}\r\n"), "")
        .await;
    assert!(follow.2.contains("&lt;no-at-sign&gt;") && follow.2.contains("must be a valid email"));
    assert!(!follow.2.contains("discard-secret"));
    let refresh = server
        .call("GET", &format!("Cookie: {cookie}\r\n"), "")
        .await;
    assert!(!refresh.2.contains("no-at-sign"));
    assert_eq!(server.writes.load(Ordering::SeqCst), 0);
    let valid = format!("_token={token}&email=person%40example.test");
    assert_eq!(server.call("POST", &browser_headers, &valid).await.0, 201);
    assert_eq!(server.writes.load(Ordering::SeqCst), 1);
}

#[test]
fn invalid_destinations_and_sensitive_flash_fields_are_rejected() {
    for location in [
        "//example.test",
        "https://example.test",
        "/\\example.test",
        "/#fragment",
    ] {
        assert!(BrowserFormConfig::new(location).is_err(), "{location}");
    }
    assert!(BrowserFormConfig::new("/signup?mode=registration").is_ok());
    for field in [
        "account.password",
        "form._token",
        "secret",
        "entries.*.id",
        "client.api-key",
    ] {
        assert!(
            BrowserFormConfig::new("/signup")
                .unwrap()
                .flash_fields(&[field])
                .is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Python and Playwright Chrome/WebKit"]
async fn browser_follows_redirect_and_discards_flash_on_refresh() {
    let server = Server::start().await;
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let python = std::env::var_os("RF_PRECOGNITION_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        Command::new(python)
            .arg(manifest.join("../rf-view/tests/fixtures/reactive_browser.py"))
            .arg("")
            .arg(format!("http://{}", server.addr))
            .arg("/browser")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(server.writes.load(Ordering::SeqCst), 0);
}
