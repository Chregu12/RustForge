use redis::{aio::MultiplexedConnection, AsyncCommands, ConnectionAddr};
use rf_jobs::{FailedJob, JobPayload, QueueError, QueueManager};
use serde_json::json;
use uuid::Uuid;

const FAILED: &str = "queue:failed";
static FAILED_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn disposable_url(variable: &str) -> String {
    let url = std::env::var(variable).expect("set the isolated Redis test URL");
    let client = redis::Client::open(url.as_str()).unwrap();
    assert!(matches!(
        &client.get_connection_info().addr,
        ConnectionAddr::Tcp(host, _) if host == "127.0.0.1"
    ));
    url
}

async fn raw(url: &str) -> MultiplexedConnection {
    redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

fn failed(queue: &str) -> FailedJob {
    let stamp = jiff::Timestamp::now();
    FailedJob::new(
        JobPayload {
            id: Uuid::new_v4(),
            queue: queue.into(),
            job_type: "rf_jobs::tests::RealRedisRetry".into(),
            data: json!({"invoice": 9_007_199_254_740_993_u64, "name": "Élodie"}),
            attempt: 4,
            max_attempts: 4,
            dispatched_at: stamp - jiff::SignedDuration::from_mins(2),
            available_at: stamp - jiff::SignedDuration::from_mins(1),
            backoff_seconds: 60,
        },
        "isolated fixture failure".into(),
    )
}

async fn store(conn: &mut MultiplexedConnection, entry: &FailedJob) -> String {
    // Persist a legitimate format with a different key order and whitespace.
    let bytes = format!(
        "\n  {{ \"failed_at\": {}, \"error\": {}, \"payload\": {} }}  \n",
        serde_json::to_string(&entry.failed_at).unwrap(),
        serde_json::to_string(&entry.error).unwrap(),
        serde_json::to_string_pretty(&entry.payload).unwrap(),
    );
    conn.rpush::<_, _, ()>(FAILED, &bytes).await.unwrap();
    bytes
}

async fn contains(conn: &mut MultiplexedConnection, stored: &str) -> bool {
    let entries: Vec<String> = conn.lrange(FAILED, 0, -1).await.unwrap();
    entries.iter().any(|raw| raw == stored)
}

fn one_won(first: Result<(), QueueError>, second: Result<(), QueueError>, id: Uuid) -> bool {
    match (first, second) {
        (Ok(()), Err(QueueError::JobNotFound(missing))) if missing == id => true,
        (Err(QueueError::JobNotFound(missing)), Ok(())) if missing == id => false,
        other => panic!("expected one success and one missing entry for {id}: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn failed_job_retry_and_forget_are_atomic_required() {
    let _guard = FAILED_FIXTURE.lock().await;
    let primary_url = disposable_url("RF_JOBS_TEST_REDIS_URL");
    let secondary_url = disposable_url("RF_JOBS_TEST_SECONDARY_REDIS_URL");
    assert_ne!(primary_url, secondary_url);
    let primary = QueueManager::new(&primary_url).await.unwrap();
    primary
        .register_connection("failed-test-tenant", &secondary_url)
        .unwrap();
    let selected = primary.for_connection("failed-test-tenant").unwrap();
    let another_admin = QueueManager::new(&secondary_url).await.unwrap();
    let mut redis = raw(&secondary_url).await;
    let queue = format!("retry-race-{}:high", Uuid::new_v4());

    let sentinel = failed(&queue).payload;
    selected.push_raw(&queue, sentinel.clone()).await.unwrap();
    let entry = failed(&queue);
    let id = entry.payload.id;
    let stored = store(&mut redis, &entry).await;
    let (first, second) = tokio::join!(selected.retry_failed(id), another_admin.retry_failed(id));
    one_won(first, second, id);
    assert!(!contains(&mut redis, &stored).await);
    assert_eq!(primary.size(&queue).await.unwrap(), 0);
    assert_eq!(selected.size(&queue).await.unwrap(), 2);
    assert_eq!(
        selected.pop_nowait(&queue).await.unwrap().unwrap().id,
        sentinel.id
    );
    let retried = selected.pop_nowait(&queue).await.unwrap().unwrap();
    let mut expected = entry.payload;
    expected.attempt = 0;
    assert_eq!(
        serde_json::to_value(retried).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert!(selected.pop_nowait(&queue).await.unwrap().is_none());

    let entry = failed(&queue);
    let id = entry.payload.id;
    let stored = store(&mut redis, &entry).await;
    let (retry, forget) = tokio::join!(selected.retry_failed(id), another_admin.forget_failed(id));
    let retried = one_won(retry, forget, id);
    assert!(!contains(&mut redis, &stored).await);
    assert_eq!(
        selected.pop_nowait(&queue).await.unwrap().map(|job| job.id),
        retried.then_some(id)
    );
    assert!(
        matches!(selected.forget_failed(id).await, Err(QueueError::JobNotFound(missing)) if missing == id)
    );

    let entry = failed(&queue);
    let id = entry.payload.id;
    let stored = store(&mut redis, &entry).await;
    let ready_key = format!("queue:{queue}");
    redis
        .set::<_, _, ()>(&ready_key, "not a list")
        .await
        .unwrap();
    let err = selected.retry_failed(id).await.unwrap_err();
    assert!(err.to_string().contains("WRONGTYPE"));
    assert!(contains(&mut redis, &stored).await);
    assert_eq!(
        redis.get::<_, String>(&ready_key).await.unwrap(),
        "not a list"
    );
    redis.del::<_, ()>(&ready_key).await.unwrap();
    selected.retry_failed(id).await.unwrap();
    assert_eq!(selected.pop_nowait(&queue).await.unwrap().unwrap().id, id);

    for reserved in ["failed", "delayed"] {
        let entry = failed(reserved);
        let id = entry.payload.id;
        let stored = store(&mut redis, &entry).await;
        assert!(matches!(
            selected.retry_failed(id).await,
            Err(QueueError::InvalidConfig(_))
        ));
        assert!(contains(&mut redis, &stored).await);
        selected.forget_failed(id).await.unwrap();
        assert!(!contains(&mut redis, &stored).await);
    }

    let mut ambiguous = failed(&queue);
    let id = ambiguous.payload.id;
    let first = store(&mut redis, &ambiguous).await;
    ambiguous.error = "a different dead-letter message for the same UUID".into();
    let second = store(&mut redis, &ambiguous).await;
    assert!(matches!(
        selected.retry_failed(id).await,
        Err(QueueError::InvalidConfig(_))
    ));
    assert!(matches!(
        selected.forget_failed(id).await,
        Err(QueueError::InvalidConfig(_))
    ));
    assert!(contains(&mut redis, &first).await && contains(&mut redis, &second).await);
    assert!(selected.pop_nowait(&queue).await.unwrap().is_none());
    assert_eq!(redis.lrem::<_, _, u64>(FAILED, 1, &first).await.unwrap(), 1);
    assert_eq!(
        redis.lrem::<_, _, u64>(FAILED, 1, &second).await.unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis 7+ via RF_JOBS_TEST_REDIS_URL with temporary ACL-user administration"]
async fn failed_job_retry_checks_acl_before_enqueue_required() {
    let _guard = FAILED_FIXTURE.lock().await;
    let url = disposable_url("RF_JOBS_TEST_REDIS_URL");
    let client = redis::Client::open(url.as_str()).unwrap();
    let info = client.get_connection_info();
    let ConnectionAddr::Tcp(host, port) = &info.addr else {
        unreachable!("fixture requires plain loopback TCP");
    };
    let mut admin = raw(&url).await;
    let queue = format!("retry-acl-{}", Uuid::new_v4());
    let entry = failed(&queue);
    let stored = store(&mut admin, &entry).await;
    let user = format!("rf_jobs_retry_{}", Uuid::new_v4().simple());
    let password = Uuid::new_v4().simple().to_string();
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("on")
        .arg("+@all")
        .arg("-lrem")
        .arg("~*")
        .arg(format!(">{password}"))
        .query_async::<()>(&mut admin)
        .await
        .unwrap();
    let restricted_url = format!("redis://{user}:{password}@{host}:{port}/{}", info.redis.db);
    let restricted = QueueManager::new(&restricted_url).await.unwrap();
    let result = restricted.retry_failed(entry.payload.id).await;

    redis::cmd("ACL")
        .arg("DELUSER")
        .arg(&user)
        .query_async::<u64>(&mut admin)
        .await
        .unwrap();
    assert!(
        matches!(result, Err(QueueError::ConnectionError(error)) if error.to_string().contains("NOPERM"))
    );
    assert!(contains(&mut admin, &stored).await);
    assert_eq!(
        admin
            .llen::<_, u64>(format!("queue:{queue}"))
            .await
            .unwrap(),
        0
    );
    QueueManager::new(&url)
        .await
        .unwrap()
        .forget_failed(entry.payload.id)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn ready_page_is_fifo_non_destructive_and_connection_scoped_required() {
    let primary_url = disposable_url("RF_JOBS_TEST_REDIS_URL");
    let secondary_url = disposable_url("RF_JOBS_TEST_SECONDARY_REDIS_URL");
    assert_ne!(primary_url, secondary_url);
    let primary = QueueManager::new(&primary_url).await.unwrap();
    primary
        .register_connection("ready-page-tenant", &secondary_url)
        .unwrap();
    let selected = primary.for_connection("ready-page-tenant").unwrap();
    let queue = format!("ready-page-{}:high", Uuid::new_v4());
    let primary_job = failed(&queue).payload;
    primary.push_raw(&queue, primary_job.clone()).await.unwrap();

    let mut redis = raw(&secondary_url).await;
    let key = format!("queue:{queue}");
    let jobs: Vec<JobPayload> = (0..103).map(|_| failed(&queue).payload).collect();
    let serialized: Vec<String> = jobs
        .iter()
        .map(|job| serde_json::to_string(job).unwrap())
        .collect();
    redis.rpush::<_, _, ()>(&key, &serialized).await.unwrap();

    let (total, first) = selected.ready_page(&queue, 0, 100).await.unwrap();
    assert_eq!(total, 103);
    assert_eq!(
        first.iter().map(|job| job.id).collect::<Vec<_>>(),
        jobs[..100].iter().map(|job| job.id).collect::<Vec<_>>()
    );
    assert_eq!(first[0].data, jobs[0].data);
    let (total, tail) = selected.ready_page(&queue, 100, 100).await.unwrap();
    assert_eq!(total, 103);
    assert_eq!(
        tail.iter().map(|job| job.id).collect::<Vec<_>>(),
        jobs[100..].iter().map(|job| job.id).collect::<Vec<_>>()
    );
    let (total, empty) = selected.ready_page(&queue, 150, 1).await.unwrap();
    assert_eq!(total, 103);
    assert!(empty.is_empty());

    let (total, primary_page) = primary.ready_page(&queue, 0, 100).await.unwrap();
    assert_eq!(total, 1);
    assert_eq!(primary_page[0].id, primary_job.id);
    let unchanged: Vec<String> = redis.lrange(&key, 0, -1).await.unwrap();
    assert_eq!(unchanged, serialized);
    assert_eq!(
        selected.pop_nowait(&queue).await.unwrap().unwrap().id,
        jobs[0].id
    );

    // A writer alternates total length while the reader asks for every job.
    // Each page's count must match its own list without sampling another state.
    let changing_queue = format!("ready-page-race-{}", Uuid::new_v4());
    let changing_key = format!("queue:{changing_queue}");
    let ((), ()) = tokio::join!(
        async {
            for index in 0..128 {
                redis::pipe()
                    .atomic()
                    .del(&changing_key)
                    .ignore()
                    .rpush(&changing_key, &serialized[..(index % 2 + 1)])
                    .ignore()
                    .query_async::<()>(&mut redis)
                    .await
                    .unwrap();
            }
        },
        async {
            for _ in 0..128 {
                let (total, page) = selected.ready_page(&changing_queue, 0, 100).await.unwrap();
                assert_eq!(total, page.len() as u64);
            }
        }
    );
    selected.clear(&changing_queue).await.unwrap();
    selected.clear(&queue).await.unwrap();
    primary.clear(&queue).await.unwrap();
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn failed_page_preserves_append_order_and_connection_scope_required() {
    let _guard = FAILED_FIXTURE.lock().await;
    let primary_url = disposable_url("RF_JOBS_TEST_REDIS_URL");
    let secondary_url = disposable_url("RF_JOBS_TEST_SECONDARY_REDIS_URL");
    assert_ne!(primary_url, secondary_url);
    let primary = QueueManager::new(&primary_url).await.unwrap();
    primary
        .register_connection("failed-page-tenant", &secondary_url)
        .unwrap();
    let selected = primary.for_connection("failed-page-tenant").unwrap();
    let mut raw_primary = raw(&primary_url).await;
    let mut raw_secondary = raw(&secondary_url).await;
    let primary_count: usize = raw_primary.llen(FAILED).await.unwrap();
    let secondary_before: Vec<String> = raw_secondary.lrange(FAILED, 0, -1).await.unwrap();
    let secondary_count = secondary_before.len();
    let (total, page) = selected.failed_page(secondary_count, 1).await.unwrap();
    assert_eq!(total, secondary_count as u64);
    assert!(page.is_empty());

    let queue = format!("failed-page-{}", Uuid::new_v4());
    let primary_job = failed(&queue);
    let primary_record = store(&mut raw_primary, &primary_job).await;
    let first = failed(&queue);
    let mut second = failed(&queue);
    second.failed_at = first.failed_at - jiff::SignedDuration::from_mins(30);
    let encoded_first = store(&mut raw_secondary, &first).await;
    let encoded_second = store(&mut raw_secondary, &second).await;

    for (offset, expected) in [(0, first.payload.id), (1, second.payload.id)] {
        let (total, jobs) = selected
            .failed_page(secondary_count + offset, 1)
            .await
            .unwrap();
        assert_eq!(total, secondary_count as u64 + 2);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].payload.id, expected);
        assert_eq!(jobs[0].payload.data, first.payload.data);
    }
    let (total, jobs) = primary.failed_page(primary_count, 100).await.unwrap();
    assert_eq!(total, primary_count as u64 + 1);
    assert_eq!(jobs[0].payload.id, primary_job.payload.id);
    let (total, empty) = selected
        .failed_page(secondary_count + 2, 100)
        .await
        .unwrap();
    assert_eq!(total, secondary_count as u64 + 2);
    assert!(empty.is_empty());

    let unchanged: Vec<String> = raw_secondary.lrange(FAILED, 0, -1).await.unwrap();
    assert_eq!(&unchanged[..secondary_count], secondary_before);
    assert_eq!(unchanged.len(), secondary_count + 2);
    assert_eq!(unchanged.get(secondary_count), Some(&encoded_first));
    assert_eq!(unchanged.get(secondary_count + 1), Some(&encoded_second));
    for entry in [encoded_first, encoded_second] {
        raw_secondary
            .lrem::<_, _, usize>(FAILED, 1, entry)
            .await
            .unwrap();
    }
    raw_primary
        .lrem::<_, _, usize>(FAILED, 1, primary_record)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis via RF_JOBS_TEST_REDIS_URL"]
async fn job_pages_validate_inputs_and_redact_malformed_records_required() {
    let _guard = FAILED_FIXTURE.lock().await;
    let url = disposable_url("RF_JOBS_TEST_REDIS_URL");
    let manager = QueueManager::new(&url).await.unwrap();
    let mut redis = raw(&url).await;
    let queue = format!("malformed-page-{}", Uuid::new_v4());
    let key = format!("queue:{queue}");
    let (total, empty) = manager.ready_page(&queue, 0, 100).await.unwrap();
    assert_eq!(total, 0);
    assert!(empty.is_empty());

    for invalid in [
        "",
        "   ",
        "delayed",
        "failed",
        "secret-name\n",
        "tab\tqueue",
    ] {
        let error = manager.ready_page(invalid, 0, 1).await.unwrap_err();
        assert!(matches!(error, QueueError::InvalidConfig(_)));
        assert!(!format!("{error:?}").contains("secret-name"));
    }
    for (offset, limit) in [(0, 0), (0, 101), (usize::MAX, 100)] {
        assert!(matches!(
            manager.ready_page(&queue, offset, limit).await,
            Err(QueueError::InvalidConfig(_))
        ));
        assert!(matches!(
            manager.failed_page(offset, limit).await,
            Err(QueueError::InvalidConfig(_))
        ));
    }
    if let Ok(max) = usize::try_from(i64::MAX) {
        let (total, empty) = manager.ready_page(&queue, max, 1).await.unwrap();
        assert_eq!(total, 0);
        assert!(empty.is_empty());
        assert!(matches!(
            manager.failed_page(max, 2).await,
            Err(QueueError::InvalidConfig(_))
        ));
    }

    let valid = failed(&queue).payload;
    manager.push_raw(&queue, valid.clone()).await.unwrap();
    let secret = "private-test-payload-sentinel";
    let malformed = json!({"id": secret, "payload": secret, "fixture": Uuid::new_v4()}).to_string();
    let failed_offset: usize = redis.llen(FAILED).await.unwrap();
    redis.rpush::<_, _, ()>(&key, &malformed).await.unwrap();
    redis.rpush::<_, _, ()>(FAILED, &malformed).await.unwrap();
    let valid_only = manager.ready_page(&queue, 0, 1).await.unwrap();
    assert_eq!(valid_only.0, 2);
    assert_eq!(valid_only.1[0].id, valid.id);
    for error in [
        manager.ready_page(&queue, 0, 2).await.unwrap_err(),
        manager.failed_page(failed_offset, 1).await.unwrap_err(),
    ] {
        assert!(matches!(error, QueueError::SerializationError(_)));
        assert!(!error.to_string().contains(secret));
        assert!(!format!("{error:?}").contains(secret));
    }
    let raw: Vec<String> = redis.lrange(&key, 0, -1).await.unwrap();
    assert_eq!(raw.len(), 2);
    assert_eq!(raw[1], malformed);
    assert!(contains(&mut redis, &malformed).await);
    redis
        .lrem::<_, _, usize>(FAILED, 1, malformed)
        .await
        .unwrap();

    redis.set::<_, _, ()>(&key, secret).await.unwrap();
    let error = manager.ready_page(&queue, 0, 1).await.unwrap_err();
    assert!(matches!(error, QueueError::ConnectionError(_)));
    assert!(!error.to_string().contains(secret));
    assert!(!format!("{error:?}").contains(secret));
    assert_eq!(redis.get::<_, String>(&key).await.unwrap(), secret);
    redis.del::<_, ()>(&key).await.unwrap();
}
