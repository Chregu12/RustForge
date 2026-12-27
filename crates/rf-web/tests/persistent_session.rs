#![cfg(any(
    feature = "session-sqlite",
    feature = "session-postgres",
    feature = "session-redis"
))]

#[cfg(feature = "session-sqlite")]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::State,
    http::{header, StatusCode},
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::{get as route_get, post as route_post},
    Json, Router,
};
use cookie::Cookie;
use rf_web::{
    current_csrf_token, session_scope_with, CsrfLayer, SameSite, SessionConfig,
    SessionFacade as Session, SessionMiddleware,
};
use serde_json::{json, Value};
#[cfg(feature = "session-postgres")]
use sqlx::{postgres::PgPoolOptions, PgPool};
#[cfg(feature = "session-sqlite")]
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    SqlitePool,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle, time::timeout};

const WAIT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(3600);
const COOKIE: &str = "workspace_session";

enum Connection {
    #[cfg(feature = "session-sqlite")]
    Sqlite(PathBuf),
    #[cfg(feature = "session-postgres")]
    Postgres(String),
    #[cfg(feature = "session-redis")]
    Redis(String),
}

impl Connection {
    async fn pool(&self) -> Pool {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(url) => Pool::Redis(redis::Client::open(url.as_str()).unwrap()),
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(path) => Pool::Sqlite(
                SqlitePoolOptions::new()
                    .max_connections(3)
                    .connect_with(
                        SqliteConnectOptions::new()
                            .filename(path)
                            .create_if_missing(true)
                            .journal_mode(SqliteJournalMode::Wal)
                            .busy_timeout(WAIT),
                    )
                    .await
                    .unwrap(),
            ),
            #[cfg(feature = "session-postgres")]
            Self::Postgres(url) => Pool::Postgres(
                PgPoolOptions::new()
                    .max_connections(3)
                    .acquire_timeout(WAIT)
                    .connect(url)
                    .await
                    .unwrap(),
            ),
        }
    }

    fn pass_to(&self, command: &mut std::process::Command) {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(url) => command
                .env("RF_WEB_TEST_WORKER_BACKEND", "redis")
                .env("RF_WEB_TEST_WORKER_DATABASE", url),
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(path) => command
                .env("RF_WEB_TEST_WORKER_BACKEND", "sqlite")
                .env("RF_WEB_TEST_WORKER_DATABASE", path),
            #[cfg(feature = "session-postgres")]
            Self::Postgres(url) => command
                .env("RF_WEB_TEST_WORKER_BACKEND", "postgres")
                .env("RF_WEB_TEST_WORKER_DATABASE", url),
        };
    }

    fn from_worker_env() -> Self {
        let database =
            std::env::var_os("RF_WEB_TEST_WORKER_DATABASE").expect("provided by restart test");
        match std::env::var("RF_WEB_TEST_WORKER_BACKEND").as_deref() {
            #[cfg(feature = "session-redis")]
            Ok("redis") => Self::Redis(database.into_string().expect("valid Redis URL")),
            #[cfg(feature = "session-sqlite")]
            Ok("sqlite") => Self::Sqlite(PathBuf::from(database)),
            #[cfg(feature = "session-postgres")]
            Ok("postgres") => Self::Postgres(database.into_string().expect("valid PostgreSQL URL")),
            _ => panic!("restart test must configure a backend"),
        }
    }
}

enum Pool {
    #[cfg(feature = "session-sqlite")]
    Sqlite(SqlitePool),
    #[cfg(feature = "session-postgres")]
    Postgres(PgPool),
    #[cfg(feature = "session-redis")]
    Redis(redis::Client),
}

impl Pool {
    async fn middleware(&self, namespace: &str, config: SessionConfig) -> SessionMiddleware {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(client) => {
                SessionMiddleware::redis(client.clone(), namespace, config, IDLE)
                    .await
                    .unwrap()
            }
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(pool) => SessionMiddleware::sqlite(pool.clone(), namespace, config, IDLE)
                .await
                .unwrap(),
            #[cfg(feature = "session-postgres")]
            Self::Postgres(pool) => {
                SessionMiddleware::postgres(pool.clone(), namespace, config, IDLE)
                    .await
                    .unwrap()
            }
        }
    }

    async fn expire(&self, namespace: &str, id: &str) {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(client) => {
                let mut connection = client.get_multiplexed_async_connection().await.unwrap();
                let updated: i64 = redis::cmd("PEXPIRE")
                    .arg(redis_session_key(namespace, id))
                    .arg(0)
                    .query_async(&mut connection)
                    .await
                    .unwrap();
                assert_eq!(updated, 1);
            }
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(pool) => {
                sqlx::query(
                    "UPDATE rf_web_sessions SET expires_at = 0 WHERE namespace = ? AND id = ?",
                )
                .bind(namespace)
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
            }
            #[cfg(feature = "session-postgres")]
            Self::Postgres(pool) => {
                sqlx::query("UPDATE rf_web_sessions SET expires_at = 'epoch' WHERE namespace = $1 AND id = $2")
                    .bind(namespace).bind(id).execute(pool).await.unwrap();
            }
        }
    }

    async fn count_ids(&self, namespace: &str, first: &str, second: &str) -> i64 {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(client) => {
                let mut connection = client.get_multiplexed_async_connection().await.unwrap();
                redis::cmd("EXISTS")
                    .arg(redis_session_key(namespace, first))
                    .arg(redis_session_key(namespace, second))
                    .query_async(&mut connection)
                    .await
                    .unwrap()
            }
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(pool) => sqlx::query_scalar(
                "SELECT COUNT(*) FROM rf_web_sessions WHERE namespace = ? AND id IN (?, ?)",
            )
            .bind(namespace)
            .bind(first)
            .bind(second)
            .fetch_one(pool)
            .await
            .unwrap(),
            #[cfg(feature = "session-postgres")]
            Self::Postgres(pool) => sqlx::query_scalar(
                "SELECT COUNT(*) FROM rf_web_sessions WHERE namespace = $1 AND id IN ($2, $3)",
            )
            .bind(namespace)
            .bind(first)
            .bind(second)
            .fetch_one(pool)
            .await
            .unwrap(),
        }
    }

    async fn close(&self) -> bool {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(_) => false,
            #[cfg(feature = "session-sqlite")]
            Self::Sqlite(pool) => {
                pool.close().await;
                true
            }
            #[cfg(feature = "session-postgres")]
            Self::Postgres(pool) => {
                pool.close().await;
                true
            }
        }
    }

    fn expired_to_prune(&self) -> u64 {
        match self {
            #[cfg(feature = "session-redis")]
            Self::Redis(_) => 0,
            #[cfg(any(feature = "session-sqlite", feature = "session-postgres"))]
            _ => 1,
        }
    }
}

#[cfg(feature = "session-redis")]
fn redis_session_key(namespace: &str, id: &str) -> String {
    format!("rf-web:{{{namespace}}}:{id}")
}

struct Database {
    _directory: TempDir,
    connection: Connection,
    namespace: String,
}

impl Database {
    #[cfg(feature = "session-redis")]
    fn redis() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let namespace = format!(
            "session_{}",
            directory
                .path()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .trim_start_matches('.')
        );
        let url = std::env::var("RF_WEB_SESSION_TEST_REDIS_URL")
            .expect("use a disposable local Redis database");
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert!(matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")));
        Self {
            _directory: directory,
            connection: Connection::Redis(url),
            namespace,
        }
    }

    #[cfg(feature = "session-sqlite")]
    fn sqlite() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::Sqlite(directory.path().join("sessions.sqlite"));
        Self {
            _directory: directory,
            connection,
            namespace: "test-application".to_owned(),
        }
    }

    #[cfg(feature = "session-postgres")]
    fn postgres() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let namespace = directory
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let url = std::env::var("RF_WEB_SESSION_TEST_POSTGRES_URL")
            .expect("use a disposable local PostgreSQL database");
        Self {
            _directory: directory,
            connection: Connection::Postgres(url),
            namespace,
        }
    }
}

fn config() -> SessionConfig {
    SessionConfig::new()
        .cookie_name(COOKIE)
        .path("/app")
        .domain("example.test")
        .lifetime(1800)
        .http_only(true)
        .secure(true)
        .same_site(SameSite::Strict)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(WAIT)
        .build()
        .unwrap()
}

#[derive(Default)]
struct Paused {
    loaded: Notify,
    release: Notify,
}

impl Paused {
    async fn start(
        &self,
        client: &reqwest::Client,
        base: &str,
        snapshot: &Snapshot,
    ) -> JoinHandle<reqwest::Response> {
        let client = client.clone();
        let base = base.to_owned();
        let cookie = snapshot.cookie.clone();
        let request =
            tokio::spawn(async move { get(&client, &base, "pause", Some(&cookie)).await });
        timeout(WAIT, self.loaded.notified()).await.unwrap();
        request
    }

    async fn release_and_check_conflict(&self, request: JoinHandle<reqwest::Response>) {
        self.release.notify_one();
        let response = request.await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
}

async fn pause(State(state): State<Arc<Paused>>) -> Json<Value> {
    Session::put("notification", json!("a pending write"));
    state.loaded.notify_one();
    state.release.notified().await;
    inspect().await
}

async fn seed() -> Json<Value> {
    Session::put("basket", json!("blue notebook"));
    inspect().await
}

async fn login(body: String) -> Response {
    if body != "fixture-password" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Session::put("user", json!(42));
    Session::regenerate();
    Session::flash("notice", json!("signed in"));
    inspect().await.into_response()
}

async fn logout() -> Json<Value> {
    Session::invalidate();
    inspect().await
}

async fn inspect() -> Json<Value> {
    Json(json!({
        "basket": Session::get("basket"),
        "user": Session::get("user"),
        "notice": Session::get("notice"),
        "notification": Session::get("notification"),
        "csrf": current_csrf_token().unwrap().token(),
    }))
}

fn routes(sessions: SessionMiddleware, paused: Arc<Paused>) -> Router {
    handlers()
        .layer(from_fn_with_state(sessions, session_scope_with))
        .with_state(paused)
}

fn handlers() -> Router<Arc<Paused>> {
    Router::new()
        .route("/app/seed", route_get(seed))
        .route("/app/session", route_get(inspect))
        .route("/app/login", route_post(login))
        .route(
            "/app/announce",
            route_post(|| async {
                rf_response::Response::redirect("/app/session")
                    .with("notice", "first")
                    .with("notice", "Profil gespeichert – Zürich")
                    .with("notification", "Account updated")
            }),
        )
        .route("/app/logout", route_post(logout))
        .route("/app/pause", route_get(pause))
        .layer(CsrfLayer::new().bind_to_session())
}

struct Worker {
    base: String,
    job: JoinHandle<()>,
}

impl Worker {
    async fn start(sessions: SessionMiddleware, paused: Arc<Paused>) -> Self {
        Self::start_router(routes(sessions, paused)).await
    }

    async fn start_router(router: Router) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let job = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { base, job }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.job.abort();
    }
}

struct Snapshot {
    cookie: String,
    body: Value,
}

impl Snapshot {
    async fn read(response: reqwest::Response) -> Self {
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = set_cookie(&response);
        let body = response.json().await.unwrap();
        Self {
            cookie: format!("{}={}", cookie.name(), cookie.value()),
            body,
        }
    }

    fn id(&self) -> &str {
        self.cookie.split_once('=').unwrap().1
    }

    fn csrf(&self) -> &str {
        self.body["csrf"].as_str().unwrap()
    }
}

fn set_cookie(response: &reqwest::Response) -> Cookie<'static> {
    Cookie::parse(
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_owned(),
    )
    .unwrap()
}

async fn get(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    cookie: Option<&str>,
) -> reqwest::Response {
    let request = client.get(format!("{base}/app/{path}"));
    let request = if let Some(cookie) = cookie {
        request.header(header::COOKIE, cookie)
    } else {
        request
    };
    request.send().await.unwrap()
}

async fn post(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    snapshot: &Snapshot,
    body: &'static str,
) -> reqwest::Response {
    client
        .post(format!("{base}/app/{path}"))
        .header(header::COOKIE, &snapshot.cookie)
        .header("X-CSRF-TOKEN", snapshot.csrf())
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn verify_cross_worker_sessions(database: Database) {
    let pool = database.connection.pool().await;
    let sessions = pool.middleware(&database.namespace, config()).await;
    let first = Worker::start(sessions, Arc::default()).await;
    let other_pool = database.connection.pool().await;
    let other = other_pool.middleware(&database.namespace, config()).await;
    let paused = Arc::<Paused>::default();
    let second = Worker::start(other, paused.clone()).await;
    let client = client();

    let response = get(&client, &first.base, "seed", None).await;
    let cookie = set_cookie(&response);
    assert_eq!(cookie.name(), COOKIE);
    assert_eq!(cookie.path(), Some("/app"));
    assert_eq!(cookie.domain(), Some("example.test"));
    assert_eq!(cookie.secure(), Some(true));
    assert_eq!(cookie.http_only(), Some(true));
    assert_eq!(cookie.same_site(), Some(cookie::SameSite::Strict));
    assert_eq!(
        cookie.max_age(),
        Some(cookie::time::Duration::seconds(1800))
    );
    let visitor = Snapshot::read(response).await;
    assert_eq!(visitor.body["basket"], "blue notebook");

    let observed =
        Snapshot::read(get(&client, &second.base, "session", Some(&visitor.cookie)).await).await;
    assert_eq!(observed.cookie, visitor.cookie);
    assert_eq!(observed.body, visitor.body);
    let anonymous = Snapshot::read(get(&client, &second.base, "session", None).await).await;
    assert_ne!(anonymous.cookie, visitor.cookie);
    assert!(anonymous.body["basket"].is_null());

    let separate_namespace = format!("{}-separate", database.namespace);
    let separate = pool.middleware(&separate_namespace, config()).await;
    let unrelated = Worker::start(separate, Arc::default()).await;
    let same_cookie_other_app =
        Snapshot::read(get(&client, &unrelated.base, "session", Some(&visitor.cookie)).await).await;
    assert_ne!(same_cookie_other_app.cookie, visitor.cookie);
    assert!(same_cookie_other_app.body["basket"].is_null());

    let failed_login = post(&client, &second.base, "login", &visitor, "invalid").await;
    assert_eq!(failed_login.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(set_cookie(&failed_login).value(), visitor.id());
    let stale_before_rotation = paused.start(&client, &second.base, &visitor).await;
    let logged_in =
        Snapshot::read(post(&client, &second.base, "login", &visitor, "fixture-password").await)
            .await;
    paused
        .release_and_check_conflict(stale_before_rotation)
        .await;
    assert_ne!(logged_in.cookie, visitor.cookie);
    assert_ne!(logged_in.csrf(), visitor.csrf());
    assert_eq!(logged_in.body["user"], 42);
    assert_eq!(logged_in.body["basket"], "blue notebook");

    let first_authenticated =
        Snapshot::read(get(&client, &first.base, "session", Some(&logged_in.cookie)).await).await;
    assert_eq!(first_authenticated.body["notice"], "signed in");
    let later =
        Snapshot::read(get(&client, &first.base, "session", Some(&logged_in.cookie)).await).await;
    assert!(later.body["notice"].is_null());

    let redirect = post(&client, &second.base, "announce", &later, "").await;
    assert_eq!(redirect.status(), StatusCode::FOUND);
    assert_eq!(redirect.headers()[header::LOCATION], "/app/session");
    assert!(!redirect
        .headers()
        .keys()
        .any(|key| key.as_str().starts_with("x-flash")));
    assert_eq!(set_cookie(&redirect).value(), later.id());
    let shown =
        Snapshot::read(get(&client, &first.base, "session", Some(&later.cookie)).await).await;
    assert_eq!(shown.body["notice"], "Profil gespeichert – Zürich");
    assert_eq!(shown.body["notification"], "Account updated");
    let next =
        Snapshot::read(get(&client, &second.base, "session", Some(&shown.cookie)).await).await;
    assert!(next.body["notice"].is_null());
    assert!(next.body["notification"].is_null());
    assert_eq!(next.body["user"], 42);
    let pre_login_id =
        Snapshot::read(get(&client, &first.base, "session", Some(&visitor.cookie)).await).await;
    assert_ne!(pre_login_id.cookie, visitor.cookie);
    assert!(pre_login_id.body["user"].is_null());

    let stale_before_update = paused.start(&client, &second.base, &logged_in).await;
    let current =
        Snapshot::read(get(&client, &first.base, "seed", Some(&logged_in.cookie)).await).await;
    assert_eq!(current.cookie, logged_in.cookie);
    paused.release_and_check_conflict(stale_before_update).await;
    let stale_before_logout = paused.start(&client, &second.base, &logged_in).await;
    let logged_out =
        Snapshot::read(post(&client, &first.base, "logout", &logged_in, "").await).await;
    assert_ne!(logged_out.cookie, logged_in.cookie);
    assert_ne!(logged_out.csrf(), logged_in.csrf());
    assert!(logged_out.body["user"].is_null());
    assert!(logged_out.body["basket"].is_null());
    paused.release_and_check_conflict(stale_before_logout).await;

    let replay =
        Snapshot::read(get(&client, &second.base, "session", Some(&logged_in.cookie)).await).await;
    assert_ne!(replay.cookie, logged_in.cookie);
    assert!(replay.body["user"].is_null());
    let old_ids = pool
        .count_ids(&database.namespace, visitor.id(), logged_in.id())
        .await;
    assert_eq!(old_ids, 0);

    let now_anonymous =
        Snapshot::read(get(&client, &second.base, "session", Some(&logged_out.cookie)).await).await;
    assert_eq!(now_anonymous.cookie, logged_out.cookie);
    assert!(now_anonymous.body["user"].is_null());
}

async fn verify_expired_ids_and_unavailable_storage(database: Database) {
    let pool = database.connection.pool().await;
    let sessions = pool
        .middleware(
            &database.namespace,
            SessionConfig::new().cookie_name(COOKIE).session_cookie(),
        )
        .await;
    let paused = Arc::<Paused>::default();
    let app = Worker::start(sessions.clone(), paused.clone()).await;
    let client = client();
    let response = get(&client, &app.base, "seed", None).await;
    assert_eq!(set_cookie(&response).max_age(), None);
    let original = Snapshot::read(response).await;
    let stale_before_expiry = paused.start(&client, &app.base, &original).await;
    pool.expire(&database.namespace, original.id()).await;

    let replacement =
        Snapshot::read(get(&client, &app.base, "session", Some(&original.cookie)).await).await;
    assert_ne!(replacement.cookie, original.cookie);
    assert!(replacement.body["basket"].is_null());
    assert_eq!(
        sessions.prune_expired().await.unwrap(),
        pool.expired_to_prune()
    );
    paused.release_and_check_conflict(stale_before_expiry).await;
    let still_absent =
        Snapshot::read(get(&client, &app.base, "session", Some(&original.cookie)).await).await;
    assert_ne!(still_absent.cookie, original.cookie);
    assert!(still_absent.body["basket"].is_null());

    if pool.close().await {
        let failed = get(&client, &app.base, "session", Some(&replacement.cookie)).await;
        assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!failed.headers().contains_key(header::SET_COOKIE));
    }
}

struct WorkerProcess {
    child: std::process::Child,
    base: String,
}

impl WorkerProcess {
    fn start(database: &Database) -> Self {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let mut command = Command::new(std::env::current_exe().unwrap());
        database.connection.pass_to(&mut command);
        let child = command
            .args([
                "--exact",
                "serve_session_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("RF_WEB_TEST_WORKER_NAMESPACE", &database.namespace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut worker = Self {
            child,
            base: String::new(),
        };
        let stdout = worker.child.stdout.take().unwrap();
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some((_, address)) = line.split_once("RF_SESSION_WORKER=") {
                worker.base = format!("http://{address}");
                return worker;
            }
        }
        panic!("the session worker exited before opening its loopback socket");
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Invoked by the restart test in a fresh process with its own connection pool.
#[tokio::test]
#[ignore = "child process fixture for sessions_survive_a_process_restart"]
async fn serve_session_worker() {
    let connection = Connection::from_worker_env();
    let namespace =
        std::env::var("RF_WEB_TEST_WORKER_NAMESPACE").expect("provided by restart test");
    let sessions = connection
        .pool()
        .await
        .middleware(&namespace, config())
        .await;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    println!("RF_SESSION_WORKER={}", listener.local_addr().unwrap());
    axum::serve(listener, routes(sessions, Arc::default()))
        .await
        .unwrap();
}

async fn verify_process_restart(database: Database) {
    let client = client();
    let worker = WorkerProcess::start(&database);
    let original = Snapshot::read(get(&client, &worker.base, "seed", None).await).await;
    let logged_in = Snapshot::read(
        post(
            &client,
            &worker.base,
            "login",
            &original,
            "fixture-password",
        )
        .await,
    )
    .await;
    drop(worker);

    let restarted = WorkerProcess::start(&database);
    let recovered =
        Snapshot::read(get(&client, &restarted.base, "session", Some(&logged_in.cookie)).await)
            .await;
    assert_eq!(recovered.cookie, logged_in.cookie);
    assert_eq!(recovered.csrf(), logged_in.csrf());
    assert_eq!(recovered.body["user"], 42);
    assert_eq!(recovered.body["basket"], "blue notebook");
    assert_eq!(recovered.body["notice"], "signed in");
    let replay =
        Snapshot::read(get(&client, &restarted.base, "session", Some(&original.cookie)).await)
            .await;
    assert_ne!(replay.cookie, original.cookie);
    assert!(replay.body["user"].is_null());
}

#[cfg(feature = "session-sqlite")]
#[tokio::test]
async fn sessions_cross_workers_and_keep_only_the_latest_id() {
    verify_cross_worker_sessions(Database::sqlite()).await;
}

#[cfg(feature = "session-sqlite")]
#[tokio::test]
async fn expired_ids_and_unavailable_storage_fail_closed() {
    verify_expired_ids_and_unavailable_storage(Database::sqlite()).await;
}

#[cfg(feature = "session-sqlite")]
#[tokio::test]
async fn sessions_survive_a_process_restart() {
    verify_process_restart(Database::sqlite()).await;
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_sessions_cross_replicas_and_keep_only_the_latest_id() {
    verify_cross_worker_sessions(Database::postgres()).await;
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_expired_ids_and_unavailable_storage_fail_closed() {
    verify_expired_ids_and_unavailable_storage(Database::postgres()).await;
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_sessions_survive_a_process_restart() {
    verify_process_restart(Database::postgres()).await;
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_replicas_can_initialize_an_empty_schema_concurrently() {
    use sqlx::{postgres::PgConnectOptions, AssertSqlSafe};

    let database = Database::postgres();
    let url = std::env::var("RF_WEB_SESSION_TEST_POSTGRES_URL").unwrap();
    let admin = PgPoolOptions::new()
        .acquire_timeout(WAIT)
        .connect(&url)
        .await
        .unwrap();
    let suffix: String = database
        .namespace
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let schema = format!("rf_web_session_{}", suffix.to_ascii_lowercase());
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();

    let options = url
        .parse::<PgConnectOptions>()
        .unwrap()
        .options([("search_path", schema.as_str())]);
    let (first, second) = tokio::join!(
        PgPoolOptions::new()
            .acquire_timeout(WAIT)
            .connect_with(options.clone()),
        PgPoolOptions::new()
            .acquire_timeout(WAIT)
            .connect_with(options),
    );
    let first = first.unwrap();
    let second = second.unwrap();
    let (first, second) = tokio::join!(
        SessionMiddleware::postgres(first, &database.namespace, config(), IDLE),
        SessionMiddleware::postgres(second, &database.namespace, config(), IDLE),
    );
    let first = Worker::start(first.unwrap(), Arc::default()).await;
    let second = Worker::start(second.unwrap(), Arc::default()).await;
    let client = client();
    let original = Snapshot::read(get(&client, &first.base, "seed", None).await).await;
    let shared =
        Snapshot::read(get(&client, &second.base, "session", Some(&original.cookie)).await).await;
    assert_eq!(shared.cookie, original.cookie);
    assert_eq!(shared.body, original.body);
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_waiting_for_a_row_lock_does_not_refresh_an_expired_id() {
    use sqlx::postgres::PgConnectOptions;

    let database = Database::postgres();
    let namespace = &database.namespace;
    let url = std::env::var("RF_WEB_SESSION_TEST_POSTGRES_URL").unwrap();
    let options = url
        .parse::<PgConnectOptions>()
        .unwrap()
        .application_name(namespace);
    let pool = PgPoolOptions::new()
        .acquire_timeout(WAIT)
        .connect_with(options)
        .await
        .unwrap();
    let admin = PgPoolOptions::new()
        .acquire_timeout(WAIT)
        .connect(&url)
        .await
        .unwrap();
    let sessions = SessionMiddleware::postgres(pool, namespace, config(), IDLE)
        .await
        .unwrap();
    let paused = Arc::<Paused>::default();
    let app = Worker::start(sessions, paused.clone()).await;
    let client = client();
    let original = Snapshot::read(get(&client, &app.base, "seed", None).await).await;
    let request = paused.start(&client, &app.base, &original).await;

    sqlx::query(
        "UPDATE rf_web_sessions SET expires_at = clock_timestamp() + INTERVAL '2 seconds'
         WHERE namespace = $1 AND id = $2",
    )
    .bind(namespace)
    .bind(original.id())
    .execute(&admin)
    .await
    .unwrap();
    let mut transaction = admin.begin().await.unwrap();
    sqlx::query("SELECT id FROM rf_web_sessions WHERE namespace = $1 AND id = $2 FOR UPDATE")
        .bind(namespace)
        .bind(original.id())
        .fetch_one(&mut *transaction)
        .await
        .unwrap();
    paused.release.notify_one();

    timeout(WAIT, async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_stat_activity
                    WHERE application_name = $1 AND wait_event_type = 'Lock'
                )",
            )
            .bind(namespace)
            .fetch_one(&admin)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    sqlx::query(
        "SELECT pg_sleep(GREATEST(0, EXTRACT(EPOCH FROM expires_at - clock_timestamp())))
         FROM rf_web_sessions WHERE namespace = $1 AND id = $2",
    )
    .bind(namespace)
    .bind(original.id())
    .execute(&admin)
    .await
    .unwrap();
    transaction.commit().await.unwrap();

    let response = request.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let new =
        Snapshot::read(get(&client, &app.base, "session", Some(&original.cookie)).await).await;
    assert_ne!(new.cookie, original.cookie);
    assert!(new.body["basket"].is_null());
}

#[cfg(feature = "session-redis")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_REDIS_URL on a disposable local Redis instance"]
async fn redis_sessions_cross_replicas_and_keep_only_the_latest_id() {
    verify_cross_worker_sessions(Database::redis()).await;
}

#[cfg(feature = "session-redis")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_REDIS_URL on a disposable local Redis instance"]
async fn redis_expired_ids_cannot_be_recreated_by_in_flight_requests() {
    verify_expired_ids_and_unavailable_storage(Database::redis()).await;
}

#[cfg(feature = "session-redis")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_REDIS_URL on a disposable local Redis instance"]
async fn redis_sessions_survive_a_process_restart() {
    verify_process_restart(Database::redis()).await;
}

#[cfg(feature = "session-postgres")]
#[tokio::test]
#[ignore = "requires RF_WEB_SESSION_TEST_POSTGRES_URL on a disposable local PostgreSQL instance"]
async fn postgres_session_blocking_serializes_handlers_across_replicas() {
    use rf_web::PostgresSessionBlocking;

    let db = Database::postgres();
    let url = std::env::var("RF_WEB_SESSION_TEST_POSTGRES_URL").unwrap();
    let first_pool = db.connection.pool().await;
    let second_pool = db.connection.pool().await;
    let paused = Arc::<Paused>::default();
    let first = PostgresSessionBlocking::new(
        first_pool.middleware(&db.namespace, config()).await,
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap(),
        &db.namespace,
        Duration::from_secs(2),
    )
    .unwrap();
    let second = PostgresSessionBlocking::new(
        second_pool.middleware(&db.namespace, config()).await,
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap(),
        &db.namespace,
        Duration::from_millis(150),
    )
    .unwrap();
    let first = Worker::start_router(
        handlers()
            .layer(from_fn_with_state(first, PostgresSessionBlocking::layer))
            .with_state(paused.clone()),
    )
    .await;
    let second = Worker::start_router(
        handlers()
            .layer(from_fn_with_state(second, PostgresSessionBlocking::layer))
            .with_state(Arc::default()),
    )
    .await;
    let client = client();
    let browser = Snapshot::read(get(&client, &first.base, "seed", None).await).await;
    let pending = paused.start(&client, &first.base, &browser).await;
    let blocked = get(&client, &second.base, "session", Some(&browser.cookie)).await;
    assert_eq!(blocked.status(), StatusCode::CONFLICT);
    assert!(!blocked.headers().contains_key(header::SET_COOKIE));
    let independent = get(&client, &second.base, "seed", None).await;
    assert_eq!(independent.status(), StatusCode::OK);
    paused.release.notify_one();
    assert_eq!(pending.await.unwrap().status(), StatusCode::OK);
    let observed =
        Snapshot::read(get(&client, &second.base, "session", Some(&browser.cookie)).await).await;
    assert_eq!(observed.body["notification"], "a pending write");
}
