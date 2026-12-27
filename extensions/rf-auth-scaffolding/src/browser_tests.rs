use crate::auth::{AuthResult, AuthService};
use crate::handlers::{auth_routes, AuthState};
use crate::{AuthConfig, AuthenticatedUser, Notice, NotificationSink, OptionalAuth, RequireAuth};
use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderMap, Method, Request, StatusCode},
    middleware::{from_fn, from_fn_with_state},
    routing::get,
    Extension, Router,
};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const SITE: &str = "https://auth.example.test";
const REGISTER: &str = "email=Alex%40example.test&name=Alex&password=a-secret-passphrase&password_confirmation=a-secret-passphrase";
const LOGIN: &str = "email=alex%40example.test&password=a-secret-passphrase";

#[derive(Default)]
struct Mail(Mutex<Vec<(Notice, String)>>);

#[async_trait]
impl NotificationSink for Mail {
    async fn send(&self, purpose: Notice, recipient: &str, token: &str) -> AuthResult<()> {
        assert_eq!(recipient, "alex@example.test");
        self.0.lock().unwrap().push((purpose, token.into()));
        Ok(())
    }
}

impl Mail {
    async fn take(&self, purpose: Notice) -> String {
        let (actual, token) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(item) = self.0.lock().unwrap().pop() {
                    break item;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the account notification should arrive");
        assert_eq!(actual, purpose);
        token
    }
}

fn settings() -> AuthConfig {
    AuthConfig {
        app_url: SITE.into(),
        require_email_verification: true,
        ..Default::default()
    }
}

fn router(state: Arc<AuthState>) -> Router {
    let mandatory = Router::new()
        .route(
            "/private",
            get(|Extension(user): Extension<AuthenticatedUser>| async move { user.name }),
        )
        .route_layer(from_fn_with_state(state.clone(), RequireAuth::with_state));
    let optional = Router::new()
        .route(
            "/optional",
            get(|user: Option<Extension<AuthenticatedUser>>| async move {
                user.map_or("anonymous".into(), |user| user.email.clone())
            }),
        )
        .route_layer(from_fn_with_state(state.clone(), OptionalAuth::with_state));
    auth_routes()
        .with_state(state)
        .merge(mandatory)
        .merge(optional)
}

async fn request(
    app: &Router,
    path: &str,
    form: Option<&str>,
    cookie: Option<&str>,
    origin: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().uri(path).method(if form.is_some() {
        Method::POST
    } else {
        Method::GET
    });
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    if let Some(origin) = origin {
        req = req.header(header::ORIGIN, origin);
    }
    let req = req
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.unwrap_or_default().to_owned()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 512 * 1024).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

async fn post(
    app: &Router,
    path: &str,
    form: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    request(app, path, Some(form), cookie, Some(SITE)).await
}

fn session_cookie(headers: &HeaderMap) -> String {
    let header = headers.get(header::SET_COOKIE).unwrap().to_str().unwrap();
    assert!(header.starts_with("__Host-rf_auth="));
    for flag in ["Path=/", "HttpOnly", "SameSite=Lax", "Secure"] {
        assert!(header.contains(flag));
    }
    header.split(';').next().unwrap().to_string()
}

async fn run_lifecycle(url: &str) {
    let mail = Arc::new(Mail::default());
    let service = AuthService::connect(settings(), url)
        .await
        .unwrap()
        .with_notifications(mail.clone());
    let state = Arc::new(AuthState { service });
    let app = router(state.clone());
    assert_eq!(
        request(&app, "/private", None, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app, "/optional", None, None, None).await.2,
        "anonymous"
    );
    for origin in [
        None,
        Some("null"),
        Some("https://other.example.test"),
        Some("http://auth.example.test"),
        Some("https://auth.example.test:8443"),
    ] {
        assert_eq!(
            request(&app, "/register", Some(REGISTER), None, origin)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        post(&app, "/register", REGISTER, None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        post(&app, "/register", REGISTER, None).await.0,
        StatusCode::CONFLICT
    );
    let verify = mail.take(Notice::VerifyEmail).await;
    assert_eq!(
        post(&app, "/login", LOGIN, None).await.0,
        StatusCode::FORBIDDEN
    );
    let verify_url = format!("/email/verify/{verify}");
    assert_eq!(
        request(&app, &verify_url, None, None, None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post(&app, &verify_url, "", None).await.0,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        post(&app, &verify_url, "", None).await.0,
        StatusCode::BAD_REQUEST
    );

    let invalid = post(
        &app,
        "/login",
        "email=alex@example.test&password=wrong",
        None,
    )
    .await;
    assert_eq!(invalid.0, StatusCode::UNAUTHORIZED);
    assert!(!invalid.1.contains_key(header::SET_COOKIE));
    let login = post(&app, "/login", LOGIN, None).await;
    assert_eq!(login.0, StatusCode::SEE_OTHER);
    let initial = session_cookie(&login.1);
    let (status, headers, body) = request(&app, "/auth/user", None, Some(&initial), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
    assert!(body.contains("alex@example.test"));
    assert!(!body.contains("password") && !body.contains("token") && !body.contains("argon2"));
    assert_eq!(
        request(&app, "/private", None, Some(&initial), None)
            .await
            .2,
        "Alex"
    );
    let duplicate = format!("{initial}; {initial}");
    assert_eq!(
        request(&app, "/private", None, Some(&duplicate), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    let again = post(
        &app,
        "/login",
        &format!("{LOGIN}&remember=true"),
        Some(&initial),
    )
    .await;
    let current = session_cookie(&again.1);
    assert!(again.1[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .contains("Max-Age="));
    assert_ne!(initial, current);
    assert_eq!(
        request(&app, "/private", None, Some(&initial), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let pool = &state.service.browser().unwrap().pool;
    let saved: String = sqlx::query_scalar("SELECT digest FROM rf_browser_sessions LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!current.contains(&saved));
    pool.close().await;
    assert_eq!(
        request(&app, "/private", None, Some(&current), None)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );

    let service = AuthService::connect(settings(), url)
        .await
        .unwrap()
        .with_notifications(mail.clone());
    let state = Arc::new(AuthState { service });
    let app = router(state.clone());
    assert_eq!(
        request(&app, "/optional", None, Some(&current), None)
            .await
            .2,
        "alex@example.test"
    );
    let out = post(&app, "/logout", "", Some(&current)).await;
    assert_eq!(out.0, StatusCode::SEE_OTHER);
    assert!(out.1[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert_eq!(
        request(&app, "/private", None, Some(&current), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    let valid = session_cookie(&post(&app, "/login", LOGIN, None).await.1);
    for email in ["absent@example.test", "alex@example.test"] {
        assert_eq!(
            post(&app, "/password/forgot", &format!("email={email}"), None)
                .await
                .0,
            StatusCode::ACCEPTED
        );
    }
    let reset = mail.take(Notice::ResetPassword).await;
    assert!(mail.0.lock().unwrap().is_empty());
    let form = format!("email=alex@example.test&token={reset}&password=another-passphrase&password_confirmation=another-passphrase");
    let (left, right) = tokio::join!(
        post(&app, "/password/reset", &form, None),
        post(&app, "/password/reset", &form, None)
    );
    let mut codes = [left.0.as_u16(), right.0.as_u16()];
    codes.sort();
    assert_eq!(codes, [303, 400]);
    assert_eq!(
        request(&app, "/private", None, Some(&valid), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, "/login", LOGIN, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let fresh = session_cookie(
        &post(
            &app,
            "/login",
            "email=alex@example.test&password=another-passphrase",
            None,
        )
        .await
        .1,
    );
    let pool = &state.service.browser().unwrap().pool;
    sqlx::query("UPDATE rf_browser_sessions SET expires_at=0 WHERE user_id=(SELECT id FROM rf_browser_users WHERE email=$1)")
        .bind("alex@example.test").execute(pool).await.unwrap();
    assert_eq!(
        request(&app, "/private", None, Some(&fresh), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(state.service.prune_expired().await.unwrap(), 1);
    pool.close().await;
}

#[tokio::test]
async fn login_verification_rotation_reset_and_revoke_persist_in_sqlite() {
    let file = std::env::temp_dir().join(format!("rf-browser-{}.sqlite", Uuid::new_v4()));
    let url = format!(
        "sqlite://{}?mode=rwc",
        urlencoding::encode(&file.to_string_lossy())
    );
    run_lifecycle(&url).await;
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
#[ignore = "requires an empty local RF_BROWSER_AUTH_TEST_PG_URL database"]
async fn login_verification_rotation_reset_and_revoke_persist_in_postgres() {
    run_lifecycle(&local_postgres()).await;
}

#[tokio::test]
async fn missing_configuration_denies_access_and_template_values_are_escaped() {
    let app = Router::new()
        .route("/private", get(|| async { "private" }))
        .layer(from_fn(RequireAuth::layer));
    assert_eq!(
        request(&app, "/private", None, None, None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let state = Arc::new(AuthState {
        service: AuthService::new(settings()),
    });
    let app = router(state);
    assert_eq!(
        post(&app, "/login", LOGIN, None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let (status, headers, html) = request(
        &app,
        "/password/reset?token=%22%3Ex&email=%3Csample%3E",
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::REFERRER_POLICY], "strict-origin");
    assert!(html.contains("&quot;&gt;x") && html.contains("&lt;sample&gt;"));
}

async fn charge_on_replicas(url: &str) {
    let mut services = Vec::new();
    for _ in 0..2 {
        services.push(
            AuthService::connect(settings(), url)
                .await
                .unwrap()
                .with_notifications(Arc::new(Mail::default())),
        );
    }
    let id = format!("{}@example.test", Uuid::new_v4());
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..12 {
        let replica = services[index % 2].clone();
        let id = id.clone();
        tasks.spawn(async move { replica.browser().unwrap().charge("forgot", &id).await });
    }
    let mut accepted = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Ok(()) => accepted += 1,
            Err(crate::auth::AuthError::RateLimited) => {}
            Err(error) => panic!("unexpected result {error:?}"),
        }
    }
    assert_eq!(accepted, 5);
    let app = router(Arc::new(AuthState {
        service: services[1].clone(),
    }));
    let body = format!("email={id}");
    let (code, headers, _) = post(&app, "/password/forgot", &body, None).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers[header::RETRY_AFTER], "60");
    let store = services[0].browser().unwrap();
    let key = crate::browser::digest(&format!("forgot\0{id}"));
    let updates = sqlx::query("UPDATE rf_browser_limits SET expires_at=0 WHERE bucket=$1")
        .bind(&key)
        .execute(&store.pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(updates, 1);
    assert_eq!(
        post(&app, "/password/forgot", &body, None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT attempts FROM rf_browser_limits WHERE bucket=$1")
            .bind(&key)
            .fetch_one(&store.pool)
            .await
            .unwrap(),
        1
    );
    for service in services {
        service.browser().unwrap().pool.close().await;
    }
}

#[tokio::test]
async fn sqlite_limits_are_shared_across_connections_and_expire() {
    let file = std::env::temp_dir().join(format!("rf-limit-{}.sqlite", Uuid::new_v4()));
    let url = format!(
        "sqlite://{}?mode=rwc",
        urlencoding::encode(&file.to_string_lossy())
    );
    charge_on_replicas(&url).await;
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
#[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on loopback"]
async fn postgres_limits_are_shared_across_connections_and_expire() {
    let url = local_postgres();
    charge_on_replicas(&url).await;
}

fn local_postgres() -> String {
    let url = std::env::var("RF_BROWSER_AUTH_TEST_PG_URL").unwrap();
    let server = url.split_once("://").unwrap().1.split('/').next().unwrap();
    assert!(server.rsplit('@').next().unwrap().starts_with("127.0.0.1:"));
    url
}

#[cfg(feature = "two-factor")]
mod factor_flow {
    use super::*;
    use crate::KeyRing;
    use rf_encryption::Encryptor;
    use totp_rs::{Algorithm, Secret, TOTP};

    const FACTOR: &str = "/user/two-factor-authentication";
    const CONFIRM: &str = "/user/confirmed-two-factor-authentication";
    const REGENERATE: &str = "/user/two-factor-recovery-codes";
    const PASSWORD: &str = "password=a-secret-passphrase";
    fn config() -> AuthConfig {
        AuthConfig {
            enable_two_factor: true,
            require_email_verification: false,
            ..settings()
        }
    }

    async fn connect(url: &str, primary: &str, previous: &[&str]) -> Arc<AuthState> {
        Arc::new(AuthState {
            service: AuthService::connect_with_two_factor(
                config(),
                url,
                KeyRing::new(primary, previous).unwrap(),
            )
            .await
            .unwrap(),
        })
    }

    fn codes(json: &str) -> Vec<String> {
        let data: serde_json::Value = serde_json::from_str(json).unwrap();
        let codes: Vec<String> = serde_json::from_value(data["recovery_codes"].clone()).unwrap();
        assert_eq!(codes.len(), 8);
        assert!(codes.iter().all(|code| code.len() == 43));
        codes
    }

    async fn race(app: &Router, other: &Router, form: &str) -> String {
        let (a, b) = tokio::join!(
            post(app, "/login", form, None),
            post(other, "/login", form, None)
        );
        let (win, lose) = if a.0 == StatusCode::SEE_OTHER {
            (a, b)
        } else {
            (b, a)
        };
        assert_eq!(win.0, StatusCode::SEE_OTHER);
        assert_eq!(lose.0, StatusCode::UNAUTHORIZED);
        assert!(!lose.1.contains_key(header::SET_COOKIE));
        session_cookie(&win.1)
    }

    async fn lifecycle(url: &str) {
        let old = Encryptor::generate_key();
        let primary = Encryptor::generate_key();
        let id = Uuid::new_v4().simple().to_string();
        let register = REGISTER.replace("Alex%40", &format!("{id}%40"));
        let login = LOGIN.replace("alex%40", &format!("{id}%40"));
        assert!(AuthService::connect(config(), url).await.is_err());
        let state = connect(url, &old, &[]).await;
        let pool = &state.service.browser().unwrap().pool;
        let app = router(state.clone());
        assert_eq!(
            post(&app, "/register", &register, None).await.0,
            StatusCode::SEE_OTHER
        );
        let current = session_cookie(&post(&app, "/login", &login, None).await.1);
        assert_eq!(
            post(&app, FACTOR, PASSWORD, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(&app, FACTOR, "password=invalid", Some(&current))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(
                &app,
                FACTOR,
                Some(PASSWORD),
                Some(&current),
                Some("https://other.example.test")
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let (status, headers, body) = post(&app, FACTOR, PASSWORD, Some(&current)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
        let setup: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(setup["svg"].as_str().unwrap().contains("<svg"));
        let secret = setup["secret"].as_str().unwrap();
        let totp = TOTP::new(
            Algorithm::SHA1,
            6,
            0,
            30,
            Secret::Encoded(secret.into()).to_bytes().unwrap(),
            None,
            id.clone(),
        )
        .unwrap();
        let email = format!("{id}@example.test");
        let user_id: String = sqlx::query_scalar("SELECT id FROM rf_browser_users WHERE email=$1")
            .bind(&email)
            .fetch_one(pool)
            .await
            .unwrap();
        let pending: String =
            sqlx::query_scalar("SELECT sealed FROM rf_browser_factor_requests WHERE user_id=$1")
                .bind(&user_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(!pending.contains(secret));
        assert_eq!(
            post(&app, CONFIRM, "code=invalid", Some(&current)).await.0,
            StatusCode::UNAUTHORIZED
        );
        let now = time::OffsetDateTime::now_utc().unix_timestamp() as u64;
        let first = totp.generate(now);
        let (status, _, body) = post(&app, CONFIRM, &format!("code={first}"), Some(&current)).await;
        assert_eq!(status, StatusCode::OK);
        let initial = codes(&body);
        assert_eq!(
            request(&app, "/auth/user", None, Some(&current), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(&app, "/login", &login, None).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&app, "/login", &format!("{login}&code={first}"), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let saved: Vec<String> =
            sqlx::query_scalar("SELECT digest FROM rf_browser_recovery WHERE user_id=$1")
                .bind(&user_id)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(saved.len(), 8);
        assert!(saved
            .iter()
            .all(|value| !initial.contains(value) && value.len() == 64));

        // A replica without a key must never silently skip an enrolled factor.
        let unconfigured = AuthService::connect(
            AuthConfig {
                enable_two_factor: false,
                ..config()
            },
            url,
        )
        .await
        .unwrap();
        let unconfigured_router = router(Arc::new(AuthState {
            service: unconfigured.clone(),
        }));
        let result = post(&unconfigured_router, "/login", &login, None).await;
        assert_eq!(result.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!result.1.contains_key(header::SET_COOKIE));
        unconfigured.browser().unwrap().pool.close().await;
        let a = connect(url, &primary, &[&old]).await;
        let b = connect(url, &primary, &[&old]).await;
        let app = router(a.clone());
        let replica = router(b.clone());
        let headless =
            crate::auth_api_routes(crate::AuthRouteOptions::default()).with_state(a.clone());
        let headless_replica =
            crate::auth_api_routes(crate::AuthRouteOptions::default()).with_state(b.clone());
        let legacy_hash = AuthService::new(config())
            .with_argon2id(64, 1, 1)
            .unwrap()
            .hash_password("a-secret-passphrase")
            .unwrap();
        sqlx::query("UPDATE rf_browser_users SET password_hash=$1 WHERE id=$2")
            .bind(&legacy_hash)
            .bind(&user_id)
            .execute(pool)
            .await
            .unwrap();
        let password_hash = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT password_hash FROM rf_browser_users WHERE id=$1",
            )
            .bind(&user_id)
            .fetch_one(pool)
            .await
            .unwrap()
        };
        let first_step = post(&headless, "/login", &login, None).await;
        assert_eq!(password_hash().await, legacy_hash);
        assert_eq!(first_step.0, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&first_step.2).unwrap()["two_factor"],
            true
        );
        let challenge = first_step.1[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(challenge.starts_with("__Host-rf_challenge="));
        assert_eq!(
            request(&headless_replica, "/auth/user", None, Some(challenge), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        let proof = format!("recovery_code={}", initial[7]);
        assert_eq!(
            post(&headless_replica, "/two-factor-challenge", &proof, None)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let completed = post(
            &headless_replica,
            "/two-factor-challenge",
            &proof,
            Some(challenge),
        )
        .await;
        assert_eq!(completed.0, StatusCode::NO_CONTENT);
        let upgraded_hash = password_hash().await;
        assert_ne!(upgraded_hash, legacy_hash);
        assert!(!b.service.needs_password_rehash(&upgraded_hash).unwrap());
        let signed_in = session_cookie(&completed.1);
        assert_eq!(
            request(&headless, "/auth/user", None, Some(&signed_in), None)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            post(&headless, "/two-factor-challenge", &proof, Some(challenge))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let next = totp.generate(now + 30);
        let otp = format!("{login}&code={next}");
        let active = race(&app, &replica, &otp).await;
        assert_eq!(
            request(&replica, "/auth/user", None, Some(&active), None)
                .await
                .0,
            StatusCode::OK
        );
        let sealed: String =
            sqlx::query_scalar("SELECT sealed FROM rf_browser_factors WHERE user_id=$1")
                .bind(&user_id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert!(!sealed.contains(secret));
        assert!(KeyRing::new(&primary, &[])
            .unwrap()
            .decrypt(&sealed)
            .is_ok());
        assert!(KeyRing::new(&old, &[]).unwrap().decrypt(&sealed).is_err());

        let backup = format!("{login}&recovery_code={}", initial[0]);
        let current = race(&app, &replica, &backup).await;
        let replacement = post(
            &app,
            REGENERATE,
            &format!("{PASSWORD}&code={}", initial[1]),
            Some(&current),
        )
        .await;
        assert_eq!(replacement.0, StatusCode::OK);
        let revised = codes(&replacement.2);
        assert_eq!(
            request(&replica, "/auth/user", None, Some(&active), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(
                &app,
                "/login",
                &format!("{login}&code={}", initial[2]),
                None
            )
            .await
            .0,
            StatusCode::UNAUTHORIZED
        );
        let current = session_cookie(
            &post(
                &replica,
                "/login",
                &format!("{login}&code={}", revised[0]),
                None,
            )
            .await
            .1,
        );
        let req = Request::builder()
            .uri(FACTOR)
            .method(Method::DELETE)
            .header(header::ORIGIN, SITE)
            .header(header::COOKIE, &current)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("{PASSWORD}&code={}", revised[1])))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            request(&replica, "/auth/user", None, Some(&current), None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(&replica, "/login", &login, None).await.0,
            StatusCode::SEE_OTHER
        );
        for state in [a, b, state] {
            state.service.browser().unwrap().pool.close().await;
        }
    }

    #[tokio::test]
    async fn sqlite_factor_enrollment_replay_rotation_and_recovery() {
        let file = std::env::temp_dir().join(format!("rf-mfa-{}.sqlite", Uuid::new_v4()));
        let url = format!(
            "sqlite://{}?mode=rwc",
            urlencoding::encode(&file.to_string_lossy())
        );
        lifecycle(&url).await;
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on loopback"]
    async fn postgres_factor_enrollment_replay_rotation_and_recovery() {
        lifecycle(&local_postgres()).await;
    }
}

#[derive(Default)]
struct ProfileMail(Mutex<Vec<(Notice, String, String)>>);

#[async_trait]
impl NotificationSink for ProfileMail {
    async fn send(&self, purpose: Notice, recipient: &str, token: &str) -> AuthResult<()> {
        self.0
            .lock()
            .unwrap()
            .push((purpose, recipient.to_owned(), token.to_owned()));
        Ok(())
    }
}

impl ProfileMail {
    async fn token(&self, kind: Notice, address: &str) -> String {
        let (purpose, recipient, token) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    if let Some(item) = self.0.lock().unwrap().pop() {
                        break item;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the account notification should arrive");
        assert_eq!(purpose, kind);
        assert_eq!(recipient, address);
        token
    }
}

async fn profile_lifecycle(url: &str) {
    let sink = Arc::new(ProfileMail::default());
    let config = AuthConfig {
        require_email_verification: false,
        ..settings()
    };
    let state = Arc::new(AuthState {
        service: AuthService::connect(config, url)
            .await
            .unwrap()
            .with_notifications(sink.clone()),
    });
    let app = router(state.clone());
    let id = Uuid::new_v4().simple().to_string();
    let address = format!("{id}@example.test");
    let replacement = format!("new-{id}@example.test");
    let login = format!("email={address}&password=a-secret-passphrase");
    let register = format!("{login}&name=Alice&password_confirmation=a-secret-passphrase");
    let current = "current_password=a-secret-passphrase";
    assert_eq!(
        post(&app, "/register", &register, None).await.0,
        StatusCode::SEE_OTHER
    );
    let first = session_cookie(&post(&app, "/login", &login, None).await.1);
    let second = session_cookie(&post(&app, "/login", &login, None).await.1);
    let update = "/user/profile-information";
    let rename = format!("name=Renamed&email={address}&{current}");
    assert_eq!(
        post(&app, update, &rename, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app, update, Some(&rename), Some(&first), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &app,
            update,
            &rename.replace("a-secret-passphrase", "wrong"),
            Some(&first)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, update, &rename, Some(&first)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, "/private", None, Some(&first), None).await.2,
        "Renamed"
    );
    assert_eq!(
        post(&app, "/user/logout-other-sessions", current, Some(&first))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, "/auth/user", None, Some(&second), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app, "/auth/user", None, Some(&first), None)
            .await
            .0,
        StatusCode::OK
    );

    let forgot = format!("email={address}");
    assert_eq!(
        post(&app, "/password/forgot", &forgot, None).await.0,
        StatusCode::ACCEPTED
    );
    let before = sink.token(Notice::ResetPassword, &address).await;
    let move_email = format!("name=Renamed&email={replacement}&{current}");
    assert_eq!(
        post(&app, update, &move_email, Some(&first)).await.0,
        StatusCode::ACCEPTED
    );
    let cancelled = sink.token(Notice::VerifyEmail, &replacement).await;
    assert_eq!(
        post(&app, update, &rename, Some(&first)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(&app, &format!("/email/verify/{cancelled}"), "", None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(&app, update, &move_email, Some(&first)).await.0,
        StatusCode::ACCEPTED
    );
    let token = sink.token(Notice::VerifyEmail, &replacement).await;
    let link = format!("/email/verify/{token}");
    assert_eq!(
        request(&app, &link, None, None, None).await.0,
        StatusCode::OK
    );
    let store = state.service.browser().unwrap();
    assert!(store.account(&replacement).await.unwrap().is_none());
    assert!(store.account(&address).await.unwrap().is_some());
    assert_eq!(post(&app, &link, "", None).await.0, StatusCode::SEE_OTHER);
    assert_eq!(post(&app, &link, "", None).await.0, StatusCode::BAD_REQUEST);
    assert!(
        store
            .account(&replacement)
            .await
            .unwrap()
            .unwrap()
            .user
            .email_verified
    );
    assert!(store.account(&address).await.unwrap().is_none());
    assert_eq!(
        request(&app, "/private", None, Some(&first), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(store
        .reset(&replacement, &before, "unusable".into())
        .await
        .is_err());

    let login = format!("email={replacement}&password=a-secret-passphrase");
    let active = session_cookie(&post(&app, "/login", &login, None).await.1);
    let forgot = format!("email={replacement}");
    assert_eq!(
        post(&app, "/password/forgot", &forgot, None).await.0,
        StatusCode::ACCEPTED
    );
    let obsolete = sink.token(Notice::ResetPassword, &replacement).await;
    let change =
        format!("{current}&password=changed-passphrase&password_confirmation=changed-passphrase");
    let result = post(&app, "/user/password", &change, Some(&active)).await;
    assert_eq!(result.0, StatusCode::SEE_OTHER);
    assert!(result.1[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert_eq!(
        request(&app, "/private", None, Some(&active), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(store
        .reset(&replacement, &obsolete, "unusable".into())
        .await
        .is_err());
    assert_eq!(
        post(&app, "/login", &login, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let login = login.replace("a-secret-passphrase", "changed-passphrase");
    let active = session_cookie(&post(&app, "/login", &login, None).await.1);
    let req = Request::builder()
        .uri("/user")
        .method(Method::DELETE)
        .header(header::ORIGIN, SITE)
        .header(header::COOKIE, &active)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("current_password=changed-passphrase"))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    assert!(store.account(&replacement).await.unwrap().is_none());
    assert_eq!(
        request(&app, "/private", None, Some(&active), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&app, "/login", &login, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    store.pool.close().await;
}

#[tokio::test]
async fn sqlite_profile_changes_confirm_email_rotate_password_and_revoke_sessions() {
    profile_lifecycle("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on loopback"]
async fn postgres_profile_changes_confirm_email_rotate_password_and_revoke_sessions() {
    profile_lifecycle(&local_postgres()).await;
}

async fn verification_reset_lifecycle(url: &str) {
    use crate::auth::AuthError;

    let sink = Arc::new(ProfileMail::default());
    let service = AuthService::connect(settings(), url)
        .await
        .unwrap()
        .with_notifications(sink.clone())
        .with_external_notice_worker();
    let app = router(Arc::new(AuthState {
        service: service.clone(),
    }));
    let unique = Uuid::new_v4().simple().to_string();
    let address = format!("{unique}@example.test");
    let replacement = format!("replacement-{unique}@example.test");
    let login = format!("email={address}&password=local-fixture-passphrase");
    let register = format!("{login}&name=Fixture&password_confirmation=local-fixture-passphrase");
    let resend = format!("email={address}");
    assert_eq!(
        post(&app, "/register", &register, None).await.0,
        StatusCode::ACCEPTED
    );
    let original = sink.token(Notice::VerifyEmail, &address).await;
    let store = service.browser().unwrap();
    let id = store.account(&address).await.unwrap().unwrap().user.id;

    // Even an already-unverified account may have a valid outstanding link
    // and a queued notice. Neither should be usable after this operation.
    assert_eq!(
        post(&app, "/email/resend", &resend, None).await.0,
        StatusCode::ACCEPTED
    );
    assert!(!service
        .mark_email_as_unverified(Uuid::new_v4())
        .await
        .unwrap());
    let original_path = format!("/email/verify/{original}");
    let (reset, confirmation) = tokio::join!(
        service.mark_email_as_unverified(id),
        post(&app, &original_path, "", None),
    );
    assert!(reset.unwrap());
    assert!(matches!(
        confirmation.0,
        StatusCode::SEE_OTHER | StatusCode::BAD_REQUEST
    ));
    assert!(
        !store
            .account(&address)
            .await
            .unwrap()
            .unwrap()
            .user
            .email_verified
    );
    assert_eq!(service.dispatch_pending_notifications(10).await.unwrap(), 0);
    assert_eq!(
        post(&app, &original_path, "", None).await.0,
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        post(&app, "/email/resend", &resend, None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(service.dispatch_pending_notifications(10).await.unwrap(), 1);
    let verified_link = sink.token(Notice::VerifyEmail, &address).await;
    assert_eq!(
        post(&app, &format!("/email/verify/{verified_link}"), "", None)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    let (status, headers, _) = post(&app, "/login", &login, None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = session_cookie(&headers);
    assert_eq!(
        request(&app, "/private", None, Some(&cookie), None).await.0,
        StatusCode::OK
    );
    let profile =
        format!("name=Fixture&email={replacement}&current_password=local-fixture-passphrase");
    assert_eq!(
        post(&app, "/user/profile-information", &profile, Some(&cookie))
            .await
            .0,
        StatusCode::ACCEPTED
    );
    let old_change = sink.token(Notice::VerifyEmail, &replacement).await;
    assert!(service.mark_email_as_unverified(id).await.unwrap());
    assert_eq!(
        request(&app, "/private", None, Some(&cookie), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    drop(app);
    store.pool.close().await;
    assert!(matches!(
        service.mark_email_as_unverified(id).await,
        Err(AuthError::StoreUnavailable)
    ));

    let reopened = AuthService::connect(settings(), url)
        .await
        .unwrap()
        .with_notifications(sink.clone())
        .with_external_notice_worker();
    let app = router(Arc::new(AuthState {
        service: reopened.clone(),
    }));
    let store = reopened.browser().unwrap();
    let account = store.account(&address).await.unwrap().unwrap();
    assert_eq!(account.user.id, id);
    assert!(!account.user.email_verified);
    assert_eq!(
        post(&app, "/login", &login, None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&app, &format!("/email/verify/{old_change}"), "", None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );

    assert_eq!(
        post(&app, "/email/resend", &resend, None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        reopened.dispatch_pending_notifications(10).await.unwrap(),
        1
    );
    let current = sink.token(Notice::VerifyEmail, &address).await;
    assert_eq!(
        post(&app, &format!("/email/verify/{current}"), "", None)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
    for stale in [original, verified_link, old_change] {
        assert_eq!(
            post(&app, &format!("/email/verify/{stale}"), "", None)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        request(&app, "/private", None, Some(&cookie), None).await.0,
        StatusCode::OK
    );
    let account = store.account(&address).await.unwrap().unwrap();
    assert_eq!(account.user.id, id);
    assert!(account.user.email_verified);
    assert!(store.account(&replacement).await.unwrap().is_none());
    store.pool.close().await;
}

#[tokio::test]
async fn sqlite_mark_email_unverified_revokes_links_and_persists() {
    let path = std::env::temp_dir().join(format!("rf-browser-unverify-{}.sqlite", Uuid::new_v4()));
    let url = format!(
        "sqlite://{}?mode=rwc",
        urlencoding::encode(&path.to_string_lossy())
    );
    verification_reset_lifecycle(&url).await;
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
#[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on loopback"]
async fn postgres_mark_email_unverified_revokes_links_and_persists() {
    use sqlx::{postgres::PgConnectOptions, ConnectOptions, PgPool};

    let options: PgConnectOptions = local_postgres().parse().unwrap();
    let admin = PgPool::connect_with(options.clone()).await.unwrap();
    let schema = format!("rf_browser_unverify_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let isolated = options.options([("search_path", schema.as_str())]);
    verification_reset_lifecycle(isolated.to_url_lossy().as_str()).await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

mod notice_queue {
    use super::*;
    use crate::auth::AuthError;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Default)]
    struct Transport {
        attempts: AtomicUsize,
        offline: AtomicBool,
        delivered: Mutex<Vec<(Notice, String)>>,
    }

    #[async_trait]
    impl NotificationSink for Transport {
        async fn send(&self, notice: Notice, email: &str, token: &str) -> AuthResult<()> {
            assert_eq!(email, "pending@example.test");
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.offline.load(Ordering::SeqCst) {
                return Err(AuthError::StoreUnavailable);
            }
            self.delivered
                .lock()
                .unwrap()
                .push((notice, token.to_owned()));
            Ok(())
        }
    }

    async fn worker(url: &str, mail: &Arc<Transport>) -> AuthService {
        AuthService::connect(settings(), url)
            .await
            .unwrap()
            .with_notifications(mail.clone())
            .with_external_notice_worker()
    }

    async fn lifecycle(url: &str) {
        let mail = Arc::new(Transport::default());
        mail.offline.store(true, Ordering::SeqCst);
        let service = worker(url, &mail).await;
        let app = router(Arc::new(AuthState {
            service: service.clone(),
        }));
        let store = service.browser().unwrap();
        store
            .create("Ada".into(), "pending@example.test", "unusable".into())
            .await
            .unwrap();
        let known = "email=pending%40example.test";
        for body in [known, "email=future%40example.test", known] {
            let (code, _, response) = post(&app, "/password/forgot", body, None).await;
            assert_eq!(code, StatusCode::ACCEPTED);
            assert_eq!(response, "");
        }
        assert_eq!(mail.attempts.load(Ordering::SeqCst), 0);
        // Repeated requests coalesce and registering later cannot activate
        // work submitted for a previously unknown account.
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rf_browser_notice_jobs")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(count, 2);
        store
            .create("Grace".into(), "future@example.test", "unusable".into())
            .await
            .unwrap();
        drop(app);
        store.pool.close().await;
        drop(service);

        let first = worker(url, &mail).await;
        let second = worker(url, &mail).await;
        let pool = &first.browser().unwrap().pool;
        assert!(matches!(
            first.dispatch_pending_notifications(10).await,
            Err(AuthError::StoreUnavailable)
        ));
        assert_eq!(mail.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(second.dispatch_pending_notifications(10).await.unwrap(), 0);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rf_browser_tokens")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "failed transport must invalidate its token");
        mail.offline.store(false, Ordering::SeqCst);
        sqlx::query("UPDATE rf_browser_notice_jobs SET available_at=0")
            .execute(pool)
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            first.dispatch_pending_notifications(1),
            second.dispatch_pending_notifications(1)
        );
        assert_eq!(a.unwrap() + b.unwrap(), 1);
        assert_eq!(mail.attempts.load(Ordering::SeqCst), 2);
        let (notice, token) = mail.delivered.lock().unwrap().pop().unwrap();
        assert_eq!(notice, Notice::ResetPassword);
        let stored: String = sqlx::query_scalar("SELECT digest FROM rf_browser_tokens")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(stored, crate::browser::digest(&token));
        assert_ne!(stored, token);

        let app = router(Arc::new(AuthState {
            service: first.clone(),
        }));
        assert_eq!(
            post(&app, "/email/resend", known, None).await.0,
            StatusCode::ACCEPTED
        );
        sqlx::query("UPDATE rf_browser_users SET generation='changed' WHERE email=$1")
            .bind("pending@example.test")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(second.dispatch_pending_notifications(10).await.unwrap(), 1);
        assert_eq!(
            mail.attempts.load(Ordering::SeqCst),
            2,
            "stale work should not deliver"
        );

        assert_eq!(
            post(&app, "/email/resend", known, None).await.0,
            StatusCode::ACCEPTED
        );
        sqlx::query("UPDATE rf_browser_notice_jobs SET attempts=5, available_at=0")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(second.failed_notification_count().await.unwrap(), 1);
        assert_eq!(second.dispatch_pending_notifications(10).await.unwrap(), 0);
        sqlx::query("UPDATE rf_browser_notice_jobs SET expires_at=0")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(first.prune_expired().await.unwrap(), 1);
        assert_eq!(second.failed_notification_count().await.unwrap(), 0);
        pool.close().await;
        second.browser().unwrap().pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_requests_survive_restart_and_retry_once_across_workers() {
        let file = std::env::temp_dir().join(format!("rf-notices-{}.sqlite", Uuid::new_v4()));
        let url = format!(
            "sqlite://{}?mode=rwc",
            urlencoding::encode(&file.to_string_lossy())
        );
        lifecycle(&url).await;
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on loopback"]
    async fn postgres_requests_survive_restart_and_retry_once_across_workers() {
        let url = local_postgres();
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        // The identifier consists only of a fixed prefix and locally generated UUID hex.
        let schema = format!("notice_{}", Uuid::new_v4().simple());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let separator = if url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{url}{separator}options=-csearch_path%3D{schema}");
        let scoped = sqlx::PgPool::connect(&scoped_url).await.unwrap();
        let search_path: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(&scoped)
            .await
            .unwrap();
        assert_eq!(search_path, schema);
        scoped.close().await;
        lifecycle(&scoped_url).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
    }
}

async fn headless_authentication(url: &str) {
    use crate::{auth_api_routes, AuthRouteOptions, RequireConfirmedPassword};
    use serde_json::{json, Value};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    async fn send(
        address: std::net::SocketAddr,
        path: &str,
        body: Option<Value>,
        cookie: Option<&str>,
    ) -> (u16, HeaderMap, String) {
        let method = if path.starts_with("/user/sessions/") {
            "DELETE"
        } else if body.is_some() {
            "POST"
        } else {
            "GET"
        };
        let body = body.map(|value| value.to_string()).unwrap_or_default();
        let cookie = cookie
            .map(|value| format!("Cookie: {value}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nOrigin: {SITE}\r\n{cookie}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            let (head, body) = response.split_once("\r\n\r\n").unwrap();
            let mut lines = head.lines();
            let status = lines
                .next()
                .unwrap()
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let mut headers = HeaderMap::new();
            for line in lines {
                let (name, value) = line.split_once(':').unwrap();
                headers.insert(
                    header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.trim().parse().unwrap(),
                );
            }
            (status, headers, body.to_owned())
        })
        .await
        .unwrap()
    }

    let config = AuthConfig {
        require_email_verification: false,
        ..settings()
    };
    let legacy = AuthService::new(config.clone())
        .with_argon2id(64, 1, 1)
        .unwrap();
    let service = AuthService::connect(config, url)
        .await
        .unwrap()
        .with_argon2id(96, 2, 1)
        .unwrap()
        .with_password_confirmation_lifetime(300)
        .unwrap();
    let unique = Uuid::new_v4();
    let email = format!("headless-{unique}@example.test");
    let password = "fixture password";
    let initial_hash = legacy.hash_password(password).unwrap();
    service
        .browser()
        .unwrap()
        .create("Headless".into(), &email, initial_hash.clone())
        .await
        .unwrap();
    let state = Arc::new(AuthState { service });
    let sensitive = Router::new()
        .route(
            "/private-export",
            get(|Extension(user): Extension<AuthenticatedUser>| async move { user.email }),
        )
        .route_layer(from_fn_with_state(
            state.clone(),
            RequireConfirmedPassword::with_state,
        ));
    let app = auth_api_routes(AuthRouteOptions::default())
        .with_state(state.clone())
        .merge(sensitive);
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });

    assert_eq!(send(address, "/login", None, None).await.0, 405);
    assert_eq!(send(address, "/private-export", None, None).await.0, 401);
    let attempt = json!({"email":email, "password":password});
    let wrong = json!({"email":email, "password":"wrong password"});
    assert_eq!(send(address, "/login", Some(wrong), None).await.0, 401);
    let account = || async {
        state
            .service
            .browser()
            .unwrap()
            .account(&email)
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(account().await.password_hash, initial_hash);

    let login = send(address, "/login", Some(attempt.clone()), None).await;
    assert_eq!(login.0, 204);
    assert!(!login.1.contains_key(header::LOCATION));
    let session = session_cookie(&login.1);
    let upgraded = account().await.password_hash;
    assert_ne!(upgraded, initial_hash);
    assert!(!state.service.needs_password_rehash(&upgraded).unwrap());
    assert_eq!(
        send(address, "/private-export", None, Some(&session))
            .await
            .0,
        423
    );

    let confirm = json!({"password": password});
    let wrong = json!({"password":"wrong password"});
    assert_eq!(
        send(
            address,
            "/user/confirm-password",
            Some(wrong),
            Some(&session)
        )
        .await
        .0,
        401
    );
    let status = send(
        address,
        "/user/confirmed-password-status",
        None,
        Some(&session),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&status.2).unwrap(),
        json!({"confirmed":false})
    );
    assert_eq!(
        send(
            address,
            "/user/confirm-password",
            Some(confirm),
            Some(&session)
        )
        .await
        .0,
        204
    );
    let private = send(address, "/private-export", None, Some(&session)).await;
    assert_eq!((private.0, private.2), (200, email.clone()));

    let parallel_login = send(address, "/login", Some(attempt.clone()), None).await;
    let parallel_session = session_cookie(&parallel_login.1);
    let loaded = send(address, "/user/sessions", None, Some(&session)).await;
    let listed: Vec<Value> = serde_json::from_str(&loaded.2).unwrap();
    assert_eq!(listed.len(), 2);
    let other = listed
        .iter()
        .find(|entry| entry["current"] == false)
        .unwrap();
    let target = format!("/user/sessions/{}", other["id"].as_str().unwrap());
    assert_eq!(
        send(
            address,
            &target,
            Some(json!({"current_password":password})),
            Some(&session)
        )
        .await
        .0,
        204
    );
    assert_eq!(
        send(address, "/auth/user", None, Some(&parallel_session))
            .await
            .0,
        401
    );
    assert_eq!(
        send(address, "/auth/user", None, Some(&session)).await.0,
        200
    );
    let new_login = send(address, "/login", Some(attempt), Some(&session)).await;
    let replacement = session_cookie(&new_login.1);
    assert_ne!(session, replacement);
    assert_eq!(
        send(address, "/private-export", None, Some(&session))
            .await
            .0,
        401
    );
    assert_eq!(
        send(address, "/private-export", None, Some(&replacement))
            .await
            .0,
        423
    );
    assert_eq!(account().await.password_hash, upgraded);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn sqlite_headless_http_rehashes_and_requires_session_password_confirmation() {
    headless_authentication("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires RF_BROWSER_AUTH_TEST_PG_URL on a disposable local PostgreSQL instance"]
async fn postgres_headless_http_rehashes_and_requires_session_password_confirmation() {
    headless_authentication(&local_postgres()).await;
}
