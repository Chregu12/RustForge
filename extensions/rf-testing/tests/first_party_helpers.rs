use axum::{http::StatusCode, response::IntoResponse, routing::get, Extension, Json, Router};
use rf_testing::TestClient;
use serde_json::json;

#[tokio::test]
async fn auth_session_and_validation_assertions_are_scoped_to_the_client() {
    #[derive(Clone)]
    struct Identity(&'static str);
    let app = Router::new()
        .route(
            "/login",
            get(|| async {
                (
                    StatusCode::SEE_OTHER,
                    [
                        ("location", "/account"),
                        ("set-cookie", "session=fixture; HttpOnly"),
                    ],
                )
            }),
        )
        .route(
            "/account",
            get(
                |identity: Option<Extension<Identity>>, headers: axum::http::HeaderMap| async move {
                    if let Some(Extension(identity)) = identity {
                        return identity.0.into_response();
                    }
                    if headers
                        .get("cookie")
                        .is_some_and(|cookie| cookie == "session=fixture")
                    {
                        return "session account".into_response();
                    }
                    StatusCode::UNAUTHORIZED.into_response()
                },
            ),
        )
        .route(
            "/invalid",
            get(|| async {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"errors":{"email":["Required"]}})),
                )
            }),
        );
    let guest = TestClient::new(app.clone());
    let signed_in = guest
        .get("/login")
        .send()
        .await
        .unwrap()
        .assert_redirect_to("/account");
    let session = TestClient::new(app.clone())
        .with_session_cookie(&signed_in, "session")
        .unwrap();
    session
        .get("/account")
        .send()
        .await
        .unwrap()
        .assert_body_contains("session account")
        .await;
    let typed = TestClient::new(app).acting_as(Identity("typed account"));
    typed
        .get("/account")
        .send()
        .await
        .unwrap()
        .assert_body_contains("typed account")
        .await;
    guest
        .get("/account")
        .send()
        .await
        .unwrap()
        .assert_unauthorized();
    guest
        .get("/invalid")
        .send()
        .await
        .unwrap()
        .assert_invalid(&["email"])
        .await;
}

#[cfg(feature = "orm")]
#[tokio::test]
async fn database_test_rolls_back_even_when_the_test_returns_an_error() {
    use rf_testing::database::with_rollback;
    use sea_orm::{ConnectionTrait, Database};

    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("CREATE TABLE fixture (id INTEGER)")
        .await
        .unwrap();
    for outcome in [Ok(()), Err("fixture failure")] {
        let test = with_rollback(&db, |txn| {
            Box::pin(async move {
                txn.execute_unprepared("INSERT INTO fixture VALUES (42)")
                    .await
                    .unwrap();
                rf_testing::database::query::assert_has(txn, "fixture", &[("id", 42.into())])
                    .await
                    .unwrap();
                rf_testing::database::query::assert_missing(txn, "fixture", &[("id", 72.into())])
                    .await
                    .unwrap();
                rf_testing::database::query::assert_count(txn, "fixture", 1)
                    .await
                    .unwrap();
                outcome
            })
        })
        .await
        .unwrap();
        assert_eq!(test, outcome);
        rf_testing::database::query::assert_count(&db, "fixture", 0)
            .await
            .unwrap();
        rf_testing::database::assertions::with_connection(db.clone(), async {
            rf_testing::database::assertions::assert_database_empty_raw("fixture")
                .await
                .unwrap();
        })
        .await;
    }
}

#[tokio::test]
async fn console_assertions_and_fakes_are_task_local() {
    use rf_core::process::{FakeProcessOutput, Process, ProcessFake};
    use rf_testing::console::ConsoleResult;
    use std::time::Duration;

    let timeout = Duration::from_secs(5);
    let run = |message: &'static [u8]| async move {
        let expected = Process::new("fixture-command")
            .args(["--dry-run", "path with spaces"])
            .managed_tree()
            .timeout(timeout)
            .output_limit(64 * 1024);
        let fake = ProcessFake::new().expect(
            expected,
            Ok(FakeProcessOutput {
                stdout: message.to_vec(),
                ..Default::default()
            }),
        );
        Process::with_fake(fake, async {
            tokio::task::yield_now().await;
            ConsoleResult::run(
                Process::new("fixture-command").args(["--dry-run", "path with spaces"]),
                timeout,
            )
            .await
            .unwrap()
            .assert_exit(0)
            .assert_stdout(message)
            .assert_stderr([]);
        })
        .await
        .unwrap();
    };
    tokio::join!(run(b"first"), run(b"second"));
}

#[tokio::test]
async fn async_clock_scopes_do_not_leak_between_requests() {
    use rf_testing::fakes::time::{current_time, with_test_clock, FakeClock};

    let first = chrono::DateTime::from_timestamp(1, 0).unwrap();
    let second = chrono::DateTime::from_timestamp(2, 0).unwrap();
    let run = |time| {
        with_test_clock(FakeClock::frozen_at(time), async move {
            tokio::task::yield_now().await;
            assert_eq!(current_time(), time);
        })
    };
    tokio::join!(run(first), run(second));
    assert_ne!(current_time(), first);
}

#[test]
fn native_console_child_fixture() {
    if std::env::var_os("RF_CONSOLE_CHILD_FIXTURE").is_some() {
        eprintln!("fixture stderr");
        if std::env::var_os("RF_CONSOLE_INPUT_FIXTURE").is_some() {
            use std::io::Read;
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            assert_eq!(input, "yes\nsecond answer\n");
            println!("fixture accepted input");
        }
    }
}

#[tokio::test]
async fn console_assertion_runs_a_native_executable() {
    use rf_core::process::Process;
    use rf_testing::console::ConsoleResult;
    let process = Process::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_console_child_fixture", "--nocapture"])
        .env("RF_CONSOLE_CHILD_FIXTURE", "1");
    ConsoleResult::run(process, std::time::Duration::from_secs(10))
        .await
        .unwrap()
        .assert_exit(0)
        .assert_stderr(b"fixture stderr\n");
}

#[tokio::test]
async fn native_console_accepts_scripted_standard_input() {
    use rf_core::process::Process;
    use rf_testing::console::ConsoleResult;
    let process = Process::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_console_child_fixture", "--nocapture"])
        .env("RF_CONSOLE_CHILD_FIXTURE", "1")
        .env("RF_CONSOLE_INPUT_FIXTURE", "1");
    ConsoleResult::run_with_input(
        process,
        b"yes\nsecond answer\n".to_vec(),
        std::time::Duration::from_secs(10),
    )
    .await
    .unwrap()
    .assert_success()
    .assert_stdout_contains(b"fixture accepted input");
}

#[tokio::test]
async fn request_authentication_header_overrides_are_case_insensitive() {
    use axum::http::HeaderMap;
    let app = Router::new().route(
        "/",
        get(|headers: HeaderMap| async move {
            let values: Vec<_> = headers
                .get_all("authorization")
                .iter()
                .map(|value| value.to_str().unwrap().to_owned())
                .collect();
            Json(json!(values))
        }),
    );
    TestClient::new(app)
        .with_token("first")
        .get("/")
        .header("authorization", "Bearer second")
        .send()
        .await
        .unwrap()
        .assert_json(json!(["Bearer second"]))
        .await;
}

#[cfg(feature = "orm")]
#[tokio::test]
async fn aborting_a_test_rolls_back_the_pending_transaction() {
    use rf_testing::database::{query, with_rollback};
    use sea_orm::{ConnectionTrait, Database};
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("CREATE TABLE fixture (id INTEGER)")
        .await
        .unwrap();
    let (written, ready) = tokio::sync::oneshot::channel();
    let captured = db.clone();
    let test = tokio::spawn(async move {
        with_rollback(&captured, move |transaction| {
            Box::pin(async {
                transaction
                    .execute_unprepared("INSERT INTO fixture VALUES (1)")
                    .await
                    .unwrap();
                written.send(()).unwrap();
                std::future::pending::<Result<(), ()>>().await
            })
        })
        .await
    });
    ready.await.unwrap();
    test.abort();
    assert!(test.await.unwrap_err().is_cancelled());
    query::assert_count(&db, "fixture", 0).await.unwrap();
}

#[tokio::test]
async fn independent_event_fakes_record_separate_streams() {
    let record = |name| async move {
        let events = rf_testing::EventFake::new();
        events.dispatch_simple(name, json!({"id": 7}));
        tokio::task::yield_now().await;
        events
    };
    let (left, right) = tokio::join!(record("registered"), record("verified"));
    left.assert_dispatched_times("registered", 1);
    left.assert_not_dispatched("verified");
    right.assert_dispatched_times("verified", 1);
    right.assert_not_dispatched("registered");
}

#[tokio::test]
async fn json_assertions_support_dotted_indexes_and_distinguish_null_from_absence() {
    let app = Router::new().route(
        "/team",
        get(|| async { Json(json!({"team": {"members": [{"name": "Ada", "nickname": null}]}})) }),
    );
    TestClient::new(app)
        .get("/team")
        .send()
        .await
        .unwrap()
        .assert_ok()
        .assert_json_path("team.members.0.name", json!("Ada"))
        .await
        .assert_json_path("$.team.members[0].name", json!("Ada"))
        .await
        .assert_json_structure(&["team.members.0.nickname"])
        .await
        .assert_json_path("team.members.0.nickname", json!(null))
        .await
        .assert_json_path_missing("team.members.0.email")
        .await
        .assert_json_count(Some("team.members"), 1)
        .await;
}

#[cfg(feature = "orm")]
#[tokio::test]
async fn isolated_database_setup_refresh_and_transactions_are_executable() {
    use rf_testing::{database::query, TestDatabase, TestDatabaseConfig};
    use sea_orm::ConnectionTrait;
    let fixture = TestDatabase::with_sql(
        TestDatabaseConfig {
            auto_seed: true,
            ..Default::default()
        },
        &["CREATE TABLE sample (id INTEGER PRIMARY KEY)"],
        &["INSERT INTO sample VALUES (1)"],
    )
    .await
    .unwrap();
    let original = fixture.connection().await.unwrap();
    query::assert_count(&original, "sample", 1).await.unwrap();

    let transaction = fixture.transaction().await.unwrap();
    transaction
        .connection()
        .execute_unprepared("INSERT INTO sample VALUES (2)")
        .await
        .unwrap();
    transaction.rollback().await.unwrap();
    query::assert_count(&original, "sample", 1).await.unwrap();

    let transaction = fixture.transaction().await.unwrap();
    transaction
        .connection()
        .execute_unprepared("INSERT INTO sample VALUES (3)")
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    query::assert_count(&original, "sample", 2).await.unwrap();
    fixture.refresh().await.unwrap();
    assert!(query::assert_count(&original, "sample", 2).await.is_err());
    query::assert_count(&fixture.connection().await.unwrap(), "sample", 1)
        .await
        .unwrap();
    fixture.rollback_all().await.unwrap();
    assert!(
        query::assert_count(&fixture.connection().await.unwrap(), "sample", 0)
            .await
            .is_err()
    );
    fixture.cleanup().await.unwrap();
    assert!(fixture.connection().await.is_err());
}

#[cfg(feature = "orm")]
#[tokio::test]
async fn local_file_database_helpers_preserve_schema_and_clear_related_rows() {
    use rf_testing::database::{helpers, refresh_database};
    use sea_orm::{ConnectionTrait, Database};
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let fixture =
        Fixture(std::env::temp_dir().join(format!("rf-testing-{}.sqlite", uuid::Uuid::new_v4())));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fixture.0)
        .unwrap();
    let url = format!(
        "sqlite://{}",
        fixture.0.to_string_lossy().replace('\\', "/")
    );
    let db = Database::connect(format!("{url}?mode=rw")).await.unwrap();
    for sql in [
        "CREATE TABLE parents (id INTEGER PRIMARY KEY)",
        "CREATE TABLE children (parent INTEGER REFERENCES parents(id))",
        "INSERT INTO parents VALUES (1)",
        "INSERT INTO children VALUES (1)",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    db.close().await.unwrap();
    assert!(helpers::table_exists(&url, "parents").await.unwrap());
    assert!(!helpers::table_exists(&url, "missing").await.unwrap());
    assert_eq!(helpers::get_row_count(&url, "parents").await.unwrap(), 1);
    refresh_database(&url).await.unwrap();
    assert!(helpers::table_exists(&url, "children").await.unwrap());
    assert_eq!(helpers::get_row_count(&url, "children").await.unwrap(), 0);
    assert_eq!(helpers::get_row_count(&url, "parents").await.unwrap(), 0);
    assert!(
        helpers::get_row_count("postgres://example.invalid/test", "parents")
            .await
            .is_err()
    );
}

#[test]
fn s3_fixture_uses_literal_loopback_for_plaintext_transport() {
    use rf_testing::docker::{DockerCompose, Service};
    assert_eq!(
        DockerCompose::new().service_url(Service::MinIO).as_deref(),
        Some("http://127.0.0.1:9000")
    );
}

#[tokio::test]
async fn time_travel_expires_only_the_selected_authenticated_test_request() {
    use rf_testing::fakes::time::{current_time, with_test_clock, FakeClock};
    #[derive(Clone)]
    struct Identity {
        valid_until: chrono::DateTime<chrono::Utc>,
    }

    let start = chrono::DateTime::from_timestamp(100, 0).unwrap();
    let identity = Identity {
        valid_until: start + chrono::Duration::seconds(5),
    };
    let app = Router::new().route(
        "/",
        get(|identity: Option<Extension<Identity>>| async move {
            match identity {
                Some(Extension(identity)) if current_time() < identity.valid_until => {
                    StatusCode::OK
                }
                _ => StatusCode::UNAUTHORIZED,
            }
        }),
    );
    let client = TestClient::new(app).acting_as(identity);
    let traveled = FakeClock::frozen_at(start);
    with_test_clock(traveled.clone(), async {
        client.get("/").send().await.unwrap().assert_ok();
        traveled.add_seconds(5);
        client.get("/").send().await.unwrap().assert_unauthorized();
        with_test_clock(FakeClock::frozen_at(start), async {
            client.get("/").send().await.unwrap().assert_ok();
        })
        .await;
        client.get("/").send().await.unwrap().assert_unauthorized();
    })
    .await;
    let guest = client.without_identity::<Identity>();
    with_test_clock(FakeClock::frozen_at(start), async {
        guest.get("/").send().await.unwrap().assert_unauthorized();
    })
    .await;
}
