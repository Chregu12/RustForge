use axum::{
    body::Body,
    extract::Request,
    http::{header, request::Parts, StatusCode},
    middleware::{self, Next},
    routing::{get, post},
    Extension, Json, Router,
};
use rf::{
    web::{
        current_csrf_token,
        sessions::{in_session_scope, session_scope_with, SessionConfig, SessionMiddleware},
        CsrfConfig, CsrfMiddleware, CsrfOriginPolicy,
    },
    Application, Auth, GlobalRouter, Session,
};
use rf_auth::{Claims, JwtManager};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, task::JoinHandle};

const ORIGIN: &str = "https://app.example.test";
const SESSION_ACCOUNT: &str = "test.verified_account";

struct Server {
    url: String,
    task: JoinHandle<()>,
    client: reqwest::Client,
}

impl Server {
    async fn start(application: Application) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, application.into_router())
                .await
                .unwrap();
        });
        let client = rf_tls::http_client_builder()
            .unwrap()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        Self {
            url: format!("http://{addr}"),
            task,
            client,
        }
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.get(format!("{}{path}", self.url))
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.post(format!("{}{path}", self.url))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn cookie(response: &reqwest::Response) -> String {
    let cookies = response.headers().get_all(header::SET_COOKIE);
    let mut values = cookies.iter();
    let value = values.next().unwrap().to_str().unwrap();
    assert!(
        values.next().is_none(),
        "the request used more than one session"
    );
    assert!(value.contains("HttpOnly"));
    value.split(';').next().unwrap().to_owned()
}

async fn json_body(response: reqwest::Response) -> Value {
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

async fn snapshot() -> Json<Value> {
    let prior = Auth::id();
    rf_auth::middleware::with_request_auth_scope(Request::new(Body::empty()), |_| async {
        assert!(
            Auth::guest(),
            "a separately dispatched request inherited identity"
        );
    })
    .await;
    assert_eq!(Auth::id(), prior);
    let token = current_csrf_token().unwrap();
    assert_eq!(rf::csrf_token(), token.token());
    Json(json!({
        "id": prior,
        "session_account": Session::get(SESSION_ACCOUNT),
        "token": token.token(),
    }))
}

async fn resolve_session(_: Parts) -> Result<Option<Value>, StatusCode> {
    let user = Session::get(SESSION_ACCOUNT).and_then(|id| id.as_u64());
    Ok(user
        .filter(|id| *id == 11)
        .map(|id| json!({"id": id, "name": "Alice"})))
}

async fn login(Json(input): Json<Value>) -> StatusCode {
    if input["password"] != "fixture-password" {
        return StatusCode::UNAUTHORIZED;
    }
    // Only a successful fixture credential check establishes this account.
    Session::invalidate();
    Session::put(SESSION_ACCOUNT, json!(11));
    Auth::login(json!({"id": 11, "name": "Alice"})).unwrap();
    StatusCode::NO_CONTENT
}

async fn logout() -> StatusCode {
    Session::invalidate();
    Auth::logout();
    StatusCode::NO_CONTENT
}

#[cfg(feature = "session-sqlite")]
async fn rotate() -> StatusCode {
    if Auth::guest() {
        return StatusCode::UNAUTHORIZED;
    }
    Session::regenerate();
    StatusCode::NO_CONTENT
}

fn config() -> SessionConfig {
    SessionConfig::new()
        .cookie_name("__Host-rf_fixture")
        .session_cookie()
        .secure(true)
}

fn native_app(sessions: SessionMiddleware, jwt: Arc<JwtManager>) -> Application {
    let routes = GlobalRouter::new();
    routes.add_get("/facade", snapshot);
    let bearer = Router::new()
        .route(
            "/bearer",
            get(snapshot).route_layer(middleware::from_fn(rf::require_auth)),
        )
        .route(
            "/bearer-with",
            get(snapshot).route_layer(middleware::from_fn(rf_auth::require_auth_with(jwt.clone()))),
        )
        .route_layer(middleware::from_fn(|req: Request, next: Next| async move {
            let had_browser_user = Auth::id() == Some(11);
            let response = next.run(req).await;
            assert!(had_browser_user);
            assert_eq!(Auth::id(), Some(11), "JWT identity outlived its guard");
            response
        }))
        .layer(Extension(jwt));
    let native = Router::new()
        .route("/native", get(snapshot))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route(
            "/duplicate",
            get(snapshot).route_layer(middleware::from_fn_with_state(
                sessions.clone(),
                session_scope_with,
            )),
        )
        .merge(bearer);
    #[cfg(feature = "session-sqlite")]
    let native = native.route("/rotate", post(rotate));
    Application::from_routes(&routes)
        .with_web_sessions(
            sessions,
            CsrfMiddleware::with_config(CsrfConfig::new())
                .with_origin_policy(CsrfOriginPolicy::new(ORIGIN).unwrap()),
        )
        .with_verified_auth(resolve_session)
        .merge(native)
}

fn jwt_fixture() -> Arc<JwtManager> {
    Arc::new(JwtManager::new("only-a-local-test-secret-at-least-32-bytes").unwrap())
}

fn credentials(request: reqwest::RequestBuilder, password: &str) -> reqwest::RequestBuilder {
    request
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-user-id", "999")
        .body(json!({"password": password, "id": 999, "role": "admin"}).to_string())
}

#[tokio::test]
async fn facade_and_merged_routes_isolate_clients_and_secure_identity_changes() {
    let jwt = jwt_fixture();
    let sessions = SessionMiddleware::memory(config(), Duration::from_secs(600)).unwrap();
    let server = Server::start(native_app(sessions, jwt.clone())).await;
    let (a, b) = tokio::join!(server.get("/facade").send(), server.get("/native").send());
    let a = a.unwrap();
    let b = b.unwrap();
    let first = cookie(&a);
    let other = cookie(&b);
    assert_ne!(first, other);
    let a = json_body(a).await;
    let b = json_body(b).await;
    assert!(a["id"].is_null());
    assert!(b["id"].is_null());
    let first_token = a["token"].as_str().unwrap();
    assert_ne!(a["token"], b["token"]);

    let blocked = credentials(server.post("/login"), "fixture-password")
        .header(header::COOKIE, &other)
        .header(header::ORIGIN, "https://untrusted.example")
        .header("sec-fetch-site", "cross-site")
        .header("x-csrf-token", first_token)
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);

    let wrong_password = credentials(server.post("/login"), "incorrect")
        .header(header::COOKIE, &first)
        .header("x-csrf-token", first_token)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_password.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(cookie(&wrong_password), first);

    let signed_in = credentials(server.post("/login"), "fixture-password")
        .header(header::COOKIE, &first)
        .header(header::ORIGIN, ORIGIN)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(signed_in.status(), StatusCode::NO_CONTENT);
    let active = cookie(&signed_in);
    assert_ne!(active, first);

    let (owner, guest, former) = tokio::join!(
        server.get("/facade").header(header::COOKIE, &active).send(),
        server.get("/native").header(header::COOKIE, &other).send(),
        server.get("/native").header(header::COOKIE, &first).send(),
    );
    let owner = owner.unwrap();
    assert_eq!(owner.headers()[header::CACHE_CONTROL], "no-store");
    let owner = json_body(owner).await;
    assert_eq!(owner["id"], 11);
    let active_token = owner["token"].as_str().unwrap();
    assert_ne!(active_token, first_token);
    assert!(json_body(guest.unwrap()).await["id"].is_null());
    assert!(json_body(former.unwrap()).await["id"].is_null());

    let claims = Claims::new(92, "jwt@example.test".into(), Vec::new(), 1);
    let bearer = jwt.generate_token(&claims).unwrap();
    for endpoint in ["/bearer", "/bearer-with"] {
        for scheme in ["Bearer", "BEARER", "bearer"] {
            let response = server
                .get(endpoint)
                .header(header::COOKIE, &active)
                .header(header::AUTHORIZATION, format!("{scheme} {bearer}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bearer_body = json_body(response).await;
            assert_eq!(bearer_body["id"], 92);
            assert_eq!(bearer_body["session_account"], 11);
        }
        let duplicate = server
            .get(endpoint)
            .header(header::COOKIE, &active)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::AUTHORIZATION, format!("bearer {bearer}"))
            .send()
            .await
            .unwrap();
        assert_eq!(duplicate.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(duplicate.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let combined = server
            .get(endpoint)
            .header(header::COOKIE, &active)
            .header(
                header::AUTHORIZATION,
                format!("Bearer {bearer}, Bearer {bearer}"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(combined.status(), StatusCode::UNAUTHORIZED);
        let invalid = server
            .get(endpoint)
            .header(header::COOKIE, &active)
            .bearer_auth("invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
    }

    let rejected_logout = server
        .post("/logout")
        .header(header::COOKIE, &active)
        .header("x-csrf-token", first_token)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_logout.status(), StatusCode::FORBIDDEN);
    let still_logged_in = server
        .get("/native")
        .header(header::COOKIE, &active)
        .send()
        .await
        .unwrap();
    assert_eq!(json_body(still_logged_in).await["id"], 11);
    let logged_out = server
        .post("/logout")
        .header(header::COOKIE, &active)
        .header("x-csrf-token", active_token)
        .send()
        .await
        .unwrap();
    assert_eq!(logged_out.status(), StatusCode::NO_CONTENT);
    assert_ne!(cookie(&logged_out), active);
    let replay = server
        .get("/facade")
        .header(header::COOKIE, active)
        .send()
        .await
        .unwrap();
    assert!(json_body(replay).await["id"].is_null());

    let duplicate = server.get("/duplicate").send().await.unwrap();
    assert_eq!(duplicate.status(), StatusCode::INTERNAL_SERVER_ERROR);
    cookie(&duplicate);
    assert!(!rf_auth::in_auth_scope());
    assert!(!in_session_scope());
}

#[cfg(feature = "session-sqlite")]
#[tokio::test]
async fn sqlite_application_reopens_the_session_and_token_after_shutdown() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::time::{SystemTime, UNIX_EPOCH};

    let directory = std::env::temp_dir().join(format!(
        "rf-web-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let options = SqliteConnectOptions::new()
        .filename(directory.join("sessions.sqlite"))
        .create_if_missing(true);
    let open = || {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
    };
    let lifetime = Duration::from_secs(600);
    let pool = open().await.unwrap();
    let session = SessionMiddleware::sqlite(pool.clone(), "rf-fixture", config(), lifetime)
        .await
        .unwrap();
    let server = Server::start(native_app(session, jwt_fixture())).await;

    let first = server.get("/facade").send().await.unwrap();
    let original = cookie(&first);
    let first = json_body(first).await;
    let logged_in = credentials(server.post("/login"), "fixture-password")
        .header(header::COOKIE, original)
        .header("x-csrf-token", first["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(logged_in.status(), StatusCode::NO_CONTENT);
    let current = cookie(&logged_in);
    let protected = server
        .get("/native")
        .header(header::COOKIE, &current)
        .send()
        .await
        .unwrap();
    let before = json_body(protected).await;
    assert_eq!(before["id"], 11);
    drop(server);
    pool.close().await;

    let reopened = open().await.unwrap();
    let session = SessionMiddleware::sqlite(reopened.clone(), "rf-fixture", config(), lifetime)
        .await
        .unwrap();
    let server = Server::start(native_app(session, jwt_fixture())).await;
    let protected = server
        .get("/facade")
        .header(header::COOKIE, &current)
        .send()
        .await
        .unwrap();
    assert_eq!(json_body(protected).await, before);
    let rotated = server
        .post("/rotate")
        .header(header::COOKIE, &current)
        .header("x-csrf-token", before["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), StatusCode::NO_CONTENT);
    let renewed = cookie(&rotated);
    assert_ne!(renewed, current);
    let stale = server
        .get("/native")
        .header(header::COOKIE, current)
        .send()
        .await
        .unwrap();
    assert!(json_body(stale).await["id"].is_null());
    let protected = server
        .get("/facade")
        .header(header::COOKIE, &renewed)
        .send()
        .await
        .unwrap();
    let after = json_body(protected).await;
    assert_eq!(after["id"], 11);
    assert_ne!(after["token"], before["token"]);

    let logged_out = server
        .post("/logout")
        .header(header::COOKIE, &renewed)
        .header("x-csrf-token", after["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(logged_out.status(), StatusCode::NO_CONTENT);
    let replay = server
        .get("/native")
        .header(header::COOKIE, renewed)
        .send()
        .await
        .unwrap();
    assert!(json_body(replay).await["id"].is_null());
    drop(server);
    reopened.close().await;
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn scaffolding_browser_auth_projects_only_verified_accounts_without_another_session() {
    use rf::web::load_verified_auth;
    use rf_auth_scaffolding::{
        auth_routes, handlers::AuthState, AuthConfig, AuthService, AuthenticatedUser, RequireAuth,
    };

    let service = AuthService::connect(
        AuthConfig {
            app_url: ORIGIN.into(),
            ..AuthConfig::default()
        },
        "sqlite::memory:",
    )
    .await
    .unwrap();
    let state = Arc::new(AuthState { service });
    let verified = Router::new()
        .route(
            "/profile",
            get(|| async {
                assert!(!in_session_scope());
                Json(Auth::user::<Value>().unwrap())
            }),
        )
        .route_layer(middleware::from_fn(load_verified_auth(
            |parts: Parts| async move { Ok(parts.extensions.get::<AuthenticatedUser>().cloned()) },
        )))
        .route_layer(middleware::from_fn(RequireAuth::layer))
        .layer(Extension(state.clone()));
    let app = Application::from_router(auth_routes().with_state(state))
        .with_auth_scope()
        .merge(verified);
    let server = Server::start(app).await;
    let registration = "name=Alice&email=alice%40example.test&password=Passphrase42&password_confirmation=Passphrase42";
    let credentials = "email=alice%40example.test&password=Passphrase42";
    let request = server
        .post("/register")
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(registration)
        .send()
        .await
        .unwrap();
    assert_eq!(request.status(), StatusCode::SEE_OTHER);

    let denied = server
        .post("/login")
        .header(header::ORIGIN, "https://foreign.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(credentials)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(denied.headers().get(header::SET_COOKIE).is_none());

    let logged_in = server
        .post("/login")
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(credentials)
        .send()
        .await
        .unwrap();
    assert_eq!(logged_in.status(), StatusCode::SEE_OTHER);
    let browser_cookie = cookie(&logged_in);
    assert!(browser_cookie.starts_with("__Host-rf_auth="));
    let profile = server
        .get("/profile")
        .header(header::COOKIE, &browser_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(profile.status(), StatusCode::OK);
    assert!(profile.headers().get(header::SET_COOKIE).is_none());
    let account = json_body(profile).await;
    assert_eq!(account["email"], "alice@example.test");
    assert!(account["id"].is_string());
    assert!(account.get("password").is_none());
    let unverified = server
        .get("/profile")
        .header("x-user-id", account["id"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(unverified.status(), StatusCode::UNAUTHORIZED);

    let denied_logout = server
        .post("/logout")
        .header(header::COOKIE, &browser_cookie)
        .header(header::ORIGIN, "https://foreign.example")
        .send()
        .await
        .unwrap();
    assert_eq!(denied_logout.status(), StatusCode::FORBIDDEN);
    let logout = server
        .post("/logout")
        .header(header::COOKIE, &browser_cookie)
        .header(header::ORIGIN, ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    let replay = server
        .get("/profile")
        .header(header::COOKIE, browser_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn origin_only_web_policy_rejects_token_fallback() {
    let sessions = SessionMiddleware::memory(config(), Duration::from_secs(600)).unwrap();
    let app = Application::from_router(
        Router::new()
            .route("/", get(snapshot))
            .route("/login", post(login)),
    )
    .with_web_sessions(
        sessions,
        CsrfMiddleware::new()
            .with_origin_policy(CsrfOriginPolicy::new(ORIGIN).unwrap().origin_only()),
    );
    let server = Server::start(app).await;
    let response = server.get("/").send().await.unwrap();
    let session = cookie(&response);
    let body = json_body(response).await;
    let rejected = credentials(server.post("/login"), "fixture-password")
        .header(header::COOKIE, &session)
        .header("x-csrf-token", body["token"].as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    let accepted = credentials(server.post("/login"), "fixture-password")
        .header(header::COOKIE, session)
        .header(header::ORIGIN, ORIGIN)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn browser_form_overrides_are_routed_inside_the_session_and_csrf_guards() {
    use axum::{http::Method, routing::patch, Form};
    use rf::{MethodOverride, OriginalMethod};
    use std::collections::HashMap;

    assert!(rf::method_field(&Method::PATCH).unwrap().contains("PATCH"));
    assert!(rf::method_field(&Method::GET).is_none());
    async fn change(
        Extension(original): Extension<OriginalMethod>,
        method: Method,
        Form(values): Form<HashMap<String, String>>,
    ) -> String {
        assert!(in_session_scope());
        format!("{} {} {}", original.0, method, values["name"])
    }
    let routes = Router::new()
        .route("/form", get(|| async { rf::csrf_token() }))
        .route("/profile", patch(change));
    let sessions = SessionMiddleware::memory(
        SessionConfig::new().cookie_name("rf_form").secure(false),
        Duration::from_secs(60),
    )
    .unwrap();
    let server = Server::start(
        Application::from_router(routes)
            .with_method_override(MethodOverride::new(1024))
            .with_web_sessions(sessions, CsrfMiddleware::new()),
    )
    .await;
    let form = server.get("/form").send().await.unwrap();
    let session = cookie(&form);
    let token = form.text().await.unwrap();
    let send = |input: &str| {
        server
            .post("/profile")
            .header(header::COOKIE, &session)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("X-CSRF-Token", input)
            .body("_method=PATCH&name=Linux")
    };
    let invalid = send("bad").send().await.unwrap();
    assert!(matches!(invalid.status().as_u16(), 403 | 419));
    let response = send(&token).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "POST PATCH Linux");
    let duplicate = send(&token)
        .body("_method=PATCH&_method=DELETE")
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    assert!(duplicate.headers().contains_key("x-content-type-options"));
}
