#![allow(dead_code)] // fields/methods retained for planned functionality, not read internally yet
//! Database-backed authentication providers
//!
//! This module provides SeaORM-based implementations for user authentication
//! and session management, replacing the in-memory versions with persistent storage.

use async_trait::async_trait;
use bcrypt::{hash, verify, DEFAULT_COST};
use jiff::{SignedDuration, Timestamp};
use sea_orm::{DatabaseConnection, QueryResult};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use time::{OffsetDateTime, PrimitiveDateTime, UtcOffset};

use super::guard::{AuthError, Authenticatable, Credentials, Provider};
use super::session::{Session, SessionStore};
use super::user::PasswordHash;

/// Database User entity (mirrors the users table)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbUser {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub password_hash: String,
    pub is_active: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub email_verified_at: Option<OffsetDateTime>,
    pub remember_token: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// Read native timestamp columns and legacy text values. Timestamps written
/// without an offset by earlier RF versions represent UTC.
fn optional_timestamp(
    row: &QueryResult,
    column: &str,
) -> Result<Option<OffsetDateTime>, AuthError> {
    let utc = |value: OffsetDateTime| {
        value
            .checked_to_offset(UtcOffset::UTC)
            .filter(|dt| (0..=9999).contains(&dt.year()))
            .ok_or_else(|| {
                AuthError::Internal(format!("Timestamp out of RFC3339 range in {column}"))
            })
    };
    if let Ok(value) = row.try_get::<Option<OffsetDateTime>>("", column) {
        return value.map(utc).transpose();
    }
    if let Ok(value) = row.try_get::<Option<PrimitiveDateTime>>("", column) {
        return value
            .map(PrimitiveDateTime::assume_utc)
            .map(utc)
            .transpose();
    }
    let text: Option<String> = row
        .try_get("", column)
        .map_err(|e| AuthError::Internal(format!("Cannot read {column}: {e}")))?;
    text.map(|value| {
        OffsetDateTime::parse(&value, &time::format_description::well_known::Rfc3339)
            .or_else(|_| {
                PrimitiveDateTime::parse(
                    &value,
                    time::macros::format_description!(
                        "[year]-[month]-[day] [hour]:[minute]:[second][optional [.[subsecond]]]"
                    ),
                )
                .map(PrimitiveDateTime::assume_utc)
            })
            .map_err(|_| AuthError::Internal(format!("Invalid timestamp in {column}")))
            .and_then(utc)
    })
    .transpose()
}

pub(super) fn get_timestamp(row: &QueryResult, column: &str) -> Result<OffsetDateTime, AuthError> {
    optional_timestamp(row, column)?
        .ok_or_else(|| AuthError::Internal(format!("Missing timestamp in {column}")))
}

impl DbUser {
    /// Check if email is verified
    pub fn is_email_verified(&self) -> bool {
        self.email_verified_at.is_some()
    }

    /// Verify password
    pub fn verify_password(&self, password: &str) -> bool {
        verify(password, &self.password_hash).unwrap_or(false)
    }

    /// Hash a password using bcrypt
    pub fn hash_password(password: &str) -> Result<String, AuthError> {
        hash(password, DEFAULT_COST)
            .map_err(|e| AuthError::Internal(format!("Failed to hash password: {}", e)))
    }
}

impl Authenticatable for DbUser {
    fn get_auth_id(&self) -> i64 {
        self.id
    }

    fn get_password_hash(&self) -> PasswordHash {
        PasswordHash::raw(&self.password_hash)
    }

    fn is_active(&self) -> bool {
        self.is_active && self.is_email_verified()
    }
}

/// Database-backed user provider using SeaORM
pub struct DatabaseUserProvider {
    db: Arc<DatabaseConnection>,
}

impl DatabaseUserProvider {
    /// Create a new database user provider
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Create a new user using raw SQL INSERT
    pub async fn create_user(
        &self,
        email: String,
        name: String,
        password: String,
    ) -> Result<DbUser, AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};

        let password_hash = DbUser::hash_password(&password)?;
        let now = OffsetDateTime::now_utc();

        let backend = self.db.get_database_backend();
        let (p1, p2, p3, p4, p5) = match backend {
            DbBackend::Postgres => ("$1", "$2", "$3", "$4", "$5"),
            _ => ("?", "?", "?", "?", "?"),
        };

        let sql = format!(
            "INSERT INTO users (email, name, password_hash, is_active, created_at, updated_at) \
             VALUES ({p1}, {p2}, {p3}, true, {p4}, {p5})"
        );

        self.db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [
                    sea_orm::Value::String(Some(email.clone())),
                    sea_orm::Value::String(Some(name)),
                    sea_orm::Value::String(Some(password_hash)),
                    sea_orm::Value::TimeDateTimeWithTimeZone(Some(now)),
                    sea_orm::Value::TimeDateTimeWithTimeZone(Some(now)),
                ],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Failed to create user: {}", e)))?;

        self.find_by_email(&email)
            .await?
            .ok_or_else(|| AuthError::Internal("User not found after creation".to_string()))
    }

    /// Find user by email using raw SQL SELECT
    pub async fn find_by_email(&self, email: &str) -> Result<Option<DbUser>, AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};

        let backend = self.db.get_database_backend();
        let placeholder = match backend {
            DbBackend::Postgres => "$1",
            _ => "?",
        };

        let sql = format!(
            "SELECT id, email, name, password_hash, is_active, email_verified_at, \
             remember_token, created_at, updated_at \
             FROM users WHERE email = {placeholder} LIMIT 1"
        );

        let result = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [sea_orm::Value::String(Some(email.to_string()))],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Database error: {}", e)))?;

        match result {
            None => Ok(None),
            Some(row) => {
                let id: i64 = row
                    .try_get("", "id")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                let email: String = row
                    .try_get("", "email")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                let name: String = row
                    .try_get("", "name")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                let password_hash: String = row
                    .try_get("", "password_hash")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                let is_active: bool = row
                    .try_get("", "is_active")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                let email_verified_at = optional_timestamp(&row, "email_verified_at")?;
                let remember_token: Option<String> =
                    row.try_get("", "remember_token").unwrap_or(None);
                let created_at = get_timestamp(&row, "created_at")?;
                let updated_at = get_timestamp(&row, "updated_at")?;

                Ok(Some(DbUser {
                    id,
                    email,
                    name,
                    password_hash,
                    is_active,
                    email_verified_at,
                    remember_token,
                    created_at,
                    updated_at,
                }))
            }
        }
    }

    /// Update user
    pub async fn update_user(&self, _user: &DbUser) -> Result<(), AuthError> {
        // Implementation using SeaORM
        Ok(())
    }

    /// Delete user
    pub async fn delete_user(&self, _user_id: i64) -> Result<(), AuthError> {
        // Implementation using SeaORM
        Ok(())
    }
}

#[async_trait]
impl Provider for DatabaseUserProvider {
    type User = DbUser;

    async fn retrieve_by_id(&self, id: i64) -> Result<Option<Self::User>, AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};

        let backend = self.db.get_database_backend();
        let placeholder = match backend {
            DbBackend::Postgres => "$1",
            _ => "?",
        };

        let sql = format!(
            "SELECT id, email, name, password_hash, is_active, email_verified_at, \
             remember_token, created_at, updated_at \
             FROM users WHERE id = {placeholder} LIMIT 1"
        );

        let result = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [sea_orm::Value::BigInt(Some(id))],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Database error: {}", e)))?;

        match result {
            None => Ok(None),
            Some(row) => {
                let email: String = row
                    .try_get("", "email")
                    .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
                self.find_by_email(&email).await
            }
        }
    }

    async fn retrieve_by_credentials(
        &self,
        credentials: &Credentials,
    ) -> Result<Option<Self::User>, AuthError> {
        self.find_by_email(&credentials.email).await
    }

    async fn validate_credentials(&self, user: &Self::User, password: &str) -> bool {
        user.verify_password(password)
    }
}

/// Database-backed session store using SeaORM
pub struct DatabaseSessionStore {
    db: Arc<DatabaseConnection>,
    ttl: SignedDuration,
}

impl DatabaseSessionStore {
    /// Create a new database session store
    pub fn new(db: Arc<DatabaseConnection>, ttl: SignedDuration) -> Self {
        Self { db, ttl }
    }

    /// Ensure the `sessions` table exists (create-on-demand).
    ///
    /// This keeps the store usable without a separate migration system. The
    /// schema uses portable column types (TEXT/INTEGER) understood by SQLite,
    /// Postgres and MySQL. Timestamps are stored as RFC3339 strings so the
    /// round-trip is backend-independent.
    async fn ensure_table(&self) -> Result<(), AuthError> {
        use sea_orm::{ConnectionTrait, Statement};

        let backend = self.db.get_database_backend();
        let sql = "CREATE TABLE IF NOT EXISTS sessions (\
             id TEXT PRIMARY KEY, \
             user_id BIGINT, \
             payload TEXT NOT NULL, \
             created_at TEXT NOT NULL, \
             last_activity TEXT NOT NULL, \
             expires_at TEXT NOT NULL\
         )";

        self.db
            .execute_raw(Statement::from_string(backend, sql.to_string()))
            .await
            .map_err(|e| AuthError::Internal(format!("Failed to ensure sessions table: {}", e)))?;
        Ok(())
    }

    /// Persist a session (insert or update by id).
    async fn upsert_session(&self, session: &Session) -> Result<(), AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        self.ensure_table().await?;

        let payload = serde_json::to_string(&session.data)
            .map_err(|e| AuthError::Internal(format!("Failed to serialize session: {}", e)))?;

        let backend = self.db.get_database_backend();
        let (p1, p2, p3, p4, p5, p6) = match backend {
            DbBackend::Postgres => ("$1", "$2", "$3", "$4", "$5", "$6"),
            _ => ("?", "?", "?", "?", "?", "?"),
        };

        // ON CONFLICT upsert is supported by both SQLite and Postgres, which are
        // the backends this framework targets for auth today.
        let sql = format!(
            "INSERT INTO sessions \
             (id, user_id, payload, created_at, last_activity, expires_at) \
             VALUES ({p1}, {p2}, {p3}, {p4}, {p5}, {p6}) \
             ON CONFLICT(id) DO UPDATE SET \
             user_id = excluded.user_id, \
             payload = excluded.payload, \
             last_activity = excluded.last_activity, \
             expires_at = excluded.expires_at"
        );

        self.db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [
                    Value::String(Some(session.id.clone())),
                    Value::BigInt(session.user_id),
                    Value::String(Some(payload)),
                    Value::String(Some(session.created_at.to_string())),
                    Value::String(Some(session.last_activity.to_string())),
                    // Cleanup compares TEXT. Use a fixed-width UTC fraction so
                    // values within the same second sort chronologically.
                    Value::String(Some(format!("{:.9}", session.expires_at))),
                ],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Failed to persist session: {}", e)))?;
        Ok(())
    }

    /// Create a session in the database
    pub async fn create_session(&self, session: &Session) -> Result<(), AuthError> {
        self.upsert_session(session).await
    }

    /// Load a session from the database.
    ///
    /// Returns `None` when the session does not exist or has expired (an
    /// expired session is also purged as a side effect).
    pub async fn load_session(&self, session_id: &str) -> Result<Option<Session>, AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        self.ensure_table().await?;

        let backend = self.db.get_database_backend();
        let placeholder = match backend {
            DbBackend::Postgres => "$1",
            _ => "?",
        };

        let sql = format!(
            "SELECT id, user_id, payload, created_at, last_activity, expires_at \
             FROM sessions WHERE id = {placeholder} LIMIT 1"
        );

        let result = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [Value::String(Some(session_id.to_string()))],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Database error: {}", e)))?;

        let row = match result {
            None => return Ok(None),
            Some(row) => row,
        };

        let id: String = row
            .try_get("", "id")
            .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
        let user_id: Option<i64> = row.try_get("", "user_id").unwrap_or(None);
        let payload: String = row
            .try_get("", "payload")
            .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
        let created_at_raw: String = row
            .try_get("", "created_at")
            .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
        let last_activity_raw: String = row
            .try_get("", "last_activity")
            .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;
        let expires_at_raw: String = row
            .try_get("", "expires_at")
            .map_err(|e| AuthError::Internal(format!("Column error: {}", e)))?;

        let parse_ts = |raw: &str| -> Result<Timestamp, AuthError> {
            raw.parse::<Timestamp>()
                .map_err(|e| AuthError::Internal(format!("Invalid timestamp: {}", e)))
        };

        let data = serde_json::from_str(&payload)
            .map_err(|e| AuthError::Internal(format!("Failed to deserialize session: {}", e)))?;

        let session = Session {
            id,
            user_id,
            data,
            created_at: parse_ts(&created_at_raw)?,
            last_activity: parse_ts(&last_activity_raw)?,
            expires_at: parse_ts(&expires_at_raw)?,
        };

        if session.is_expired() {
            // Purge the stale row so it does not linger.
            let _ = self.delete_session(session_id).await;
            return Ok(None);
        }

        Ok(Some(session))
    }

    /// Update a session in the database
    pub async fn update_session(&self, session: &Session) -> Result<(), AuthError> {
        self.upsert_session(session).await
    }

    /// Delete a session from the database
    pub async fn delete_session(&self, session_id: &str) -> Result<(), AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        self.ensure_table().await?;

        let backend = self.db.get_database_backend();
        let placeholder = match backend {
            DbBackend::Postgres => "$1",
            _ => "?",
        };

        let sql = format!("DELETE FROM sessions WHERE id = {placeholder}");

        self.db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [Value::String(Some(session_id.to_string()))],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Failed to delete session: {}", e)))?;
        Ok(())
    }

    /// Clean up expired sessions, returning the number of rows removed.
    pub async fn cleanup_expired_sessions(&self) -> Result<u64, AuthError> {
        use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};

        self.ensure_table().await?;

        let backend = self.db.get_database_backend();
        let placeholder = match backend {
            DbBackend::Postgres => "$1",
            _ => "?",
        };

        let sql = format!("DELETE FROM sessions WHERE expires_at < {placeholder}");

        let result = self
            .db
            .execute_raw(Statement::from_sql_and_values(
                backend,
                &sql,
                [Value::String(Some(format!("{:.9}", Timestamp::now())))],
            ))
            .await
            .map_err(|e| AuthError::Internal(format!("Failed to clean up sessions: {}", e)))?;
        Ok(result.rows_affected())
    }
}

#[async_trait]
impl SessionStore for DatabaseSessionStore {
    async fn create(&self, session_id: impl Into<String> + Send) -> Session {
        let session = Session::new(session_id.into(), self.ttl());
        // Ignore errors for now
        let _ = self.create_session(&session).await;
        session
    }

    async fn load(&self, session_id: &str) -> Option<Session> {
        self.load_session(session_id).await.ok().flatten()
    }

    async fn save(&self, session: Session) {
        let _ = self.update_session(&session).await;
    }

    async fn remove(&self, session_id: &str) {
        let _ = self.delete_session(session_id).await;
    }

    fn ttl(&self) -> std::time::Duration {
        std::time::Duration::try_from(self.ttl).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_password_hashing() {
        let password = "test_password_123";
        let hash = DbUser::hash_password(password).expect("Failed to hash password");

        assert_ne!(hash, password);
        assert!(verify(password, &hash).unwrap());
        assert!(!verify("wrong_password", &hash).unwrap());
    }

    #[test]
    fn test_db_user_verify_password() {
        let password = "test_password_123";
        let hash = DbUser::hash_password(password).expect("Failed to hash");

        let user = DbUser {
            id: 1,
            email: "test@example.com".to_string(),
            name: "Test User".to_string(),
            password_hash: hash,
            is_active: true,
            email_verified_at: Some(OffsetDateTime::now_utc()),
            remember_token: None,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };

        assert!(user.verify_password(password));
        assert!(!user.verify_password("wrong_password"));
    }

    #[test]
    fn test_db_user_authenticatable() {
        let user = DbUser {
            id: 1,
            email: "test@example.com".to_string(),
            name: "Test User".to_string(),
            password_hash: "hash".to_string(),
            is_active: true,
            email_verified_at: Some(OffsetDateTime::now_utc()),
            remember_token: None,
            created_at: OffsetDateTime::now_utc(),
            updated_at: OffsetDateTime::now_utc(),
        };

        assert_eq!(user.get_auth_id(), 1);
        assert!(user.is_active());

        let inactive_user = DbUser {
            is_active: false,
            ..user.clone()
        };
        assert!(!inactive_user.is_active());

        let unverified_user = DbUser {
            email_verified_at: None,
            ..user.clone()
        };
        assert!(!unverified_user.is_active());
    }

    async fn memory_store(ttl: SignedDuration) -> DatabaseSessionStore {
        use sea_orm::{ConnectOptions, Database};

        // A single pooled connection keeps every statement on the same
        // in-memory database for the lifetime of the test.
        let mut opts = ConnectOptions::new("sqlite::memory:".to_string());
        opts.max_connections(1);
        let db = Database::connect(opts)
            .await
            .expect("connect in-memory sqlite");
        DatabaseSessionStore::new(Arc::new(db), ttl)
    }

    #[tokio::test]
    async fn stored_user_timestamps_preserve_utc_and_reject_bad_data() {
        use sea_orm::ConnectionTrait;

        let db = memory_store(SignedDuration::from_hours(1)).await.db;
        db.execute_unprepared(
            "CREATE TABLE users (
                id INTEGER PRIMARY KEY, name TEXT, email TEXT, password_hash TEXT,
                is_active BOOLEAN, email_verified_at TEXT, remember_token TEXT,
                created_at TEXT, updated_at TEXT
            )",
        )
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO users VALUES (
                1, 'Example', 'user@example.com', 'hash', true,
                '2024-02-29T11:30:00+01:00', NULL, '2024-02-29 10:30:00',
                '2024-02-29T10:30:00.123456789Z'
            )",
        )
        .await
        .unwrap();
        let provider = DatabaseUserProvider::new(db.clone());
        let user = provider.retrieve_by_id(1).await.unwrap().unwrap();
        assert_eq!(user.email_verified_at, Some(user.created_at));
        let value = serde_json::to_value(&user).unwrap();
        assert_eq!(value["email_verified_at"], "2024-02-29T10:30:00Z");
        assert_eq!(value["created_at"], value["email_verified_at"]);
        assert_eq!(value["updated_at"], "2024-02-29T10:30:00.123456789Z");
        let loaded: DbUser = serde_json::from_value(value).unwrap();
        assert_eq!(loaded.updated_at, user.updated_at);

        for sql in [
            "UPDATE users SET updated_at = 'invalid'",
            "UPDATE users SET updated_at = '9999-12-31T23:59:59-01:00'",
            "UPDATE users SET updated_at = NULL",
        ] {
            db.execute_unprepared(sql).await.unwrap();
            assert!(provider.retrieve_by_id(1).await.is_err());
        }
    }

    #[tokio::test]
    async fn negative_database_session_ttl_does_not_grant_time() {
        let store = memory_store(SignedDuration::from_secs(-1)).await;
        assert!(store.create("expired").await.is_expired());
        assert!(store.load_session("expired").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn database_session_save_and_load_roundtrip() {
        let store = memory_store(SignedDuration::from_hours(1)).await;

        let mut session = Session::new("sess-roundtrip", std::time::Duration::from_secs(3600));
        session.user_id = Some(42);
        session.put("theme", "dark");
        session.put("locale", "de");

        store
            .create_session(&session)
            .await
            .expect("persist session");

        let loaded = store
            .load_session("sess-roundtrip")
            .await
            .expect("load ok")
            .expect("session present");

        assert_eq!(loaded.id, "sess-roundtrip");
        assert_eq!(loaded.user_id, Some(42));
        assert_eq!(loaded.get("theme").as_deref(), Some("dark"));
        assert_eq!(loaded.get("locale").as_deref(), Some("de"));
        assert_eq!(loaded.data, session.data);
        assert_eq!(loaded.created_at, session.created_at);
        assert_eq!(loaded.last_activity, session.last_activity);
        assert_eq!(loaded.expires_at, session.expires_at);
    }

    #[tokio::test]
    async fn database_session_missing_returns_none() {
        let store = memory_store(SignedDuration::from_hours(1)).await;
        let loaded = store.load_session("does-not-exist").await.expect("load ok");
        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn database_session_update_overwrites() {
        let store = memory_store(SignedDuration::from_hours(1)).await;

        let mut session = Session::new("sess-update", std::time::Duration::from_secs(3600));
        session.put("count", "1");
        store.create_session(&session).await.expect("create");

        session.put("count", "2");
        session.user_id = Some(7);
        store.update_session(&session).await.expect("update");

        let loaded = store
            .load_session("sess-update")
            .await
            .expect("load ok")
            .expect("present");
        assert_eq!(loaded.get("count").as_deref(), Some("2"));
        assert_eq!(loaded.user_id, Some(7));
    }

    #[tokio::test]
    async fn database_session_expired_returns_none() {
        let store = memory_store(SignedDuration::from_hours(1)).await;

        // Build a session that already expired an hour ago.
        let mut session = Session::new("sess-expired", std::time::Duration::from_secs(3600));
        session.expires_at = Timestamp::now() - SignedDuration::from_hours(1);
        store.create_session(&session).await.expect("create");

        let loaded = store.load_session("sess-expired").await.expect("load ok");
        assert!(loaded.is_none(), "expired session must not load");
    }

    #[tokio::test]
    async fn database_session_delete_then_load_none() {
        let store = memory_store(SignedDuration::from_hours(1)).await;

        let session = Session::new("sess-delete", std::time::Duration::from_secs(3600));
        store.create_session(&session).await.expect("create");
        assert!(store
            .load_session("sess-delete")
            .await
            .expect("load ok")
            .is_some());

        store.delete_session("sess-delete").await.expect("delete");
        let loaded = store.load_session("sess-delete").await.expect("load ok");
        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn database_session_cleanup_removes_expired() {
        let store = memory_store(SignedDuration::from_hours(1)).await;

        let live = Session::new("live", std::time::Duration::from_secs(3600));
        store.create_session(&live).await.expect("create live");

        let mut dead = Session::new("dead", std::time::Duration::from_secs(3600));
        dead.expires_at = Timestamp::now() - SignedDuration::from_hours(2);
        store.create_session(&dead).await.expect("create dead");

        let removed = store.cleanup_expired_sessions().await.expect("cleanup");
        assert_eq!(removed, 1);
        assert!(store.load_session("live").await.expect("load").is_some());
        assert!(store.load_session("dead").await.expect("load").is_none());
    }
}
