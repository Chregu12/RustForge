use super::*;
use crate::email_verification::EmailVerificationManager;
use crate::models::{EmailVerification, PasswordReset, Session, User};
use crate::password::PasswordResetManager;
use crate::SessionManager;
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use uuid::Uuid;

fn new_user(email: &str) -> User {
    User::new("Test".into(), email.into(), "password-hash".into())
}

async fn index_contract(repo: &dyn UserRepository) {
    let a = repo.create(new_user("a@example.test")).await.unwrap();
    let mut b = repo.create(new_user("b@example.test")).await.unwrap();
    let mut conflict = a.clone();
    conflict.email = "unused@example.test".into();
    assert!(matches!(
        repo.create(conflict).await,
        Err(RepositoryError::AlreadyExists)
    ));
    b.email.clone_from(&a.email);
    assert!(matches!(
        repo.update(b.clone()).await,
        Err(RepositoryError::AlreadyExists)
    ));
    assert_eq!(
        repo.find_by_email(&a.email).await.unwrap().unwrap().id,
        a.id
    );
    assert_eq!(
        repo.find_by_email("b@example.test")
            .await
            .unwrap()
            .unwrap()
            .id,
        b.id
    );
    b.email = "new@example.test".into();
    repo.update(b.clone()).await.unwrap();
    assert!(repo
        .find_by_email("b@example.test")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        repo.find_by_email(&b.email).await.unwrap().unwrap().id,
        b.id
    );
    assert_eq!(repo.list(1, 0).await.unwrap().len(), 1);
    assert_eq!(repo.list(100, 1).await.unwrap().len(), 1);
    assert!(repo.list(-1, 1).await.is_err());
    assert!(repo.list(2, -1).await.is_err());
    assert!(repo.list(1, i64::MAX).await.unwrap().is_empty());
    assert!(repo.list(0, 0).await.unwrap().is_empty());
    repo.delete(b.id).await.unwrap();
    assert!(repo.find_by_email(&b.email).await.unwrap().is_none());
    assert_eq!(repo.count().await.unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn user_index_is_consistent_across_conflicts_and_parallel_creates() {
    let repo = Arc::new(InMemoryUserRepository::new());
    index_contract(repo.as_ref()).await;
    let mut tasks = tokio::task::JoinSet::new();
    let start = Arc::new(tokio::sync::Barrier::new(12));
    for _ in 0..12 {
        let repo = repo.clone();
        let start = start.clone();
        tasks.spawn(async move {
            start.wait().await;
            repo.create(new_user("race@example.test")).await
        });
    }
    let mut winners = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            Ok(user) => winners.push(user.id),
            Err(RepositoryError::AlreadyExists) => {}
            Err(error) => panic!("unexpected error {error}"),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(repo.count().await.unwrap(), 2);
    assert_eq!(
        repo.find_by_email("race@example.test")
            .await
            .unwrap()
            .unwrap()
            .id,
        winners[0]
    );
}

#[test]
fn memory_tokens_expire_without_a_cleanup_job_and_redeem_only_once() {
    let user = Uuid::new_v4();
    let sessions = SessionManager::new();
    let resets = PasswordResetManager::new();
    let verifications = EmailVerificationManager::new();
    for (token, ttl) in [
        ("expired", 0),
        ("overflow", i64::MAX),
        ("", 60),
        ("   ", 60),
    ] {
        sessions.store(Session::new(user, token.into(), ttl));
        resets.store(PasswordReset::new(
            "a@example.test".into(),
            token.into(),
            ttl,
        ));
        verifications.store(EmailVerification::new(user, token.into(), ttl));
        assert!(sessions.find(token).is_none());
        assert!(resets.find(token).is_none());
        assert!(resets.consume(token).is_none());
        assert!(verifications.find(token).is_none());
        assert!(verifications.consume(token).is_none());
    }
    resets.store(PasswordReset::new(
        "a@example.test".into(),
        "reset".into(),
        60,
    ));
    verifications.store(EmailVerification::new(user, "verify".into(), 60));
    assert!(resets.consume("reset").is_some());
    assert!(resets.consume("reset").is_none());
    assert!(verifications.consume("verify").is_some());
    assert!(verifications.consume("verify").is_none());
}

#[tokio::test]
#[ignore = "requires a loopback PostgreSQL fixture via RF_BROWSER_AUTH_TEST_PG_URL"]
async fn postgres_repositories_enforce_indexes_expiry_and_single_use() {
    let url = std::env::var("RF_BROWSER_AUTH_TEST_PG_URL").unwrap();
    let server = url.split_once("://").unwrap().1.split('/').next().unwrap();
    assert!(server.rsplit('@').next().unwrap().starts_with("127.0.0.1:"));
    // A single connection owns all temporary tables. Restrict name resolution
    // to the temporary schema even if the connection is replaced.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SET search_path TO pg_temp")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TEMP TABLE users (
        id UUID PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE NOT NULL, password_hash TEXT,
        email_verified_at TIMESTAMPTZ, two_factor_secret TEXT, two_factor_recovery_codes TEXT,
        remember_token TEXT, created_at TIMESTAMPTZ, updated_at TIMESTAMPTZ);
        CREATE TEMP TABLE sessions (
        id UUID PRIMARY KEY, user_id UUID, token VARCHAR(64) UNIQUE, ip_address TEXT, user_agent TEXT,
        last_activity TIMESTAMPTZ, expires_at TIMESTAMPTZ, created_at TIMESTAMPTZ);
        CREATE TEMP TABLE password_resets (
        id UUID PRIMARY KEY, email TEXT, token VARCHAR(64) UNIQUE, expires_at TIMESTAMPTZ, created_at TIMESTAMPTZ);
        CREATE TEMP TABLE email_verifications (
        id UUID PRIMARY KEY, user_id UUID, token VARCHAR(64) UNIQUE, expires_at TIMESTAMPTZ, created_at TIMESTAMPTZ)")
        .execute(&pool).await.unwrap();
    let users = PostgresUserRepository::new(pool.clone());
    index_contract(&users).await;
    let user = users
        .find_by_email("a@example.test")
        .await
        .unwrap()
        .unwrap();
    let sessions = PostgresSessionRepository::new(pool.clone());
    let resets = PostgresPasswordResetRepository::new(pool.clone());
    let verifications = PostgresEmailVerificationRepository::new(pool.clone());
    let mut old = Session::new(user.id, "old".into(), -60);
    sessions.create_session(old.clone()).await.unwrap();
    assert!(sessions.find_session_by_id(old.id).await.unwrap().is_none());
    assert!(sessions
        .find_session_by_token("old")
        .await
        .unwrap()
        .is_none());
    old.expires_at = time::OffsetDateTime::now_utc() + time::Duration::minutes(5);
    assert!(matches!(
        sessions.update_session(old).await,
        Err(RepositoryError::NotFound)
    ));
    let active = Session::new(user.id, "current".into(), 3600);
    sessions.create_session(active.clone()).await.unwrap();
    assert!(sessions
        .find_session_by_id(active.id)
        .await
        .unwrap()
        .unwrap()
        .token
        .is_empty());
    assert_eq!(
        sessions.find_sessions_by_user(user.id).await.unwrap().len(),
        1
    );
    assert_eq!(
        sessions
            .find_session_by_token("current")
            .await
            .unwrap()
            .unwrap()
            .id,
        active.id
    );
    assert!(sessions.find_session_by_token("").await.is_err());
    for (token, ttl) in [("old", -60), ("new", 3600)] {
        resets
            .create_reset(PasswordReset::new(user.email.clone(), token.into(), ttl))
            .await
            .unwrap();
        verifications
            .create_verification(EmailVerification::new(user.id, token.into(), ttl))
            .await
            .unwrap();
    }
    let stored:Vec<String>=sqlx::query_scalar("SELECT token FROM sessions UNION ALL SELECT token FROM password_resets UNION ALL SELECT token FROM email_verifications")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(stored.len(), 6);
    for digest in stored {
        assert_eq!(digest.len(), 64);
        assert!(sessions
            .find_session_by_token(&digest)
            .await
            .unwrap()
            .is_none());
        assert!(resets.find_reset_by_token(&digest).await.unwrap().is_none());
        assert!(verifications
            .find_verification_by_token(&digest)
            .await
            .unwrap()
            .is_none());
    }
    assert!(resets.consume_reset("old").await.unwrap().is_none());
    assert!(verifications
        .consume_verification("old")
        .await
        .unwrap()
        .is_none());
    assert!(resets
        .find_reset_by_email(&user.email)
        .await
        .unwrap()
        .unwrap()
        .token
        .is_empty());
    assert!(verifications
        .find_verification_by_user(user.id)
        .await
        .unwrap()
        .unwrap()
        .token
        .is_empty());
    let (a, b) = tokio::join!(resets.consume_reset("new"), resets.consume_reset("new"));
    assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
    let (a, b) = tokio::join!(
        verifications.consume_verification("new"),
        verifications.consume_verification("new")
    );
    assert_ne!(a.unwrap().is_some(), b.unwrap().is_some());
    assert_eq!(sessions.delete_expired_sessions().await.unwrap(), 1);
    assert_eq!(resets.delete_expired_resets().await.unwrap(), 1);
    assert_eq!(
        verifications.delete_expired_verifications().await.unwrap(),
        1
    );
    pool.close().await;
}
