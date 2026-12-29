use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use mockito::{Mock, Server};
use rf_socialite::{
    providers::GenericProvider,
    routes::{
        handle_browser_callback, handle_callback, redirect_to_link_account, redirect_to_provider,
        CallbackOutcome, CallbackParams,
    },
    AccountLinker, ProviderConfig, SocialAccount, SocialAccountStore, SocialiteConfig,
    SocialiteError, SocialiteManager, StateManager,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use url::Url;

type Accounts = HashMap<(String, String), SocialAccount>;

#[derive(Default)]
struct MemoryAccounts(Mutex<Accounts>);

#[async_trait]
impl SocialAccountStore for MemoryAccounts {
    async fn find(
        &self,
        provider: &str,
        subject: &str,
    ) -> Result<Option<SocialAccount>, SocialiteError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&(provider.into(), subject.into()))
            .cloned())
    }

    async fn insert_if_absent(
        &self,
        account: SocialAccount,
    ) -> Result<SocialAccount, SocialiteError> {
        let key = (account.provider.clone(), account.provider_user_id.clone());
        Ok(self.0.lock().unwrap().entry(key).or_insert(account).clone())
    }
}

struct Fixture {
    base: Url,
    provider: mockito::ServerGuard,
    browser: reqwest::Client,
    manager: SocialiteManager,
    store: Arc<MemoryAccounts>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn new(ttl: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let provider = Server::new_async().await;
        let config = |name| {
            ProviderConfig::new(
                format!("test-{name}"),
                "fixture-client-secret",
                base.join(&format!("callback/{name}")).unwrap(),
            )
        };
        let mut manager = SocialiteManager::new(SocialiteConfig::new())
            .with_state_manager(StateManager::with_ttl(ttl));
        for name in [
            "gitlab",
            "bitbucket",
            "linkedin-openid",
            "slack-openid",
            "twitter",
        ] {
            let base = format!("{}/{name}", provider.url());
            manager = manager
                .with_provider_config(name, config(name))
                .unwrap()
                .with_provider_endpoints(
                    name,
                    format!("{base}/authorize"),
                    format!("{base}/token"),
                    format!("{base}/profile"),
                )
                .unwrap();
        }
        for name in ["first", "second"] {
            let provider_base = format!("{}/{name}", provider.url());
            manager = manager
                .with_generic_provider(
                    GenericProvider::new(name)
                        .authorize_url(format!("{provider_base}/authorize"))
                        .token_url(format!("{provider_base}/token"))
                        .user_url(format!("{provider_base}/profile"))
                        .scopes(vec!["openid".into(), "profile".into()]),
                    ProviderConfig::new(
                        format!("test-{name}"),
                        "fixture-client-secret",
                        base.join(&format!("callback/{name}")).unwrap(),
                    ),
                )
                .unwrap();
        }

        let store = Arc::new(MemoryAccounts::default());
        let app_manager = manager.clone();
        let app_store = store.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve(socket, app_manager.clone(), app_store.clone()));
            }
        });
        let browser = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        Self {
            base,
            provider,
            browser,
            manager,
            store,
            task,
        }
    }

    async fn get(&self, path: &str, session: &str) -> reqwest::Response {
        self.browser
            .get(self.base.join(path).unwrap())
            .header("Cookie", format!("session={session}"))
            .send()
            .await
            .unwrap()
    }

    async fn start(&self, action: &str, provider: &str, session: &str) -> (String, String, Url) {
        let response = self.get(&format!("{action}/{provider}"), session).await;
        assert_eq!(response.status(), 303);
        let location = Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
        let fields: HashMap<_, _> = location.query_pairs().into_owned().collect();
        assert_eq!(fields["response_type"], "code");
        assert_eq!(fields["code_challenge_method"], "S256");
        assert!(!fields.contains_key("code_verifier"));
        assert_eq!(fields["client_id"], format!("test-{provider}"));
        assert_eq!(fields["scope"], "openid profile");
        (
            fields["state"].clone(),
            fields["code_challenge"].clone(),
            location,
        )
    }
}

async fn serve(mut socket: TcpStream, manager: SocialiteManager, store: Arc<MemoryAccounts>) {
    let Some((url, headers)) = read_http(&mut socket).await else {
        return;
    };
    let cookie = headers.get("cookie").map(String::as_str);
    let result = match cookie {
        Some("session=alice-browser") => {
            dispatch(&manager, &store, &url, "alice-browser", 42).await
        }
        Some("session=bob-browser") => dispatch(&manager, &store, &url, "bob-browser", 77).await,
        // Simulates a user switch under an old session identifier. Production rotates the session.
        Some("session=switched-browser") => {
            dispatch(&manager, &store, &url, "alice-browser", 77).await
        }
        _ => Err(SocialiteError::OAuthError("Missing test session".into())),
    };
    send_http(socket, result).await;
}

type HttpResult = Result<(&'static str, Option<String>, String), SocialiteError>;

async fn read_http(socket: &mut TcpStream) -> Option<(Url, HashMap<String, String>)> {
    let mut request = Vec::new();
    loop {
        let mut buffer = [0; 1024];
        let read = socket.read(&mut buffer).await.unwrap();
        if read == 0 || request.len() > 4096 {
            return None;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.ends_with(b"\r\n\r\n") {
            break;
        }
    }

    let request = std::str::from_utf8(&request).unwrap();
    let mut lines = request.lines();
    let target = lines
        .next()
        .unwrap()
        .split_ascii_whitespace()
        .nth(1)
        .unwrap();
    let url = Url::parse(&format!("http://localhost{target}")).unwrap();
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    Some((url, headers))
}

async fn send_http(mut socket: TcpStream, result: HttpResult) {
    let (status, location, body) =
        result.unwrap_or_else(|error| ("400 Bad Request", None, error.to_string()));
    let location = location.map_or(String::new(), |url| format!("Location: {url}\r\n"));
    let response = format!(
        "HTTP/1.1 {status}\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn dispatch(
    manager: &SocialiteManager,
    store: &MemoryAccounts,
    url: &Url,
    session: &str,
    local_user: i64,
) -> Result<(&'static str, Option<String>, String), SocialiteError> {
    let manager = manager.for_session(session)?;
    let (action, provider) = url.path().trim_start_matches('/').split_once('/').unwrap();
    match action {
        "start" => Ok((
            "303 See Other",
            Some(redirect_to_provider(&manager, provider, true)?),
            String::new(),
        )),
        "link" => Ok((
            "303 See Other",
            Some(redirect_to_link_account(
                &manager, provider, local_user, true,
            )?),
            String::new(),
        )),
        "callback" => {
            match handle_browser_callback(
                &manager,
                provider,
                CallbackParams::parse_query(url.query().unwrap_or_default())?,
                Some(local_user),
                store,
            )
            .await?
            {
                CallbackOutcome::ProviderIdentity(user) => {
                    let linked = AccountLinker::default().find_linked(store, &user).await?;
                    Ok(("200 OK", None, json!({"user": user, "linked_owner": linked.map(|account| account.user_id)}).to_string()))
                }
                CallbackOutcome::AccountLinked(account) => Ok((
                    "200 OK",
                    None,
                    json!({"owner": account.user_id, "provider": account.provider}).to_string(),
                )),
            }
        }
        "sign-in-only" => {
            handle_callback(
                &manager,
                provider,
                CallbackParams::parse_query(url.query().unwrap_or_default())?,
            )
            .await?;
            Ok(("200 OK", None, String::new()))
        }
        _ => unreachable!(),
    }
}

async fn token_mock(
    provider: &mut Server,
    route: &str,
    code: &str,
    challenge: &str,
    expected_redirect: &str,
) -> Mock {
    let client_id = format!("test-{route}");
    let code = code.to_owned();
    let challenge = challenge.to_owned();
    let expected_redirect = expected_redirect.to_owned();
    provider.mock("POST", format!("/{route}/token").as_str())
        .match_header("accept", "application/json")
        .match_request(move |request| {
            let body = request.body().unwrap();
            let fields: HashMap<_, _> = url::form_urlencoded::parse(body).collect();
            let Some(verifier) = fields.get("code_verifier") else { return false };
            fields.get("grant_type").is_some_and(|value| value == "authorization_code")
                && fields.get("client_secret").is_some_and(|value| value == "fixture-client-secret")
                && fields.get("client_id").is_some_and(|value| value == &client_id)
                && fields.get("redirect_uri").is_some_and(|value| value == &expected_redirect)
                && fields.get("code").is_some_and(|value| value == &code)
                && URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"access_token":"fixture-access","token_type":"bearer","refresh_token":"fixture-refresh","expires_in":3600}"#)
        .expect(1)
        .create_async().await
}

async fn profile_mock(provider: &mut Server, name: &str, hits: usize) -> Mock {
    provider.mock("GET", format!("/{name}/profile").as_str())
        .match_header("authorization", "Bearer fixture-access")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"id":12345,"login":"Fixture Account","email":"same@example.test","picture":{"data":{"url":"https://example.test/avatar"}}}"#)
        .expect(hits)
        .create_async().await
}

#[tokio::test]
async fn built_in_adapters_use_provider_auth_and_stable_identities() {
    use base64::engine::general_purpose::STANDARD;

    let mut fixture = Fixture::new(Duration::from_secs(30)).await;
    for (provider, profile, expected, basic) in [
        (
            "gitlab",
            json!({"id":12, "name":"GitLab User"}),
            "12",
            false,
        ),
        (
            "bitbucket",
            json!({"uuid":"{immutable}", "display_name":"Bitbucket User"}),
            "{immutable}",
            true,
        ),
        (
            "linkedin-openid",
            json!({"sub":"linkedin-member", "id":"ignored", "name":"LinkedIn User"}),
            "linkedin-member",
            false,
        ),
        (
            "slack-openid",
            json!({"ok":true, "sub":"U123", "https://slack.com/team_id":"T123", "name":"Slack User"}),
            "T123/U123",
            false,
        ),
        (
            "twitter",
            json!({"data":{"id":"42", "name":"X User"}}),
            "42",
            true,
        ),
    ] {
        let start = fixture
            .get(&format!("start/{provider}"), "alice-browser")
            .await;
        assert_eq!(start.status(), 303);
        let url = Url::parse(start.headers()["location"].to_str().unwrap()).unwrap();
        let auth_fields: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(auth_fields["code_challenge_method"], "S256");
        if provider == "bitbucket" {
            assert!(!auth_fields.contains_key("scope"));
        }
        let challenge = auth_fields["code_challenge"].clone();
        let authorization = format!(
            "Basic {}",
            STANDARD.encode(format!("test-{provider}:fixture-client-secret"))
        );
        let mut token_response = json!({"access_token":"fixture-access", "token_type":"Bearer"});
        if provider == "linkedin-openid" {
            token_response.as_object_mut().unwrap().remove("token_type");
        }
        let token = fixture
            .provider
            .mock("POST", format!("/{provider}/token").as_str())
            .match_request(move |request| {
                let fields: HashMap<_, _> =
                    url::form_urlencoded::parse(request.body().unwrap()).collect();
                let Some(verifier) = fields.get("code_verifier") else {
                    return false;
                };
                let expected_credential = if basic {
                    request
                        .header("authorization")
                        .first()
                        .is_some_and(|header| header.to_str().ok() == Some(authorization.as_str()))
                        && !fields.contains_key("client_secret")
                        && !fields.contains_key("client_id")
                } else {
                    fields
                        .get("client_id")
                        .is_some_and(|value| value == &format!("test-{provider}"))
                        && fields
                            .get("client_secret")
                            .is_some_and(|value| value == "fixture-client-secret")
                };
                expected_credential
                    && fields
                        .get("grant_type")
                        .is_some_and(|value| value == "authorization_code")
                    && URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) == challenge
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(token_response.to_string())
            .expect(1)
            .create_async()
            .await;
        let info = fixture
            .provider
            .mock("GET", format!("/{provider}/profile").as_str())
            .match_header("authorization", "Bearer fixture-access")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(profile.to_string())
            .expect(1)
            .create_async()
            .await;
        let callback = format!(
            "callback/{provider}?state={}&code=fixture-code",
            auth_fields["state"]
        );
        let reply = fixture.get(&callback, "alice-browser").await;
        assert_eq!(reply.status(), 200);
        let user: Value = reply.json().await.unwrap();
        assert_eq!(user["user"]["id"], expected);
        assert_eq!(user["user"]["provider"], provider);
        assert!(user["user"].get("token").is_none());
        assert_eq!(fixture.get(&callback, "alice-browser").await.status(), 400);
        token.assert_async().await;
        info.assert_async().await;
    }
}

#[tokio::test]
async fn browser_callback_binds_session_provider_and_pkce_and_is_single_use() {
    let mut fixture = Fixture::new(Duration::from_secs(30)).await;
    assert!(redirect_to_provider(&fixture.manager, "first", true).is_err());
    let (state, challenge, authorize) = fixture.start("start", "first", "alice-browser").await;
    assert!(!fixture.manager.verify_state(&state));
    let callback = format!("callback/first?state={state}&code=fixture-code");
    let token = token_mock(
        &mut fixture.provider,
        "first",
        "fixture-code",
        &challenge,
        fixture.base.join("callback/first").unwrap().as_str(),
    )
    .await;
    let profile = profile_mock(&mut fixture.provider, "first", 1).await;
    let authorize_mock = fixture
        .provider
        .mock("GET", "/first/authorize")
        .match_query(mockito::Matcher::UrlEncoded("state".into(), state.clone()))
        .with_status(303)
        .with_header("location", fixture.base.join(&callback).unwrap().as_str())
        .expect(1)
        .create_async()
        .await;
    let returned = fixture.browser.get(authorize).send().await.unwrap();
    assert_eq!(returned.status(), 303);
    assert_eq!(
        returned.headers()["location"],
        fixture.base.join(&callback).unwrap().as_str()
    );

    assert_eq!(fixture.get(&callback, "bob-browser").await.status(), 400);
    assert_eq!(
        fixture
            .get(
                &format!("callback/second?state={state}&code=fixture-code"),
                "alice-browser"
            )
            .await
            .status(),
        400,
    );
    assert_eq!(
        fixture
            .get("callback/first?code=fixture-code", "alice-browser")
            .await
            .status(),
        400
    );
    assert_eq!(
        fixture
            .get(
                &format!("callback/first?state={state}&state=no&code=fixture-code"),
                "alice-browser"
            )
            .await
            .status(),
        400,
    );
    let (first, second) = tokio::join!(
        fixture.get(&callback, "alice-browser"),
        fixture.get(&callback, "alice-browser")
    );
    let (success, replay) = if first.status() == 200 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(success.status(), 200);
    assert_eq!(replay.status(), 400);
    let json: Value = success.json().await.unwrap();
    assert_eq!(json["user"]["id"], "12345");
    assert_eq!(json["user"]["provider"], "first");
    assert_eq!(json["user"]["name"], "Fixture Account");
    assert_eq!(json["user"]["avatar"], "https://example.test/avatar");
    assert!(json["linked_owner"].is_null());
    assert!(json["user"].get("token").is_none());
    authorize_mock.assert_async().await;
    token.assert_async().await;
    profile.assert_async().await;
}

#[tokio::test]
async fn denial_expiry_and_provider_errors_fail_closed_and_redact_credentials() {
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let (denied, _, _) = fixture.start("start", "first", "alice-browser").await;
    let error = fixture.get(
        &format!("callback/first?state={denied}&error=access_denied&error_description=fake-sensitive-detail"),
        "alice-browser",
    ).await;
    assert_eq!(error.status(), 400);
    assert!(!error
        .text()
        .await
        .unwrap()
        .contains("fake-sensitive-detail"));
    assert_eq!(
        fixture
            .get(
                &format!("callback/first?state={denied}&code=ignored"),
                "alice-browser"
            )
            .await
            .status(),
        400
    );

    let (expired, _, _) = fixture.start("start", "first", "alice-browser").await;
    tokio::time::sleep(Duration::from_millis(1050)).await;
    assert_eq!(
        fixture
            .get(
                &format!("callback/first?state={expired}&code=ignored"),
                "alice-browser"
            )
            .await
            .status(),
        400
    );

    let reject = fixture
        .provider
        .mock("POST", "/first/token")
        .with_status(307)
        .with_header("location", &format!("{}/trap", fixture.provider.url()))
        .with_body("fixture-secret-must-not-appear")
        .expect(1)
        .create_async()
        .await;
    let trap = fixture
        .provider
        .mock("POST", "/trap")
        .expect(0)
        .create_async()
        .await;
    let (state, _, _) = fixture.start("start", "first", "alice-browser").await;
    let path = format!("callback/first?state={state}&code=latest-attempt");
    let response = fixture.get(&path, "alice-browser").await;
    assert_eq!(response.status(), 400);
    let body = response.text().await.unwrap();
    assert!(body.contains("HTTP 307"));
    assert!(!body.contains("fixture-secret-must-not-appear"));
    assert_eq!(fixture.get(&path, "alice-browser").await.status(), 400);
    reject.assert_async().await;
    trap.assert_async().await;
}

#[tokio::test]
async fn linking_requires_the_original_local_user_and_never_reassigns_an_identity() {
    let mut fixture = Fixture::new(Duration::from_secs(30)).await;
    let (state, challenge, authorize) = fixture.start("link", "first", "alice-browser").await;
    let first_token = token_mock(
        &mut fixture.provider,
        "first",
        "link-alice",
        &challenge,
        fixture.base.join("callback/first").unwrap().as_str(),
    )
    .await;
    let profile = profile_mock(&mut fixture.provider, "first", 2).await;
    let callback = format!("callback/first?state={state}&code=link-alice");
    let authorize_mock = fixture
        .provider
        .mock("GET", "/first/authorize")
        .match_query(mockito::Matcher::UrlEncoded("state".into(), state.clone()))
        .with_status(303)
        .with_header("location", fixture.base.join(&callback).unwrap().as_str())
        .expect(1)
        .create_async()
        .await;
    let provider_redirect = fixture.browser.get(authorize).send().await.unwrap();
    assert_eq!(provider_redirect.status(), 303);
    assert_eq!(
        provider_redirect.headers()["location"],
        fixture.base.join(&callback).unwrap().as_str()
    );
    assert_eq!(
        fixture.get(&callback, "switched-browser").await.status(),
        400
    );
    assert_eq!(
        fixture
            .get(
                &callback.replace("callback/", "sign-in-only/"),
                "alice-browser"
            )
            .await
            .status(),
        400
    );
    let response = fixture.get(&callback, "alice-browser").await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["owner"], 42);

    let (state, challenge, _) = fixture.start("link", "first", "bob-browser").await;
    let second_token = token_mock(
        &mut fixture.provider,
        "first",
        "link-bob",
        &challenge,
        fixture.base.join("callback/first").unwrap().as_str(),
    )
    .await;
    let conflict = fixture
        .get(
            &format!("callback/first?state={state}&code=link-bob"),
            "bob-browser",
        )
        .await;
    assert_eq!(conflict.status(), 400);
    assert!(conflict.text().await.unwrap().contains("already linked"));
    let row = fixture.store.find("first", "12345").await.unwrap().unwrap();
    assert_eq!(row.user_id, 42);
    assert_eq!(row.refresh_token.as_deref(), Some("fixture-refresh"));
    assert!(row.expires_at.is_some());
    assert!(fixture
        .store
        .find("second", "12345")
        .await
        .unwrap()
        .is_none());
    let (state, challenge, _) = fixture.start("link", "second", "bob-browser").await;
    let other_provider = token_mock(
        &mut fixture.provider,
        "second",
        "link-other-provider",
        &challenge,
        fixture.base.join("callback/second").unwrap().as_str(),
    )
    .await;
    let other_profile = profile_mock(&mut fixture.provider, "second", 1).await;
    let linked = fixture
        .get(
            &format!("callback/second?state={state}&code=link-other-provider"),
            "bob-browser",
        )
        .await;
    assert_eq!(linked.status(), 200);
    assert_eq!(
        fixture
            .store
            .find("second", "12345")
            .await
            .unwrap()
            .unwrap()
            .user_id,
        77
    );
    assert_eq!(
        fixture
            .store
            .find("first", "12345")
            .await
            .unwrap()
            .unwrap()
            .user_id,
        42
    );
    authorize_mock.assert_async().await;
    other_provider.assert_async().await;
    other_profile.assert_async().await;
    first_token.assert_async().await;
    second_token.assert_async().await;
    profile.assert_async().await;
}

#[cfg(feature = "postgres")]
mod postgres_tests {
    use super::*;
    use rf_encryption::{Encryptor, KeyRing};
    use rf_socialite::{
        postgres::{PostgresSocialite, PostgresSocialiteStore, POSTGRES_SCHEMA_SQL},
        routes::CallbackOutcome,
    };
    use sqlx::{postgres::PgPoolOptions, PgPool};

    const ALICE_SESSION: &str = "opaque-alice-session-from-server";
    const BOB_SESSION: &str = "opaque-bob-session-from-server";

    struct PostgresFixture {
        base: Url,
        provider: mockito::ServerGuard,
        browser: reqwest::Client,
        workers: Arc<Mutex<HashMap<String, PostgresSocialite>>>,
        task: JoinHandle<()>,
        db_url: String,
        namespace: String,
        key: String,
    }

    impl Drop for PostgresFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn pool(url: &str) -> PgPool {
        PgPoolOptions::new()
            .max_connections(4)
            .connect(url)
            .await
            .unwrap()
    }

    impl PostgresFixture {
        async fn new() -> Self {
            let db_url = std::env::var("RF_SOCIALITE_TEST_POSTGRES_URL")
                .expect("set RF_SOCIALITE_TEST_POSTGRES_URL to a disposable loopback database");
            let db_host = Url::parse(&db_url).unwrap();
            assert_eq!(
                db_host.host_str(),
                Some("127.0.0.1"),
                "fixture must use loopback"
            );
            let schema_pool = pool(&db_url).await;
            let mut migration = schema_pool.begin().await.unwrap();
            sqlx::query("SELECT pg_advisory_xact_lock(1380336200, 24)")
                .execute(&mut *migration)
                .await
                .unwrap();
            sqlx::raw_sql(POSTGRES_SCHEMA_SQL)
                .execute(&mut *migration)
                .await
                .unwrap();
            migration.commit().await.unwrap();
            schema_pool.close().await;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
            let provider = Server::new_async().await;
            let browser = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap();
            let workers: Arc<Mutex<HashMap<String, PostgresSocialite>>> = Arc::default();
            let app_workers = workers.clone();
            let task = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let workers = app_workers.clone();
                    tokio::spawn(async move {
                        let Some((url, headers)) = read_http(&mut socket).await else {
                            return;
                        };
                        let worker = workers
                            .lock()
                            .unwrap()
                            .get(&headers["x-worker"])
                            .unwrap()
                            .clone();
                        send_http(
                            socket,
                            dispatch_postgres(&worker, &url, &headers["cookie"]).await,
                        )
                        .await;
                    });
                }
            });

            Self {
                base,
                provider,
                browser,
                workers,
                task,
                db_url,
                namespace: format!("oauth-http-{:032x}", rand::random::<u128>()),
                key: Encryptor::generate_key(),
            }
        }

        async fn install(
            &self,
            name: &str,
            key: &str,
            previous: &[&str],
            client: &str,
            ttl: Duration,
        ) -> (PgPool, PostgresSocialiteStore) {
            let pool = pool(&self.db_url).await;
            let keys = KeyRing::new(key, previous).unwrap();
            let store = PostgresSocialiteStore::new(pool.clone(), &self.namespace, keys)
                .unwrap()
                .with_ttl(ttl)
                .unwrap();
            let mut manager = SocialiteManager::new(SocialiteConfig::new());
            for label in ["first", "second"] {
                let provider = format!("{}/{label}", self.provider.url());
                manager = manager
                    .with_generic_provider(
                        GenericProvider::new(label)
                            .authorize_url(format!("{provider}/authorize"))
                            .token_url(format!("{provider}/token"))
                            .user_url(format!("{provider}/profile")),
                        ProviderConfig::new(
                            format!("{client}-{label}"),
                            "fixture-client-secret",
                            self.base.join(&format!("callback/{label}")).unwrap(),
                        ),
                    )
                    .unwrap();
            }
            self.workers
                .lock()
                .unwrap()
                .insert(name.into(), PostgresSocialite::new(manager, store.clone()));
            (pool, store)
        }

        async fn get(&self, node: &str, path: &str, session: &str) -> reqwest::Response {
            self.browser
                .get(self.base.join(path).unwrap())
                .header("x-worker", node)
                .header("cookie", format!("session={session}"))
                .send()
                .await
                .unwrap()
        }

        async fn start(&self, node: &str, path: &str) -> (String, String) {
            let response = self.get(node, path, "alice").await;
            assert_eq!(response.status(), 303);
            let location = Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
            let fields: HashMap<_, _> = location.query_pairs().into_owned().collect();
            assert_eq!(fields["code_challenge_method"], "S256");
            assert!(!fields.contains_key("code_verifier"));
            (
                fields.get("state").unwrap().clone(),
                fields.get("code_challenge").unwrap().clone(),
            )
        }
    }

    async fn dispatch_postgres(worker: &PostgresSocialite, url: &Url, cookie: &str) -> HttpResult {
        let (session, user) = match cookie {
            "session=alice" => (ALICE_SESSION, Some(42)),
            "session=switched" => (ALICE_SESSION, Some(77)),
            "session=anonymous-alice" => (ALICE_SESSION, None),
            "session=bob" => (BOB_SESSION, Some(77)),
            _ => return Err(SocialiteError::OAuthError("Test session invalid".into())),
        };
        let (action, provider) = url.path().trim_start_matches('/').split_once('/').unwrap();
        match action {
            "start" => Ok((
                "303 See Other",
                Some(worker.redirect_to_provider(session, provider, true).await?),
                String::new(),
            )),
            "link" => Ok((
                "303 See Other",
                Some(
                    worker
                        .redirect_to_link_account(session, provider, user.unwrap(), true)
                        .await?,
                ),
                String::new(),
            )),
            "callback" => {
                let outcome = worker
                    .handle_browser_callback(
                        session,
                        provider,
                        CallbackParams::parse_query(url.query().unwrap_or_default())?,
                        user,
                    )
                    .await?;
                let body = match outcome {
                    CallbackOutcome::ProviderIdentity(user) => {
                        json!({"subject": user.id, "provider": user.provider})
                    }
                    CallbackOutcome::AccountLinked(account) => {
                        json!({"owner": account.user_id, "subject": account.provider_user_id})
                    }
                };
                Ok(("200 OK", None, body.to_string()))
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_SOCIALITE_TEST_POSTGRES_URL on loopback"]
    async fn postgres_slack_installation_survives_a_new_worker() {
        let mut fixture = PostgresFixture::new().await;
        let base = fixture.provider.url();
        let manager = SocialiteManager::new(SocialiteConfig::new())
            .with_provider_config(
                "slack-bot",
                ProviderConfig::new(
                    "test-app",
                    "test-secret",
                    "https://app.example.test/slack/callback",
                )
                .with_scopes(vec!["commands".into()]),
            )
            .unwrap()
            .with_provider_endpoints(
                "slack-bot",
                format!("{base}/authorize"),
                format!("{base}/token"),
                format!("{base}/unused"),
            )
            .unwrap();
        let first = PostgresSocialite::new(
            manager.clone(),
            PostgresSocialiteStore::new(
                pool(&fixture.db_url).await,
                &fixture.namespace,
                KeyRing::new(&fixture.key, &[]).unwrap(),
            )
            .unwrap(),
        );
        let redirect = first
            .redirect_to_install_slack_bot(ALICE_SESSION)
            .await
            .unwrap();
        drop(first);
        let next = PostgresSocialite::new(
            manager,
            PostgresSocialiteStore::new(
                pool(&fixture.db_url).await,
                &fixture.namespace,
                KeyRing::new(&fixture.key, &[]).unwrap(),
            )
            .unwrap(),
        );
        let redirect = Url::parse(&redirect).unwrap();
        let state = redirect
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1;
        let callback =
            || CallbackParams::parse_query(&format!("state={state}&code=fixture")).unwrap();
        let token = fixture.provider.mock("POST", "/token").with_status(200).with_body(
            r#"{"ok":true,"enterprise":{"id":"E123"},"bot_user_id":"U123","scope":"commands","token_type":"bot","access_token":"fixture-token"}"#
        ).expect(1).create_async().await;
        assert!(next
            .handle_slack_bot_installation(BOB_SESSION, callback())
            .await
            .is_err());
        let install = next
            .handle_slack_bot_installation(ALICE_SESSION, callback())
            .await
            .unwrap();
        assert_eq!(install.enterprise_id.as_deref(), Some("E123"));
        assert!(next
            .handle_slack_bot_installation(ALICE_SESSION, callback())
            .await
            .is_err());
        token.assert_async().await;
    }

    async fn pause_for_private_database_restart() -> bool {
        let Ok(directory) = std::env::var("RF_SOCIALITE_TEST_RESTART_SYNC") else {
            return false;
        };
        let directory = std::path::PathBuf::from(directory);
        std::fs::write(directory.join("ready"), []).unwrap();
        tokio::time::timeout(Duration::from_secs(25), async {
            while !directory.join("restarted").exists() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("fixture restarted its dedicated PostgreSQL process");
        true
    }

    #[tokio::test]
    #[ignore = "requires RF_SOCIALITE_TEST_POSTGRES_URL on loopback"]
    async fn postgres_oauth_survives_worker_replacement_and_preserves_atomic_ownership() {
        let mut fixture = PostgresFixture::new().await;
        let ttl = Duration::from_secs(30);
        let (first_pool, first_store) = fixture
            .install("first", &fixture.key, &[], "test", ttl)
            .await;
        let original_postmaster: time::OffsetDateTime =
            sqlx::query_scalar("SELECT pg_postmaster_start_time()")
                .fetch_one(&first_pool)
                .await
                .unwrap();
        let rotated_key = Encryptor::generate_key();
        let (state, challenge) = fixture.start("first", "link/first").await;

        let (stored_state, stored_session, ciphertext): (Vec<u8>, Vec<u8>, String) = sqlx::query_as(
            "SELECT state_digest, session_digest, encrypted_flow FROM rf_socialite_browser_flows WHERE namespace = $1"
        ).bind(&fixture.namespace).fetch_one(&first_pool).await.unwrap();
        let expected_state: [u8; 32] = Sha256::digest(state.as_bytes()).into();
        let expected_session: [u8; 32] = Sha256::digest(ALICE_SESSION.as_bytes()).into();
        assert_eq!(stored_state, expected_state);
        assert_eq!(stored_session, expected_session);
        assert!(!ciphertext.contains(&state) && !ciphertext.contains(ALICE_SESSION));
        let reader = KeyRing::new(&fixture.key, &[]).unwrap();
        let payload: Value = serde_json::from_str(&reader.decrypt(&ciphertext).unwrap()).unwrap();
        let verifier = payload["verifier"].as_str().unwrap();
        assert!(!ciphertext.contains(verifier));
        assert_eq!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
            challenge
        );

        drop(fixture.workers.lock().unwrap().remove("first"));
        drop(first_store);
        first_pool.close().await;
        let restarted_database = pause_for_private_database_restart().await;
        let (second_pool, second_store) = fixture
            .install("replica", &fixture.key, &[&rotated_key], "test", ttl)
            .await;
        if restarted_database {
            let new_postmaster: time::OffsetDateTime =
                sqlx::query_scalar("SELECT pg_postmaster_start_time()")
                    .fetch_one(&second_pool)
                    .await
                    .unwrap();
            assert!(new_postmaster > original_postmaster);
            eprintln!("Loopback flow resumed after a verified PostgreSQL postmaster restart");
        }

        let (replacement_pool, replacement_store) = fixture
            .install("replacement", &rotated_key, &[&fixture.key], "test", ttl)
            .await;
        let bad_key = Encryptor::generate_key();
        let (_wrong_key_pool, _) = fixture
            .install("wrong-key", &bad_key, &[], "test", ttl)
            .await;
        let (_other_config_pool, _) = fixture
            .install("wrong-registration", &fixture.key, &[], "different", ttl)
            .await;

        let callback = format!("callback/first?state={state}&code=restart-code");
        let token = token_mock(
            &mut fixture.provider,
            "first",
            "restart-code",
            &challenge,
            fixture.base.join("callback/first").unwrap().as_str(),
        )
        .await;
        let profile = profile_mock(&mut fixture.provider, "first", 1).await;
        for (worker, cookie) in [
            ("replica", "bob"),
            ("replica", "switched"),
            ("replica", "anonymous-alice"),
            ("wrong-key", "alice"),
            ("wrong-registration", "alice"),
        ] {
            assert_eq!(fixture.get(worker, &callback, cookie).await.status(), 400);
        }
        assert_eq!(
            fixture
                .get("replica", &callback.replace("/first?", "/second?"), "alice")
                .await
                .status(),
            400,
        );
        let (a, b) = tokio::join!(
            fixture.get("replica", &callback, "alice"),
            fixture.get("replacement", &callback, "alice"),
        );
        let (winner, loser) = if a.status() == 200 { (a, b) } else { (b, a) };
        assert_eq!(winner.status(), 200);
        assert_eq!(loser.status(), 400);
        assert_eq!(winner.json::<Value>().await.unwrap()["owner"], 42);
        token.assert_async().await;
        profile.assert_async().await;

        let encrypted: String = sqlx::query_scalar(
            "SELECT encrypted_tokens FROM rf_socialite_accounts
             WHERE namespace = $1 AND provider = 'first' AND provider_user_id = '12345'",
        )
        .bind(&fixture.namespace)
        .fetch_one(&second_pool)
        .await
        .unwrap();
        assert!(!encrypted.contains("fixture-access") && !encrypted.contains("fixture-refresh"));
        let linked = replacement_store
            .find("first", "12345")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(linked.user_id, 42);
        assert_eq!(linked.refresh_token.as_deref(), Some("fixture-refresh"));
        assert!(linked.expires_at.is_some());

        // Concurrent storage inserts must return the same persisted row and preserve its credentials.
        let expiry = "1969-12-31T23:59:59.999999Z".parse().unwrap();
        let left = SocialAccount::new(42, "first", "contested-subject", "left-access")
            .with_refresh_token("left-refresh")
            .with_expires_at(expiry);
        let right = SocialAccount::new(77, "first", "contested-subject", "right-access")
            .with_refresh_token("right-refresh")
            .with_expires_at(expiry);
        let (left, right) = tokio::join!(
            second_store.insert_if_absent(left),
            replacement_store.insert_if_absent(right),
        );
        let (left, right) = (left.unwrap(), right.unwrap());
        assert_eq!(left.id, right.id);
        assert_eq!(left.user_id, right.user_id);
        assert_eq!(left.expires_at, Some(expiry));
        assert_eq!(right.expires_at, Some(expiry));
        let (access, refresh) = if left.user_id == 42 {
            ("left-access", "left-refresh")
        } else {
            ("right-access", "right-refresh")
        };
        assert_eq!(left.access_token, access);
        assert_eq!(right.refresh_token.as_deref(), Some(refresh));

        // Isolation uses namespace as well as the browser and provider.
        let other_namespace = PostgresSocialiteStore::new(
            replacement_pool.clone(),
            "separate-application",
            KeyRing::new(&rotated_key, &[&fixture.key]).unwrap(),
        )
        .unwrap();
        assert!(other_namespace
            .find("first", "12345")
            .await
            .unwrap()
            .is_none());

        let (expiry_pool, expiry_store) = fixture
            .install(
                "expiry",
                &fixture.key,
                &[],
                "test",
                Duration::from_millis(100),
            )
            .await;
        let (expired, _) = fixture.start("expiry", "start/first").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            fixture
                .get(
                    "replica",
                    &format!("callback/first?state={expired}&code=ignored"),
                    "alice"
                )
                .await
                .status(),
            400,
        );
        assert_eq!(expiry_store.cleanup_expired().await.unwrap(), 1);
        for sql in [
            "DELETE FROM rf_socialite_browser_flows WHERE namespace = $1",
            "DELETE FROM rf_socialite_accounts WHERE namespace = $1",
        ] {
            sqlx::query(sql)
                .bind(&fixture.namespace)
                .execute(&expiry_pool)
                .await
                .unwrap();
        }
    }
}

#[path = "../../../scripts/fixtures/loopback_signing.rs"]
mod loopback_signing;

#[tokio::test]
async fn oidc_verifies_provider_keys_and_subject_across_rotation() {
    use jsonwebtoken::{encode, Algorithm, Header};
    use rf_socialite::{Driver, OpenIdValidation, Provider};

    let mut provider = Server::new_async().await;
    let base = provider.url();
    let issuer = format!("{base}/issuer");
    let discovery = provider
        .mock("GET", "/issuer/.well-known/openid-configuration")
        .with_status(200)
        .with_body(
            json!({
                "issuer":issuer, "jwks_uri":format!("{base}/jwks"),
                "id_token_signing_alg_values_supported":["RS256"],
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let config = OpenIdValidation::discover(&issuer).await.unwrap();
    discovery.assert_async().await;
    provider.reset();
    let (key_a, jwk_a) = loopback_signing::signing_key("oidc-a");
    let (key_b, jwk_b) = loopback_signing::signing_key("oidc-b");
    for (key_id, signing_key, jwk, rejected_claim) in [
        ("oidc-a", &key_a, &jwk_a, None),
        ("oidc-b", &key_b, &jwk_b, None),
        (
            "oidc-b",
            &key_b,
            &jwk_b,
            Some(("iss", "https://other.example.test")),
        ),
        ("oidc-b", &key_b, &jwk_b, Some(("aud", "other-client"))),
        ("oidc-b", &key_b, &jwk_b, Some(("nonce", "different-login"))),
        ("oidc-b", &key_b, &jwk_b, Some(("sub", "different-account"))),
    ] {
        let mut driver = Driver::new(Provider::LinkedInOpenId)
            .client_id("loopback-client")
            .client_secret("test-only-secret")
            .redirect_url("https://app.example.test/callback")
            .endpoints(
                format!("{base}/authorize"),
                format!("{base}/token"),
                format!("{base}/profile"),
            )
            .state("test-state-for-one-browser")
            .with_openid_validation(config.clone())
            .build()
            .unwrap();
        let redirect = Url::parse(&driver.redirect().unwrap()).unwrap();
        let nonce = redirect
            .query_pairs()
            .find(|(key, _)| key == "nonce")
            .unwrap()
            .1;
        let now = jsonwebtoken::get_current_timestamp();
        let mut claims = json!({"iss":issuer, "aud":"loopback-client", "sub":"same-account",
                                "nonce":nonce, "iat":now, "exp":now+60});
        if let Some((field, value)) = rejected_claim {
            claims[field] = json!(value);
        }
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(key_id.into());
        let jwt = encode(&header, &claims, signing_key).unwrap();
        let token = provider
            .mock("POST", "/token")
            .with_status(200)
            .with_body(
                json!({"access_token":"fixture-access","id_token":jwt,"token_type":"Bearer"})
                    .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let jwks = provider
            .mock("GET", "/jwks")
            .with_status(200)
            .with_body(format!(r#"{{"keys":[{jwk}]}}"#))
            .expect(1)
            .create_async()
            .await;
        let profile = provider
            .mock("GET", "/profile")
            .with_status(200)
            .with_body(r#"{"sub":"same-account"}"#)
            .expect(usize::from(
                rejected_claim.is_none_or(|(field, _)| field == "sub"),
            ))
            .create_async()
            .await;
        let result = driver.user_from_code("fixture-code").await;
        if rejected_claim.is_none() {
            assert_eq!(result.unwrap().id, "same-account");
        } else {
            assert!(result.is_err());
        }
        token.assert_async().await;
        jwks.assert_async().await;
        profile.assert_async().await;
        provider.reset();
    }
}

#[tokio::test]
async fn slack_bot_installation_binds_browser_and_reads_workspace() {
    use rf_socialite::routes::{handle_slack_bot_installation, redirect_to_install_slack_bot};

    let mut provider = Server::new_async().await;
    let base = provider.url();
    let manager = SocialiteManager::new(SocialiteConfig::new())
        .with_provider_config(
            "slack-bot",
            ProviderConfig::new(
                "local-app",
                "fixture-secret",
                "https://example.test/slack/callback",
            )
            .with_scopes(vec!["commands".into(), "chat:write".into()]),
        )
        .unwrap()
        .with_provider_endpoints(
            "slack-bot",
            format!("{base}/authorize"),
            format!("{base}/token"),
            format!("{base}/unused"),
        )
        .unwrap();
    let browser = manager.for_session("installing-browser").unwrap();
    let foreign = manager.for_session("other-browser").unwrap();
    let url = Url::parse(&redirect_to_install_slack_bot(&browser).unwrap()).unwrap();
    let fields: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(fields["scope"], "commands,chat:write");
    let callback = || {
        CallbackParams::parse_query(&format!("state={}&code=fixture-code", fields["state"]))
            .unwrap()
    };
    let token = provider.mock("POST", "/token").with_status(200).with_body(
        r#"{"ok":true,"team":{"id":"T123"},"bot_user_id":"U123","scope":"commands,chat:write","token_type":"bot","access_token":"fixture-token"}"#
    ).expect(1).create_async().await;
    assert!(handle_slack_bot_installation(&foreign, callback())
        .await
        .is_err());
    let installation = handle_slack_bot_installation(&browser, callback())
        .await
        .unwrap();
    assert_eq!(installation.team_id.as_deref(), Some("T123"));
    assert_eq!(installation.scopes, ["commands", "chat:write"]);
    assert!(handle_slack_bot_installation(&browser, callback())
        .await
        .is_err());
    token.assert_async().await;
}

#[tokio::test]
async fn github_returns_only_the_verified_primary_private_email() {
    let mut provider = Server::new_async().await;
    let base = provider.url();
    let driver = rf_socialite::Driver::new(rf_socialite::Provider::GitHub)
        .client_id("fixture")
        .client_secret("fixture-secret")
        .redirect_url("https://app.example.test/oauth")
        .endpoints(
            format!("{base}/authorize"),
            format!("{base}/token"),
            format!("{base}/user"),
        )
        .build()
        .unwrap();
    let profile = provider
        .mock("GET", "/user")
        .match_header("authorization", "Bearer fixture-access")
        .with_status(200)
        .with_body(r#"{"id":42,"login":"fixture","email":null}"#)
        .expect(1)
        .create_async()
        .await;
    let addresses = provider
        .mock("GET", "/user/emails")
        .match_header("authorization", "Bearer fixture-access")
        .with_status(200)
        .with_body(
            r#"[
            {"email":"alias@example.test","primary":false,"verified":true},
            {"email":"primary@example.test","primary":true,"verified":true}
        ]"#,
        )
        .expect(1)
        .create_async()
        .await;
    let account = driver.user_from_token("fixture-access").await.unwrap();
    assert_eq!(account.email.as_deref(), Some("primary@example.test"));
    assert_eq!(account.raw.verified_email, Some(true));
    profile.assert_async().await;
    addresses.assert_async().await;
}
