use std::sync::{Arc, Mutex};

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{Method, StatusCode},
    Json, Router,
};
use rf_dusk::{Browser, BrowserConfig, BrowserType, DuskError};
use serde_json::{json, Value};

#[derive(Debug)]
struct Command {
    method: Method,
    path: String,
    body: Value,
}

#[derive(Default)]
struct DriverState {
    commands: Vec<Command>,
    checked: bool,
}

struct MockDriver {
    url: String,
    state: Arc<Mutex<DriverState>>,
    server: tokio::task::JoinHandle<()>,
}

impl MockDriver {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/wd/hub", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(DriverState::default()));
        let app = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&state));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, state, server }
    }

    fn config(&self, kind: BrowserType) -> BrowserConfig {
        BrowserConfig::new()
            .browser_type(kind)
            .webdriver_url(&self.url)
            .base_url("https://application.example")
    }
}

impl Drop for MockDriver {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn handle(
    State(state): State<Arc<Mutex<DriverState>>>,
    request: Request,
) -> (StatusCode, Json<Value>) {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 65_536).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let path = parts.uri.path().strip_prefix("/wd/hub").unwrap();
    let mut state = state.lock().unwrap();
    let mut status = StatusCode::OK;
    let value = match (parts.method.clone(), path) {
        (Method::POST, "/session") => json!({"sessionId": "dusk", "capabilities": {}}),
        (Method::POST, "/session/dusk/url")
            if body["url"] == "https://application.example/broken" =>
        {
            status = StatusCode::INTERNAL_SERVER_ERROR;
            json!({"error": "unknown error", "message": "navigation rejected with confidential relay detail", "stacktrace": ""})
        }
        (
            Method::POST,
            "/session/dusk/timeouts"
            | "/session/dusk/url"
            | "/session/dusk/back"
            | "/session/dusk/forward"
            | "/session/dusk/refresh",
        ) => Value::Null,
        (Method::GET, "/session/dusk/url") => json!("https://application.example/report"),
        (Method::GET, "/session/dusk/title") => json!("Mock report"),
        (Method::GET, "/session/dusk/source") => json!("<main>Summary</main>"),
        (Method::POST, "/session/dusk/element") => match body["value"].as_str() {
            Some("#missing") => {
                status = StatusCode::NOT_FOUND;
                json!({"error": "no such element", "message": "fixture missing", "stacktrace": ""})
            }
            Some("#checkbox") => json!({"element-6066-11e4-a52e-4f735466cecf": "checkbox"}),
            _ => json!({"element-6066-11e4-a52e-4f735466cecf": "element"}),
        },
        (Method::GET, "/session/dusk/element/checkbox/selected") => json!(state.checked),
        (Method::POST, "/session/dusk/element/checkbox/click") => {
            state.checked = !state.checked;
            Value::Null
        }
        (
            Method::POST,
            "/session/dusk/element/element/click"
            | "/session/dusk/element/element/clear"
            | "/session/dusk/element/element/value",
        ) => Value::Null,
        (Method::GET, "/session/dusk/element/element/property/value") => json!("hello"),
        (Method::GET, "/session/dusk/element/element/text") => json!("Summary"),
        (Method::GET, "/session/dusk/element/element/displayed") => json!(true),
        (Method::POST, "/session/dusk/execute/sync") => json!({"script_result": 42}),
        (Method::GET, "/session/dusk/screenshot") => json!("AQID"),
        (Method::DELETE, "/session/dusk") => Value::Null,
        _ => panic!(
            "unexpected WebDriver command {} {}",
            parts.method, parts.uri
        ),
    };
    state.commands.push(Command {
        method: parts.method,
        path: path.to_owned(),
        body,
    });
    (status, Json(json!({"value": value})))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preserves_browser_selection_and_headless_capabilities() {
    let server = MockDriver::start().await;
    for (kind, name, options, headless_arg, headless) in [
        (
            BrowserType::Chrome,
            "chrome",
            Some("goog:chromeOptions"),
            Some("--headless"),
            true,
        ),
        (
            BrowserType::Chrome,
            "chrome",
            Some("goog:chromeOptions"),
            Some("--headless"),
            false,
        ),
        (
            BrowserType::Firefox,
            "firefox",
            Some("moz:firefoxOptions"),
            Some("-headless"),
            true,
        ),
        (BrowserType::Safari, "safari", None, None, true),
        (
            BrowserType::Edge,
            "MicrosoftEdge",
            Some("ms:edgeOptions"),
            Some("--headless"),
            true,
        ),
    ] {
        let browser = Browser::with_config(server.config(kind).headless(headless))
            .await
            .unwrap();
        browser.quit().await.unwrap();
        let state = server.state.lock().unwrap();
        let session = state
            .commands
            .iter()
            .rev()
            .find(|command| command.path == "/session")
            .unwrap();
        let cap = &session.body["capabilities"]["alwaysMatch"];
        assert_eq!(cap["browserName"], name);
        if let (Some(options), Some(headless_arg)) = (options, headless_arg) {
            let args = cap[options]["args"].as_array().unwrap();
            assert_eq!(args.contains(&json!(headless_arg)), headless);
        } else {
            assert!(cap.get("goog:chromeOptions").is_none());
            assert!(cap.get("moz:firefoxOptions").is_none());
            assert!(cap.get("ms:edgeOptions").is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_navigation_interaction_and_assertion_commands_over_webdriver() {
    let server = MockDriver::start().await;
    let screens = tempfile::tempdir().unwrap();
    let browser = Browser::with_config(
        server
            .config(BrowserType::Chrome)
            .screenshot_dir(screens.path().to_str().unwrap()),
    )
    .await
    .unwrap();

    browser.visit("/report").await.unwrap();
    browser.assert_path_is("/report").await.unwrap();
    browser.assert_title("Mock report").await.unwrap();
    browser.wait_for_text("Summary").await.unwrap();
    browser.wait_for("#submit").await.unwrap();
    browser.click("#submit").await.unwrap();
    browser.type_text("#field", "typed").await.unwrap();
    browser.clear_and_type("#field", "hello").await.unwrap();
    browser.press_enter("#field").await.unwrap();
    browser.assert_input_value("#field", "hello").await.unwrap();
    browser.assert_visible("#field").await.unwrap();
    browser.check("#checkbox").await.unwrap();
    browser.uncheck("#checkbox").await.unwrap();
    browser.select("#select", "one").await.unwrap();
    browser.back().await.unwrap();
    browser.forward().await.unwrap();
    browser.refresh().await.unwrap();
    assert_eq!(
        browser.execute_script("return 42").await.unwrap(),
        json!({"script_result": 42})
    );
    assert_eq!(browser.screenshot("page").await.unwrap(), [1, 2, 3]);
    assert_eq!(
        std::fs::read(screens.path().join("page.png")).unwrap(),
        [1, 2, 3]
    );

    browser.assert_not_present("#missing").await.unwrap();
    assert!(
        matches!(browser.click("#missing").await, Err(DuskError::ElementNotFound(selector)) if selector == "Requested element")
    );
    assert!(
        matches!(browser.visit("/broken").await, Err(DuskError::BrowserError(message)) if message == "WebDriver command failed")
    );
    browser.quit().await.unwrap();
    browser.quit().await.unwrap();
    assert!(
        matches!(browser.title().await, Err(DuskError::BrowserError(message)) if message == "Browser closed")
    );

    let state = server.state.lock().unwrap();
    let commands = &state.commands;
    assert!(commands
        .iter()
        .any(|command| command.path == "/session/dusk/element"
            && command.body["value"] == "#missing"));
    assert!(commands
        .iter()
        .any(|command| command.path == "/session/dusk/url"
            && command.body["url"] == "https://application.example/broken"));
    assert!(commands.iter().any(|command| command.method == Method::POST
        && command.path == "/session/dusk/url"
        && command.body["url"] == "https://application.example/report"));
    assert!(commands
        .iter()
        .any(|command| command.path == "/session/dusk/element"
            && command.body
                == json!({"using": "css selector", "value": "#select option[value=\"one\"]"})));
    assert!(commands.iter().any(
        |command| command.path == "/session/dusk/element/element/value"
            && command.body["text"] == "hello"
    ));
    assert_eq!(
        commands
            .iter()
            .filter(|c| c.path == "/session/dusk/element/checkbox/click")
            .count(),
        2
    );
    assert_eq!(
        commands
            .iter()
            .filter(|c| c.method == Method::DELETE && c.path == "/session/dusk")
            .count(),
        1
    );
}
