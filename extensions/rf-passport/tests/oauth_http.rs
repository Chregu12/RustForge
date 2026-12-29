use axum::{
    extract::{Request, State},
    middleware::{from_fn, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Form, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use http::StatusCode;
use rf_passport::{
    authorization_endpoint, decide_device_authorization, generate_code_challenge,
    inspect_device_authorization, list_tokens, oauth_routes_with_device_clients,
    ApprovedAuthorization, AuthorizationCodeGrant, AuthorizationCodeTokenRequest,
    AuthorizationRequest, ClientRepository, CodeChallengeMethod, DatabaseExtension,
    DeviceAuthorization, DeviceClients, MachineClients, PassportAuth, PassportClientAuth,
    PassportConfig, PassportState, PassportUserAuth, Scope, ScopeRepository,
};
use sea_orm::{ConnectOptions, ConnectionTrait, Database};
use serde_json::{json, Value};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const REDIRECT: &str = "http://127.0.0.1:43101/callback?fixed=yes";

struct Reply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

async fn request(
    server: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &str,
) -> Reply {
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut stream = TcpStream::connect(server).await.unwrap();
        let authorization = auth.map_or(String::new(), |value| format!("Authorization: {value}\r\n"));
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {server}\r\nConnection: close\r\n{authorization}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await.unwrap();
        let end = reply.windows(4).position(|window| window == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&reply[..end]).unwrap();
        let mut lines = head.lines();
        let status = lines.next().unwrap().split_ascii_whitespace().nth(1).unwrap().parse().unwrap();
        let headers = lines.map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        }).collect();
        Reply { status, headers, body: reply[end + 4..].to_vec() }
    }).await.expect("loopback request finished")
}

// Fixture-only consent layer. Authorization_endpoint trusts an extension, never the wire.
async fn approve(request: Request, next: Next) -> Response {
    if request
        .headers()
        .get("authorization")
        .is_none_or(|value| value != "Fixture approved")
    {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let forwarded_parts = parts.clone();
    let form = <Form<AuthorizationRequest> as axum::extract::FromRequest<()>>::from_request(
        Request::from_parts(parts, body),
        &(),
    )
    .await;
    let Form(request) = match form {
        Ok(form) => form,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let mut forwarded = Request::from_parts(forwarded_parts, axum::body::Body::empty());
    forwarded.extensions_mut().insert(ApprovedAuthorization {
        user_id: 42,
        request,
    });
    next.run(forwarded).await
}

async fn whoami(
    State(_): State<PassportState>,
    PassportAuth(user, token): PassportAuth,
) -> axum::Json<Value> {
    axum::Json(json!({"user": user, "scopes": token.get_scopes(), "id": token.id}))
}

fn approval_form(client: i64, method: &str, redirect: &str) -> String {
    let challenge = generate_code_challenge(VERIFIER, &CodeChallengeMethod::S256).unwrap();
    format!("response_type=code&client_id={client}&redirect_uri={redirect}&scope=read%20write&state=return%20%26%20check&code_challenge={challenge}&code_challenge_method={method}")
}

async fn new_code(server: SocketAddr, client: i64) -> String {
    let response = request(
        server,
        "POST",
        "/approve",
        Some("Fixture approved"),
        &approval_form(client, "S256", REDIRECT),
    )
    .await;
    assert_eq!(
        response.status,
        303,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(response.headers["cache-control"], "no-store");
    let location = &response.headers["location"];
    let (code, state) = location
        .strip_prefix(&format!("{REDIRECT}&code="))
        .unwrap()
        .split_once("&state=")
        .unwrap();
    assert_eq!(state, "return%20%26%20check");
    code.to_owned()
}

fn exchange(code: &str, verifier: &str, redirect: &str) -> String {
    format!("grant_type=authorization_code&code={code}&code_verifier={verifier}&redirect_uri={redirect}")
}

fn field<'a>(response: &'a Value, name: &str) -> &'a str {
    response[name].as_str().unwrap()
}

#[tokio::test]
#[ignore = "requires RF_PASSPORT_TEST_PG_URL on loopback"]
async fn postgresql_oauth_http_workflow() {
    let url = std::env::var("RF_PASSPORT_TEST_PG_URL").expect("missing RF_PASSPORT_TEST_PG_URL");
    let host = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .expect("PostgreSQL URL required")
        .split('/')
        .next()
        .unwrap();
    assert!(host.rsplit('@').next().unwrap().starts_with("127.0.0.1:"));
    let admin = Database::connect(&url).await.unwrap();
    let schema = format!(
        "rf_passport_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema.clone());
    let db = Database::connect(options).await.unwrap();
    db.execute_unprepared(include_str!("../migrations/postgres.sql"))
        .await
        .unwrap();
    db.execute_unprepared(include_str!("../migrations/device_authorization.sql"))
        .await
        .unwrap();
    ScopeRepository::register_many(vec![
        Scope::new("read", "Read"),
        Scope::new("write", "Write"),
    ]);
    let repository = ClientRepository::new(&db);
    let (client, secret) = repository
        .create(
            Some(10),
            "First party",
            vec![REDIRECT.into()],
            false,
            false,
            true,
        )
        .await
        .unwrap();
    let basic = format!(
        "Basic {}",
        STANDARD.encode(format!("{}:{}", client.id, secret.unwrap()))
    );
    let (public, _) = repository
        .create(
            None,
            "Public client",
            vec![REDIRECT.into()],
            false,
            false,
            false,
        )
        .await
        .unwrap();
    let (worker, worker_secret) = repository
        .create(None, "Machine worker", Vec::new(), false, false, true)
        .await
        .unwrap();
    let worker_basic = format!(
        "Basic {}",
        STANDARD.encode(format!("{}:{}", worker.id, worker_secret.unwrap()))
    );
    let state = PassportState {
        db: Arc::new(db),
        config: Arc::new(PassportConfig::default()),
    };
    let approval_router = Router::new()
        .route(
            "/approve",
            post(authorization_endpoint).layer(from_fn(approve)),
        )
        .route("/protected", get(whoami))
        .route("/tokens", get(list_tokens))
        .route(
            "/machine",
            get(|PassportClientAuth(token): PassportClientAuth| async move {
                if token.has_scope("read") {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::FORBIDDEN
                }
            }),
        )
        .route(
            "/user-only",
            get(|_user: PassportUserAuth| async move { StatusCode::NO_CONTENT }),
        )
        .layer(Extension(DatabaseExtension(state.db.clone())))
        .with_state(state.clone());
    let app = oauth_routes_with_device_clients(
        state.clone(),
        DeviceAuthorization::new(
            "https://app.example.test/device",
            DeviceClients::default()
                .allow(worker.id, ["read"])
                .allow(public.id, ["read"]),
        )
        .unwrap(),
        MachineClients::default()
            .allow(worker.id, ["read"])
            .allow(public.id, ["read"]),
    )
    .merge(approval_router);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let start = request(
        address,
        "POST",
        "/oauth/device/code",
        Some(&worker_basic),
        "scope=read",
    )
    .await;
    assert_eq!(start.status, 200);
    let start = start.json();
    let device_code = field(&start, "device_code");
    let user_code = field(&start, "user_code");
    let poll = format!("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&device_code={device_code}");
    let client_error = request(address, "POST", "/oauth/token", Some(&basic), &poll).await;
    assert_eq!(client_error.status, 401);
    let early = request(address, "POST", "/oauth/token", Some(&worker_basic), &poll).await;
    assert_eq!(early.json()["error"], "slow_down");
    let allow_poll = || {
        state
            .db
            .execute_unprepared("UPDATE oauth_device_authorizations SET next_poll_at='epoch'")
    };
    allow_poll().await.unwrap();
    let pending = request(address, "POST", "/oauth/token", Some(&worker_basic), &poll).await;
    assert_eq!(pending.json()["error"], "authorization_pending");
    let consent = inspect_device_authorization(&state, user_code)
        .await
        .unwrap();
    assert_eq!(consent.client_id, worker.id);
    assert_eq!(consent.scopes, ["read"]);
    decide_device_authorization(&state, user_code, &consent, 42, true)
        .await
        .unwrap();
    allow_poll().await.unwrap();
    let (first, second) = tokio::join!(
        request(address, "POST", "/oauth/token", Some(&worker_basic), &poll),
        request(address, "POST", "/oauth/token", Some(&worker_basic), &poll),
    );
    let (issued, replay) = if first.status == 200 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(issued.status, 200);
    assert_eq!(replay.json()["error"], "invalid_grant");
    let issued = issued.json();
    let bearer = format!("Bearer {}", field(&issued, "access_token"));
    assert_eq!(
        request(address, "GET", "/user-only", Some(&bearer), "")
            .await
            .status,
        204
    );

    let denied = request(
        address,
        "POST",
        "/oauth/device/code",
        Some(&worker_basic),
        "scope=read",
    )
    .await
    .json();
    let rejected_poll = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&device_code={}",
        field(&denied, "device_code")
    );
    let rejected_code = field(&denied, "user_code");
    let consent = inspect_device_authorization(&state, rejected_code)
        .await
        .unwrap();
    decide_device_authorization(&state, rejected_code, &consent, 42, false)
        .await
        .unwrap();
    assert_eq!(
        request(
            address,
            "POST",
            "/oauth/token",
            Some(&worker_basic),
            &rejected_poll
        )
        .await
        .json()["error"],
        "access_denied"
    );
    state
        .db
        .execute_unprepared("UPDATE oauth_device_authorizations SET expires_at='epoch'")
        .await
        .unwrap();
    assert_eq!(
        request(
            address,
            "POST",
            "/oauth/token",
            Some(&worker_basic),
            &rejected_poll
        )
        .await
        .json()["error"],
        "expired_token"
    );

    let start = request(
        address,
        "POST",
        "/oauth/device/code",
        None,
        &format!("client_id={}&scope=read", public.id),
    )
    .await;
    assert_eq!(start.status, 200);
    let start = start.json();
    let user_code = field(&start, "user_code");
    let consent = inspect_device_authorization(&state, user_code)
        .await
        .unwrap();
    assert_eq!(consent.client_id, public.id);
    decide_device_authorization(&state, user_code, &consent, 42, true)
        .await
        .unwrap();
    allow_poll().await.unwrap();
    let poll = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code&device_code={}&client_id={}",
        field(&start, "device_code"),
        public.id,
    );
    assert_eq!(
        request(address, "POST", "/oauth/token", None, &poll)
            .await
            .status,
        200
    );

    let machine_request = "grant_type=client_credentials&scope=read";
    for reply in [
        request(
            address,
            "POST",
            "/oauth/token",
            None,
            &format!("{machine_request}&client_id={}", public.id),
        )
        .await,
        request(
            address,
            "POST",
            "/oauth/token",
            Some(&basic),
            machine_request,
        )
        .await,
        request(
            address,
            "POST",
            "/oauth/token",
            Some(&worker_basic),
            "grant_type=client_credentials&scope=write",
        )
        .await,
    ] {
        assert!(matches!(reply.status, 400 | 401));
        assert!(reply.json().get("access_token").is_none());
    }
    let machine = request(
        address,
        "POST",
        "/oauth/token",
        Some(&worker_basic),
        machine_request,
    )
    .await;
    assert_eq!(machine.status, 200);
    assert_eq!(machine.headers["cache-control"], "no-store");
    let machine = machine.json();
    assert!(machine["refresh_token"].is_null());
    let secret_token = field(&machine, "access_token");
    let machine_header = format!("Bearer {secret_token}");
    assert_eq!(
        request(address, "GET", "/machine", Some(&machine_header), "")
            .await
            .status,
        204
    );
    assert_eq!(
        request(address, "GET", "/user-only", Some(&machine_header), "")
            .await
            .status,
        401
    );
    let read = request(address, "GET", "/protected", Some(&machine_header), "").await;
    assert!(read.json()["user"].is_null());
    assert_eq!(read.json()["scopes"], json!(["read"]));
    assert_eq!(
        request(
            address,
            "POST",
            "/oauth/revoke",
            Some(&worker_basic),
            &format!("token={secret_token}")
        )
        .await
        .status,
        200
    );
    assert_eq!(
        request(address, "GET", "/machine", Some(&machine_header), "")
            .await
            .status,
        401
    );

    let valid_approval = approval_form(client.id, "S256", REDIRECT);
    assert_eq!(
        request(address, "POST", "/approve", None, &valid_approval)
            .await
            .status,
        403
    );
    let wrong_redirect = approval_form(client.id, "S256", "https://invalid.example/callback");
    let response = request(
        address,
        "POST",
        "/approve",
        Some("Fixture approved"),
        &wrong_redirect,
    )
    .await;
    assert_eq!(response.status, 400);
    assert!(!response.headers.contains_key("location"));
    let plain = approval_form(client.id, "plain", REDIRECT);
    assert_eq!(
        request(
            address,
            "POST",
            "/approve",
            Some("Fixture approved"),
            &plain
        )
        .await
        .status,
        400
    );

    let code = new_code(address, client.id).await;
    let body = exchange(&code, VERIFIER, REDIRECT);
    let missing_secret = request(
        address,
        "POST",
        "/oauth/token",
        None,
        &format!("{body}&client_id={}", client.id),
    )
    .await;
    assert_eq!(missing_secret.status, 401);
    assert_eq!(field(&missing_secret.json(), "error"), "invalid_client");
    let wrong = exchange(&code, &"x".repeat(43), REDIRECT);
    let wrong = request(address, "POST", "/oauth/token", Some(&basic), &wrong).await;
    assert_eq!(wrong.status, 400);
    assert_eq!(field(&wrong.json(), "error"), "invalid_grant");
    let wrong_redirect = exchange(&code, VERIFIER, "http://127.0.0.1:43101/callback");
    assert_eq!(
        request(
            address,
            "POST",
            "/oauth/token",
            Some(&basic),
            &wrong_redirect
        )
        .await
        .status,
        400
    );

    let response = request(address, "POST", "/oauth/token", Some(&basic), &body).await;
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert_eq!(response.headers["cache-control"], "no-store");
    let issued = response.json();
    let access = field(&issued, "access_token");
    let bearer = format!("Bearer {access}");
    let refresh = field(&issued, "refresh_token");
    let response = request(address, "GET", "/protected", Some(&bearer), "").await;
    assert_eq!(response.status, 200);
    let identity = response.json();
    assert_eq!(identity["user"], 42);
    let id = field(&identity, "id");
    assert_ne!(id, access);
    assert_eq!(
        request(
            address,
            "GET",
            "/protected",
            Some(&format!("Bearer {id}")),
            ""
        )
        .await
        .status,
        401
    );
    let list = request(address, "GET", "/tokens", Some(&bearer), "").await;
    assert_eq!(list.json()[0]["id"], id);
    assert!(!String::from_utf8_lossy(&list.body).contains(access));

    let refresh_body = format!("grant_type=refresh_token&refresh_token={refresh}");
    let widened = request(
        address,
        "POST",
        "/oauth/token",
        Some(&basic),
        &format!("{refresh_body}&scope=admin"),
    )
    .await;
    assert_eq!(field(&widened.json(), "error"), "invalid_scope");
    let foreign = request(
        address,
        "POST",
        "/oauth/token",
        None,
        &format!("{refresh_body}&client_id={}", public.id),
    )
    .await;
    assert_eq!(field(&foreign.json(), "error"), "invalid_grant");
    let foreign_revoke = request(
        address,
        "POST",
        "/oauth/revoke",
        None,
        &format!("client_id={}&token={refresh}", public.id),
    )
    .await;
    assert_eq!(foreign_revoke.status, 200);
    let rotated = request(
        address,
        "POST",
        "/oauth/token",
        Some(&basic),
        &format!("{refresh_body}&scope=read"),
    )
    .await;
    assert_eq!(rotated.status, 200);
    let rotated = rotated.json();
    let next_bearer = format!("Bearer {}", field(&rotated, "access_token"));
    assert_eq!(
        request(address, "GET", "/protected", Some(&bearer), "")
            .await
            .status,
        401
    );
    assert_eq!(
        request(address, "GET", "/protected", Some(&next_bearer), "")
            .await
            .json()["scopes"],
        json!(["read"])
    );
    let replay = request(address, "POST", "/oauth/token", Some(&basic), &refresh_body).await;
    assert_eq!(field(&replay.json(), "error"), "invalid_grant");
    let revoked = request(address, "GET", "/protected", Some(&next_bearer), "").await;
    assert_eq!(revoked.status, 401);
    assert_eq!(
        revoked.headers["www-authenticate"],
        r#"Bearer error="invalid_token""#
    );

    let code = new_code(address, public.id).await;
    let body = format!(
        "{}&client_id={}",
        exchange(&code, VERIFIER, REDIRECT),
        public.id
    );
    let (first, second) = tokio::join!(
        request(address, "POST", "/oauth/token", None, &body),
        request(address, "POST", "/oauth/token", None, &body),
    );
    let (winner, loser) = if first.status == 200 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winner.status, 200);
    assert_eq!(loser.status, 400);
    assert_eq!(field(&loser.json(), "error"), "invalid_grant");
    let failed_refresh = format!(
        "grant_type=refresh_token&client_id={}&refresh_token={}",
        public.id,
        field(&winner.json(), "refresh_token")
    );
    assert_eq!(
        request(address, "POST", "/oauth/token", None, &failed_refresh)
            .await
            .status,
        400
    );

    let code = new_code(address, public.id).await;
    let body = format!(
        "{}&client_id={}",
        exchange(&code, VERIFIER, REDIRECT),
        public.id
    );
    let issue = request(address, "POST", "/oauth/token", None, &body)
        .await
        .json();
    let access = field(&issue, "access_token");
    let bearer = format!("Bearer {access}");
    let revoked = request(
        address,
        "POST",
        "/oauth/revoke",
        None,
        &format!("client_id={}&token={access}", public.id),
    )
    .await;
    assert_eq!(revoked.status, 200);
    assert_eq!(
        request(address, "GET", "/protected", Some(&bearer), "")
            .await
            .status,
        401
    );
    let refresh = field(&issue, "refresh_token");
    let revoked_refresh = request(
        address,
        "POST",
        "/oauth/token",
        None,
        &format!(
            "grant_type=refresh_token&client_id={}&refresh_token={refresh}",
            public.id
        ),
    )
    .await;
    assert_eq!(revoked_refresh.status, 400);

    // A failed write after consuming the code must roll back the entire exchange.
    let rollback_code = new_code(address, public.id).await;
    let misconfigured = PassportConfig::new().access_token_lifetime(0);
    let failure = AuthorizationCodeGrant::new(&state.db, &misconfigured)
        .exchange_token(AuthorizationCodeTokenRequest {
            grant_type: "authorization_code".into(),
            code: rollback_code.clone(),
            redirect_uri: REDIRECT.into(),
            client_id: public.id,
            client_secret: None,
            code_verifier: Some(VERIFIER.into()),
        })
        .await;
    assert!(matches!(
        failure,
        Err(rf_passport::PassportError::ConfigurationError(_))
    ));
    let body = format!(
        "{}&client_id={}",
        exchange(&rollback_code, VERIFIER, REDIRECT),
        public.id
    );
    let exchange = request(address, "POST", "/oauth/token", None, &body).await;
    assert_eq!(exchange.status, 200);
    let issued = exchange.json();
    let body = format!(
        "grant_type=refresh_token&client_id={}&refresh_token={}",
        public.id,
        field(&issued, "refresh_token")
    );
    let (first, second) = tokio::join!(
        request(address, "POST", "/oauth/token", None, &body),
        request(address, "POST", "/oauth/token", None, &body),
    );
    let (winner, loser) = if first.status == 200 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(winner.status, 200);
    assert_eq!(loser.status, 400);
    assert_eq!(field(&loser.json(), "error"), "invalid_grant");
    let rotated = winner.json();
    let bearer = format!("Bearer {}", field(&rotated, "access_token"));
    assert_eq!(
        request(address, "GET", "/protected", Some(&bearer), "")
            .await
            .status,
        401
    );

    server.abort();
    let _ = server.await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
