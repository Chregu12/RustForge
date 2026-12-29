//! Notification entity for database storage

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "notifications")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub r#type: String,
    pub notifiable_id: i64,
    pub notifiable_type: String,
    pub data: Json,
    #[serde(default, with = "utc_rfc3339::option")]
    pub read_at: Option<TimeDateTimeWithTimeZone>,
    #[serde(with = "utc_rfc3339")]
    pub created_at: TimeDateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// SQLite migration for creating the notifications table.
///
/// TEXT affinity preserves the JSON document for the SQLite driver.
/// On PostgreSQL use [`MIGRATION_SQL_POSTGRES`] instead.
pub const MIGRATION_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS notifications (
    id UUID PRIMARY KEY NOT NULL,
    type VARCHAR NOT NULL,
    notifiable_id BIGINT NOT NULL,
    notifiable_type VARCHAR NOT NULL,
    data TEXT NOT NULL,
    read_at TIMESTAMP NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_notifications_notifiable ON notifications(notifiable_id, notifiable_type);
CREATE INDEX IF NOT EXISTS idx_notifications_read_at ON notifications(read_at);
CREATE INDEX IF NOT EXISTS idx_notifications_created_at ON notifications(created_at DESC);
"#;

/// PostgreSQL migration with native JSON and UTC-capable timestamps.
///
/// Existing PostgreSQL installations created with the previous TIMESTAMP
/// definitions can use [`MIGRATION_SQL_POSTGRES_LEGACY`] to align their schema.
pub const MIGRATION_SQL_POSTGRES: &str = r#"
CREATE TABLE IF NOT EXISTS notifications (
    id UUID PRIMARY KEY NOT NULL,
    type VARCHAR NOT NULL,
    notifiable_id BIGINT NOT NULL,
    notifiable_type VARCHAR NOT NULL,
    data JSONB NOT NULL,
    read_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_notifications_notifiable ON notifications(notifiable_id, notifiable_type);
CREATE INDEX IF NOT EXISTS idx_notifications_read_at ON notifications(read_at);
CREATE INDEX IF NOT EXISTS idx_notifications_created_at ON notifications(created_at DESC);
"#;

/// One-time PostgreSQL upgrade for tables created by the previous SQL constants.
///
/// Run in a transaction on the previous schema with both timestamps declared
/// as TIMESTAMP without a timezone. The conversion interprets those timestamps
/// as UTC. Invalid legacy JSON aborts the migration.
pub const MIGRATION_SQL_POSTGRES_LEGACY: &str = r#"
ALTER TABLE notifications
    ALTER COLUMN data TYPE JSONB USING data::jsonb,
    ALTER COLUMN read_at TYPE TIMESTAMPTZ USING read_at AT TIME ZONE 'UTC',
    ALTER COLUMN created_at TYPE TIMESTAMPTZ USING created_at AT TIME ZONE 'UTC';
"#;

// Persist interoperable RFC3339 instants and keep the historical UTC wire form.
mod utc_rfc3339 {
    use serde::{Deserialize, Deserializer, Serializer};
    use time::{OffsetDateTime, UtcOffset};

    #[derive(Deserialize)]
    struct Wire(#[serde(with = "time::serde::rfc3339")] OffsetDateTime);

    pub fn serialize<S: Serializer>(
        value: &OffsetDateTime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        time::serde::rfc3339::serialize(&value.to_offset(UtcOffset::UTC), serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OffsetDateTime, D::Error> {
        Wire::deserialize(deserializer).map(|value| value.0.to_offset(UtcOffset::UTC))
    }

    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(
            value: &Option<OffsetDateTime>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            let utc = value.map(|value| value.to_offset(UtcOffset::UTC));
            time::serde::rfc3339::option::serialize(&utc, serializer)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<OffsetDateTime>, D::Error> {
            Option::<Wire>::deserialize(deserializer)
                .map(|value| value.map(|value| value.0.to_offset(UtcOffset::UTC)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_notification_model() {
        let notification = Model {
            id: Uuid::new_v4(),
            r#type: "TestNotification".to_string(),
            notifiable_id: 1,
            notifiable_type: "User".to_string(),
            data: serde_json::json!({"key": "value"}),
            read_at: None,
            created_at: time::OffsetDateTime::now_utc(),
        };

        assert_eq!(notification.notifiable_id, 1);
        assert_eq!(notification.notifiable_type, "User");
    }

    fn legacy_notification() -> Model {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "type": "Receipt", "notifiable_id": 8,
            "notifiable_type": "User", "data": {"total": 42},
            "created_at": "2026-10-25T02:30:00.123456+02:00",
            "read_at": "2026-10-25T02:30:00.123456+01:00"
        }))
        .unwrap()
    }

    #[test]
    fn notification_json_uses_rfc3339() {
        let model = legacy_notification();
        assert_eq!((model.read_at.unwrap() - model.created_at).whole_hours(), 1);
        let mut payload = serde_json::to_value(&model).unwrap();
        assert_eq!(payload["created_at"], "2026-10-25T00:30:00.123456Z");
        assert_eq!(payload["read_at"], "2026-10-25T01:30:00.123456Z");
        payload.as_object_mut().unwrap().remove("read_at");
        let unread: Model = serde_json::from_value(payload).unwrap();
        assert!(unread.read_at.is_none());
        assert!(serde_json::to_value(unread).unwrap()["read_at"].is_null());
    }

    async fn check_entity(db: &impl sea_orm::ConnectionTrait) {
        let model = legacy_notification();
        Entity::insert(ActiveModel::from(model.clone()))
            .exec(db)
            .await
            .unwrap();
        let stored = Entity::find_by_id(model.id).one(db).await.unwrap();
        assert_eq!(stored, Some(model));
    }

    #[tokio::test]
    #[ignore = "requires temporary PostgreSQL via scripts/check-service-tests.py"]
    async fn postgres_notification_round_trip() {
        use sea_orm::{ConnectionTrait, Database, TransactionTrait};
        let url = std::env::var("RF_NOTIFICATIONS_TEST_POSTGRES_URL").unwrap();
        let db = Database::connect(url).await.unwrap();
        let tx = db.begin().await.unwrap();
        let schema = format!("rf_notifications_{}", Uuid::new_v4().simple());
        tx.execute_unprepared(&format!(
            "CREATE SCHEMA {schema}; SET LOCAL search_path TO {schema}"
        ))
        .await
        .unwrap();
        tx.execute_unprepared(MIGRATION_SQL_POSTGRES).await.unwrap();
        check_entity(&tx).await;
        tx.rollback().await.unwrap();
    }

    /// Verify the entity round trip as well as the raw SQLite TEXT affinity.
    #[tokio::test]
    async fn test_migration_sql_sqlite_text_affinity_and_roundtrip() {
        use sea_orm::{ConnectionTrait, Database, DbBackend, Statement, Value};

        let db = Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite must open");

        // Execute each statement individually — SQLite's C API is single-statement.
        for raw in MIGRATION_SQL
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            db.execute_raw(Statement::from_string(DbBackend::Sqlite, raw.to_string()))
                .await
                .expect("every MIGRATION_SQL statement must succeed on SQLite");
        }

        check_entity(&db).await;

        // 1. Assert the `data` column's declared type via PRAGMA.
        //    Before fix: "JSONB" (NUMERIC affinity — wrong for JSON).
        //    After fix:  "TEXT" (TEXT affinity — correct, portable).
        let pragma_rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "PRAGMA table_info(notifications)".to_string(),
            ))
            .await
            .expect("PRAGMA table_info must succeed");

        let data_row = pragma_rows
            .iter()
            .find(|r| r.try_get::<String>("", "name").unwrap_or_default() == "data")
            .expect("PRAGMA must include a 'data' column");

        let col_type: String = data_row
            .try_get("", "type")
            .expect("PRAGMA 'type' column must be readable");

        assert_eq!(
            col_type, "TEXT",
            "MIGRATION_SQL data column must declare TEXT (not JSONB) so SQLite \
             gives it TEXT affinity; JSONB is Postgres-only and silently causes \
             NUMERIC affinity on SQLite. Got: {col_type}"
        );

        // 2. JSON payload round-trip: write a structured payload and read it
        //    back as the same string.  With correct TEXT affinity the value is
        //    stored and returned verbatim; with NUMERIC affinity a bare-number
        //    JSON value such as `42` would be coerced to an integer at rest.
        let payload =
            r#"{"title":"Invoice Paid","message":"Invoice #7 paid","data":{"amount":99.99}}"#;
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            r#"INSERT INTO notifications
                   (id, type, notifiable_id, notifiable_type, data, read_at, created_at)
               VALUES
                   (lower(hex(randomblob(16))), 'Test', 1, 'User', ?, NULL, CURRENT_TIMESTAMP)"#,
            [Value::String(Some(payload.to_string()))],
        ))
        .await
        .expect("INSERT must succeed");

        let result_row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT data FROM notifications WHERE notifiable_id = 1".to_string(),
            ))
            .await
            .expect("SELECT must succeed")
            .expect("one row must exist");

        let stored: String = result_row
            .try_get("", "data")
            .expect("data column must be readable as String");

        assert_eq!(
            stored, payload,
            "JSON payload must round-trip through SQLite unchanged"
        );
    }
}
