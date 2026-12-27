#![cfg(feature = "spa-session")]

use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::{header, Method, StatusCode},
    middleware::{from_fn, Next},
    response::Response,
    routing::{get, post},
    Extension, Json, Router,
};
use rf_sanctum::{
    middleware::require_abilities,
    spa::{session_csrf_cookie, SpaSession},
    LoadFromToken, SanctumConfig, SanctumError, SanctumGuard, TokenRepository, Tokenable,
};
use rf_web::{SessionConfig, SessionMiddleware};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use time::{Duration as TimeDuration, OffsetDateTime};
use tower::ServiceExt;

const ORIGIN: &str = "https://api.example.test";
const FRONTEND: &str = "https://spa.example.test";
const COOKIE: &str = "__Host-rf_session";

struct Account(i64);

#[async_trait::async_trait]
impl LoadFromToken for Account {
    fn expected_tokenable_type() -> &'static str {
        "Account"
    }

    async fn load_from_token(id: i64, db: &DatabaseConnection) -> Result<Self, SanctumError> {
        db.query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT id FROM accounts WHERE id = $1",
            [id.into()],
        ))
        .await?
        .map(|row| row.try_get("", "id").map(Self))
        .transpose()?
        .ok_or(SanctumError::Unauthenticated)
    }
}

impl Tokenable for Account {
    fn tokenable_type() -> &'static str {
        "Account"
    }

    fn tokenable_id(&self) -> i64 {
        self.0
    }
}

async fn login(Json(body): Json<Value>) -> Response {
    use axum::response::IntoResponse;

    if body["password"] != "only-a-local-fixture" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match SpaSession::login(1) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

async fn logout() -> impl axum::response::IntoResponse {
    SpaSession::logout().map(|()| StatusCode::NO_CONTENT)
}

async fn profile(auth: SanctumGuard<Account>) -> Json<Value> {
    Json(json!({
        "id": auth.user.0,
        "session": auth.is_cookie_auth(),
        "read": auth.can("read"),
        "admin": auth.can("admin"),
    }))
}

async fn load_token_for_abilities(
    _auth: SanctumGuard<Account>,
    request: Request,
    next: Next,
) -> Response {
    next.run(request).await
}

async fn app(db: Arc<DatabaseConnection>) -> Router {
    let spa = SpaSession::new(ORIGIN)
        .unwrap()
        .allow_origin(FRONTEND)
        .unwrap();
    let cookie = SessionConfig::new()
        .cookie_name(COOKIE)
        .secure(true)
        .session_cookie();
    let sessions = SessionMiddleware::postgres(
        db.get_postgres_connection_pool().clone(),
        "sanctum-accounts",
        cookie,
        Duration::from_secs(60),
    )
    .await
    .unwrap();
    let browser = Router::new()
        .route("/sanctum/csrf-cookie", get(session_csrf_cookie))
        .route("/login", post(login))
        .route("/logout", post(logout));
    let read_token = Router::new()
        .route("/token/read", get(|| async { StatusCode::NO_CONTENT }))
        .route_layer(from_fn(require_abilities(vec!["read"])))
        .route_layer(from_fn(load_token_for_abilities));
    let admin_token = Router::new()
        .route("/token/admin", get(|| async { StatusCode::NO_CONTENT }))
        .route_layer(from_fn(require_abilities(vec!["admin"])))
        .route_layer(from_fn(load_token_for_abilities));
    let protected = Router::new()
        .route("/profile", get(profile).post(profile))
        .merge(read_token)
        .merge(admin_token);
    spa.browser_routes(browser, sessions.clone())
        .merge(spa.protect(protected, sessions))
        .layer(Extension(db))
        .layer(Extension(
            SanctumConfig::new().with_transient_tokens(false).with_expiration(TimeDuration::hours(1)),
        ))
        // An unrelated bare i64 must never become an authenticated account.
        .layer(Extension(1_i64))
}

#[derive(Clone, Copy, Default)]
struct Headers<'a> {
    cookie: Option<&'a str>,
    token: Option<&'a str>,
    authorization: Option<&'a str>,
    origin: Option<&'a str>,
    fetch_site: Option<&'a str>,
}

async fn call(app: &Router, method: Method, path: &str, fields: Headers<'_>) -> Response {
    let mut request = Request::builder().method(method).uri(path);
    for (key, value) in [
        ("cookie", fields.cookie),
        ("x-xsrf-token", fields.token),
        ("authorization", fields.authorization),
        ("origin", fields.origin),
        ("sec-fetch-site", fields.fetch_site),
    ] {
        if let Some(value) = value {
            request = request.header(key, value);
        }
    }
    let body = if path == "/login" {
        request = request.header(header::CONTENT_TYPE, "application/json");
        Body::from(r#"{"password":"only-a-local-fixture"}"#)
    } else {
        Body::empty()
    };
    app.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

fn cookie(response: &Response) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(&format!("{COOKIE}=")))
        .map(|value| {
            assert!(value.contains("; HttpOnly"));
            assert!(value.contains("; Secure"));
            assert!(value.contains("; SameSite=Lax"));
            value.split(';').next().unwrap().to_owned()
        })
        .expect("session cookie")
}

async fn csrf(app: &Router, headers: Headers<'_>) -> (String, String) {
    let response = call(app, Method::GET, "/sanctum/csrf-cookie", headers).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let token = response.headers()["x-xsrf-token"]
        .to_str()
        .unwrap()
        .to_owned();
    let xsrf_cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("XSRF-TOKEN="))
        .unwrap();
    assert!(xsrf_cookie.starts_with(&format!("XSRF-TOKEN={token};")));
    assert!(!xsrf_cookie.contains("; HttpOnly"));
    (cookie(&response), token)
}

async fn json_response(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn open(url: &str, schema: &str) -> Arc<DatabaseConnection> {
    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema).sqlx_logging(false);
    Arc::new(Database::connect(options).await.unwrap())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and RF_SANCTUM_TEST_POSTGRES_URL"]
async fn postgres_sanctum_session_and_bearer_http() {
    let url =
        std::env::var("RF_SANCTUM_TEST_POSTGRES_URL").expect("provide a PostgreSQL test database");
    let admin = Database::connect(&url).await.unwrap();
    // The schema identifier is generated locally with a fixed prefix and hex suffix.
    let schema = format!("rf_sanctum_{:016x}", rand::random::<u64>());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let db = open(&url, &schema).await;
    db.execute_unprepared(include_str!(
        "../migrations/create_personal_access_tokens.sql"
    ))
    .await
    .unwrap();
    db.execute_unprepared(include_str!("../migrations/add_device_tracking.sql"))
        .await
        .unwrap();
    db.execute_unprepared(
        "CREATE TABLE accounts (id BIGINT PRIMARY KEY); INSERT INTO accounts VALUES (1), (2)",
    )
    .await
    .unwrap();

    let repo = TokenRepository::new(&db);
    let pat = repo
        .create("Account", 2, "local client", vec!["read".to_owned()], None)
        .await
        .unwrap();
    let expired_pat = repo
        .create(
            "Account",
            2,
            "expired client",
            vec!["read".to_owned()],
            Some(OffsetDateTime::now_utc() - TimeDuration::minutes(1)),
        )
        .await
        .unwrap();
    let other_owner = repo
        .create(
            "Robot",
            2,
            "another owner namespace",
            vec!["read".into()],
            None,
        )
        .await
        .unwrap();
    let old_token = repo
        .create("Account", 2, "old client", vec!["read".into()], None)
        .await
        .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE personal_access_tokens SET created_at=now() - interval '2 days' WHERE id=$1",
        [old_token.token.id.into()],
    ))
    .await
    .unwrap();
    let wrong_type = format!("Bearer {}", other_owner.bearer_token());
    let too_old = format!("Bearer {}", old_token.bearer_token());
    let wrong_id = format!("Bearer {}|{}", other_owner.token.id, pat.access_token);
    let structured = format!("Bearer {}", pat.bearer_token());
    let valid_token = format!("Bearer sanctum_{}", pat.access_token);
    let expired_token = format!("Bearer {}", expired_pat.access_token);
    let first_app = app(db.clone()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_app = first_app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, server_app).await.unwrap() });
    for (credential, status) in [
        (structured.as_str(), 200),
        (wrong_type.as_str(), 401),
        (wrong_id.as_str(), 401),
        (too_old.as_str(), 401),
    ] {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let response = tokio::time::timeout(Duration::from_secs(8), async {
            let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
            connection.write_all(format!(
                "GET /profile HTTP/1.1\r\nHost: {address}\r\nAuthorization: {credential}\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
            let mut response = String::new();
            connection.read_to_string(&mut response).await.unwrap();
            response
        }).await.unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status} ")),
            "{response}"
        );
    }
    server.abort();
    let _ = server.await;
    let model = repo.find_by_token(&pat.token.token).await.unwrap().unwrap();
    assert!(model.last_used_at.is_some());
    assert!(repo
        .find_by_token(&other_owner.token.token)
        .await
        .unwrap()
        .unwrap()
        .last_used_at
        .is_none());

    let browser = Headers {
        origin: Some(FRONTEND),
        fetch_site: Some("same-site"),
        ..Headers::default()
    };
    let (anon_cookie, anon_csrf) = csrf(&first_app, browser).await;
    assert_eq!(
        call(&first_app, Method::GET, "/profile", browser)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(
            &first_app,
            Method::POST,
            "/login",
            Headers {
                cookie: Some(&anon_cookie),
                ..browser
            }
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &first_app,
            Method::POST,
            "/login",
            Headers {
                authorization: Some(&valid_token),
                ..browser
            }
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    let login = call(
        &first_app,
        Method::POST,
        "/login",
        Headers {
            cookie: Some(&anon_cookie),
            token: Some(&anon_csrf),
            ..browser
        },
    )
    .await;
    assert_eq!(login.status(), StatusCode::NO_CONTENT);
    let signed_in_cookie = cookie(&login);
    assert_ne!(anon_cookie, signed_in_cookie);
    let signed_in = Headers {
        cookie: Some(&signed_in_cookie),
        ..browser
    };
    let (_, signed_in_csrf) = csrf(&first_app, signed_in).await;
    assert_ne!(anon_csrf, signed_in_csrf);
    assert_eq!(
        call(
            &first_app,
            Method::GET,
            "/profile",
            Headers {
                cookie: Some(&anon_cookie),
                ..browser
            }
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    let response = call(&first_app, Method::GET, "/profile", signed_in).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_response(response).await,
        json!({"id": 1, "session": true, "read": false, "admin": false})
    );
    assert_eq!(
        call(&first_app, Method::GET, "/token/read", signed_in)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for headers in [
        Headers {
            token: Some(&anon_csrf),
            ..signed_in
        },
        Headers {
            token: Some(&signed_in_csrf),
            origin: Some("https://untrusted.example.test"),
            ..signed_in
        },
        Headers {
            token: Some(&signed_in_csrf),
            fetch_site: Some("cross-site"),
            ..signed_in
        },
        Headers {
            token: Some(&signed_in_csrf),
            origin: None,
            fetch_site: None,
            ..signed_in
        },
    ] {
        assert_eq!(
            call(&first_app, Method::POST, "/profile", headers)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let same_origin = Headers {
        origin: None,
        fetch_site: Some("same-origin"),
        ..signed_in
    };
    assert_eq!(
        call(&first_app, Method::GET, "/profile", same_origin)
            .await
            .status(),
        StatusCode::OK
    );

    let bearer = Headers {
        authorization: Some(&valid_token),
        cookie: Some(&signed_in_cookie),
        ..Headers::default()
    };
    let response = call(&first_app, Method::POST, "/profile", bearer).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        json_response(response).await,
        json!({"id": 2, "session": false, "read": true, "admin": false})
    );
    assert_eq!(
        call(&first_app, Method::GET, "/token/read", bearer)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&first_app, Method::GET, "/token/admin", bearer)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for authorization in [
        "Basic fixture",
        "Bearer",
        "Bearer invalid-fixture",
        expired_token.as_str(),
    ] {
        let response = call(
            &first_app,
            Method::GET,
            "/profile",
            Headers {
                authorization: Some(authorization),
                ..signed_in
            },
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    drop(first_app);
    db.get_postgres_connection_pool().close().await;

    let db = open(&url, &schema).await;
    let restarted = app(db.clone()).await;
    let signed_in = Headers {
        token: Some(&signed_in_csrf),
        ..signed_in
    };
    assert_eq!(
        call(&restarted, Method::POST, "/profile", signed_in)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(&restarted, Method::GET, "/token/read", bearer)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    let repo = TokenRepository::new(&db);
    let default_expired = repo
        .create("Account", 2, "global expiry", vec!["read".into()], None)
        .await
        .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE personal_access_tokens SET created_at=now() - interval '8 hours' WHERE id=$1",
        [default_expired.token.id.into()],
    ))
    .await
    .unwrap();
    let cutoff = SanctumConfig::new().with_expiration(TimeDuration::hours(1));
    assert_eq!(
        repo.prune_expired_with_config(&cutoff, TimeDuration::hours(1))
            .await
            .unwrap(),
        2
    );
    assert!(repo
        .find_by_token(&default_expired.token.token)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .find_by_token(&expired_pat.token.token)
        .await
        .unwrap()
        .is_some());
    assert_eq!(repo.prune_unused_tokens(1).await.unwrap(), 0);
    assert!(repo
        .find_by_token(&old_token.token.token)
        .await
        .unwrap()
        .is_none());
    Account(1).revoke_token(pat.token.id, &db).await.unwrap();
    Account(2)
        .revoke_token(other_owner.token.id, &db)
        .await
        .unwrap();
    assert!(repo
        .find_by_token(&other_owner.token.token)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        call(&restarted, Method::GET, "/token/read", bearer)
            .await
            .status(),
        StatusCode::NO_CONTENT,
    );
    Account(2).revoke_token(pat.token.id, &db).await.unwrap();
    assert_eq!(
        call(
            &restarted,
            Method::GET,
            "/profile",
            Headers {
                authorization: Some(&valid_token),
                ..signed_in
            }
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&restarted, Method::POST, "/logout", signed_in)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call(&restarted, Method::GET, "/profile", signed_in)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let (cookie_before_login, token_before_login) = csrf(&restarted, browser).await;
    let second_login = call(
        &restarted,
        Method::POST,
        "/login",
        Headers {
            cookie: Some(&cookie_before_login),
            token: Some(&token_before_login),
            ..browser
        },
    )
    .await;
    assert_eq!(second_login.status(), StatusCode::NO_CONTENT);
    let second_cookie = cookie(&second_login);
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "UPDATE rf_web_sessions SET expires_at = '-infinity' WHERE namespace = 'sanctum-accounts' AND id = $1",
        [second_cookie.strip_prefix(&format!("{COOKIE}=")).unwrap().into()],
    )).await.unwrap();
    assert_eq!(
        call(
            &restarted,
            Method::GET,
            "/profile",
            Headers {
                cookie: Some(&second_cookie),
                ..browser
            }
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );

    drop(restarted);
    db.get_postgres_connection_pool().close().await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    admin.close().await.unwrap();
}

#[test]
fn spa_requires_https_origins_and_trusted_scope() {
    for invalid in [
        "http://api.example.test",
        "/",
        "https://api.example.test/path",
        "https://user@api.example.test",
        "https://api.example.test/?q=1",
        "https://api.example.test/#anchor",
    ] {
        assert!(SpaSession::new(invalid).is_err(), "{invalid}");
    }
    assert!(SpaSession::new(ORIGIN).is_ok());
    assert!(SpaSession::login(1).is_err());
    assert!(SpaSession::logout().is_err());
}
