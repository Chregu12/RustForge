//! Database cache backend driver
//!
//! Provides a database-backed caching solution using SeaORM.

use crate::{Cache, CacheError, CacheResult};
use async_trait::async_trait;
use sea_orm::{
    entity::prelude::*,
    sea_query::{Expr, ExprTrait},
    ActiveModelBehavior, ColumnTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    QueryFilter, Set,
};
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;
use time::{Duration as SignedDuration, OffsetDateTime};

/// Cache entry entity
pub mod cache_entry {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "cache_entries")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        pub value: Vec<u8>,
        pub expires_at: Option<OffsetDateTime>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Database cache driver
pub struct DatabaseDriver {
    db: DatabaseConnection,
}

impl DatabaseDriver {
    /// Create a new database cache driver
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_cache::drivers::database::DatabaseDriver;
    /// use sea_orm::{Database, DatabaseConnection};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = Database::connect("sqlite::memory:").await?;
    /// let driver = DatabaseDriver::new(db);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    fn expiration(ttl: Duration) -> CacheResult<OffsetDateTime> {
        SignedDuration::try_from(ttl)
            .ok()
            .and_then(|duration| OffsetDateTime::now_utc().checked_add(duration))
            .ok_or_else(|| CacheError::Backend("Database cache TTL out of range".into()))
    }

    fn expires_by_now(&self, expired: bool) -> Expr {
        let column = cache_entry::Column::ExpiresAt;
        let now = OffsetDateTime::now_utc();
        if self.db.get_database_backend() != DatabaseBackend::Sqlite {
            return if expired {
                column.lte(now)
            } else {
                column.gt(now)
            };
        }
        // Cache expiry was always written in UTC. Compare a fixed-width
        // local representation of UTC to handle +00:00 and Z spellings.
        let col = Expr::col(column.as_column_ref());
        let timestamp = Expr::cust_with_exprs(
            "(substr(replace(?, ' ', 'T'), 1, 19) || '.' ||
              substr(CASE WHEN substr(?, 20, 1) = '.' THEN
                  replace(replace(substr(?, 21), '+00:00', ''), 'Z', '')
                  ELSE '' END || '000000000', 1, 9))",
            [col.clone(), col.clone(), col],
        );
        const CANONICAL: &[time::format_description::BorrowedFormatItem<'static>] = time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]"
        );
        let now = now
            .format(CANONICAL)
            .expect("UTC provides the canonical timestamp fields");
        if expired {
            timestamp.lte(now)
        } else {
            timestamp.gt(now)
        }
    }

    // Re-check the expiry in the DELETE so a later writer cannot lose a fresh value.
    async fn remove_expired(&self, key: &str) -> CacheResult<()> {
        cache_entry::Entity::delete_many()
            .filter(cache_entry::Column::Key.eq(key))
            .filter(self.expires_by_now(true))
            .exec(&self.db)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;
        Ok(())
    }

    /// Clean up expired cache entries
    pub async fn cleanup_expired(&self) -> Result<u64, CacheError> {
        let result = cache_entry::Entity::delete_many()
            .filter(self.expires_by_now(true))
            .exec(&self.db)
            .await
            .map_err(|e| {
                CacheError::Backend(format!("Failed to clean up expired entries: {}", e))
            })?;

        Ok(result.rows_affected)
    }
}

#[async_trait]
impl Cache for DatabaseDriver {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        // Clean up expired entries first (probabilistic cleanup)
        if rand::random::<u8>() < 10 {
            // 10/256 chance (~4%)
            let _ = self.cleanup_expired().await;
        }

        // Find the entry
        let entry = cache_entry::Entity::find_by_id(key)
            .one(&self.db)
            .await
            .map_err(|e| CacheError::Backend(format!("Failed to get cache entry: {}", e)))?;

        match entry {
            Some(e) => {
                // Check if expired
                if let Some(expires_at) = e.expires_at {
                    if expires_at <= OffsetDateTime::now_utc() {
                        // Delete expired entry
                        self.remove_expired(key).await?;
                        return Ok(None);
                    }
                }

                // Deserialize value
                let value = serde_json::from_slice(&e.value)
                    .map_err(|e| CacheError::Deserialization(e.to_string()))?;
                Ok(Some(value))
            }
            None => Ok(None),
        }
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        let serialized =
            serde_json::to_vec(value).map_err(|e| CacheError::Serialization(e.to_string()))?;

        let expires_at = Self::expiration(ttl)?;

        // Create active model
        let active = cache_entry::ActiveModel {
            key: Set(key.to_string()),
            value: Set(serialized),
            expires_at: Set(Some(expires_at)),
        };

        // Insert or update
        cache_entry::Entity::insert(active)
            .on_conflict(
                sea_orm::sea_query::OnConflict::column(cache_entry::Column::Key)
                    .update_columns([cache_entry::Column::Value, cache_entry::Column::ExpiresAt])
                    .to_owned(),
            )
            .exec(&self.db)
            .await
            .map_err(|e| CacheError::Backend(format!("Failed to set cache entry: {}", e)))?;

        Ok(())
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        cache_entry::Entity::delete_by_id(key)
            .exec(&self.db)
            .await
            .map_err(|e| CacheError::Backend(format!("Failed to delete cache entry: {}", e)))?;

        Ok(())
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        let entry = cache_entry::Entity::find_by_id(key)
            .one(&self.db)
            .await
            .map_err(|e| CacheError::Backend(format!("Failed to check cache entry: {}", e)))?;

        match entry {
            Some(e) => {
                // Check if expired
                if let Some(expires_at) = e.expires_at {
                    if expires_at <= OffsetDateTime::now_utc() {
                        // Delete expired entry
                        self.remove_expired(key).await?;
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        let expires_at = Self::expiration(ttl)?;
        let result = cache_entry::Entity::update_many()
            .col_expr(cache_entry::Column::ExpiresAt, Expr::val(expires_at))
            .filter(cache_entry::Column::Key.eq(key))
            .filter(
                sea_orm::Condition::any()
                    .add(cache_entry::Column::ExpiresAt.is_null())
                    .add(self.expires_by_now(false)),
            )
            .exec(&self.db)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;
        Ok(result.rows_affected > 0)
    }

    async fn flush(&self) -> CacheResult<()> {
        cache_entry::Entity::delete_many()
            .exec(&self.db)
            .await
            .map_err(|e| CacheError::Backend(format!("Failed to flush cache: {}", e)))?;

        Ok(())
    }
}

/// Migration helper to create the cache_entries table
pub fn get_migration_sql(database_type: &str) -> &'static str {
    match database_type {
        "postgres" | "postgresql" => {
            r#"
CREATE TABLE IF NOT EXISTS cache_entries (
    key VARCHAR(255) PRIMARY KEY,
    value BYTEA NOT NULL,
    expires_at TIMESTAMP WITH TIME ZONE
);

CREATE INDEX IF NOT EXISTS idx_cache_expires_at ON cache_entries(expires_at);
"#
        }
        "mysql" => {
            r#"
CREATE TABLE IF NOT EXISTS cache_entries (
    `key` VARCHAR(255) PRIMARY KEY,
    `value` BLOB NOT NULL,
    expires_at TIMESTAMP NULL,
    INDEX idx_cache_expires_at (expires_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
"#
        }
        "sqlite" => {
            r#"
CREATE TABLE IF NOT EXISTS cache_entries (
    key TEXT PRIMARY KEY,
    value BLOB NOT NULL,
    expires_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_cache_expires_at ON cache_entries(expires_at);
"#
        }
        _ => {
            r#"
CREATE TABLE cache_entries (
    key VARCHAR(255) PRIMARY KEY,
    value BLOB NOT NULL,
    expires_at TIMESTAMP NULL
);

CREATE INDEX idx_cache_expires_at ON cache_entries(expires_at);
"#
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{Database, DatabaseBackend, Schema};

    async fn setup_test_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("Failed to connect to test database");

        // Create schema
        let schema = Schema::new(DatabaseBackend::Sqlite);
        let stmt = schema.create_table_from_entity(cache_entry::Entity);

        db.execute_raw(db.get_database_backend().build(&stmt))
            .await
            .expect("Failed to create test table");

        db
    }

    #[tokio::test]
    async fn test_database_driver_basic_operations() {
        let db = setup_test_db().await;
        let driver = DatabaseDriver::new(db);

        // Test set and get
        driver
            .set("test_key", &"test_value", Duration::from_secs(60))
            .await
            .unwrap();

        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, Some("test_value".to_string()));

        // Test exists
        assert!(driver.exists("test_key").await.unwrap());

        // Test delete
        driver.delete("test_key").await.unwrap();
        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, None);
        assert!(!driver.exists("test_key").await.unwrap());
    }

    #[tokio::test]
    async fn test_database_driver_expiration() {
        let db = setup_test_db().await;
        let driver = DatabaseDriver::new(db);

        // Set with short TTL
        driver
            .set("expire_key", &"value", Duration::from_millis(100))
            .await
            .unwrap();

        let value: Option<String> = driver.get("expire_key").await.unwrap();
        assert_eq!(value, Some("value".to_string()));

        // Wait for expiration
        tokio::time::sleep(Duration::from_millis(150)).await;

        let value: Option<String> = driver.get("expire_key").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn database_touch_preserves_the_value_and_expired_cleanup_is_conditional() {
        let driver = DatabaseDriver::new(setup_test_db().await);
        let ttl = Duration::from_secs(60);
        assert!(!driver.touch("empty", ttl).await.unwrap());
        driver
            .set("key", &17, Duration::from_millis(250))
            .await
            .unwrap();
        assert!(driver.touch("key", ttl).await.unwrap());
        driver.remove_expired("key").await.unwrap();
        assert_eq!(driver.get::<i32>("key").await.unwrap(), Some(17));
        assert!(driver.touch("key", Duration::ZERO).await.unwrap());
        assert!(!driver.touch("key", ttl).await.unwrap());
        assert!(!driver.exists("key").await.unwrap());
        assert!(driver.set("key", &17, Duration::MAX).await.is_err());
    }

    #[tokio::test]
    async fn test_database_driver_flush() {
        let db = setup_test_db().await;
        let driver = DatabaseDriver::new(db);

        // Set multiple keys
        driver
            .set("key1", &"value1", Duration::from_secs(60))
            .await
            .unwrap();
        driver
            .set("key2", &"value2", Duration::from_secs(60))
            .await
            .unwrap();

        // Flush all
        driver.flush().await.unwrap();

        // Verify all deleted
        assert!(!driver.exists("key1").await.unwrap());
        assert!(!driver.exists("key2").await.unwrap());
    }

    #[tokio::test]
    async fn test_database_driver_cleanup_expired() {
        let db = setup_test_db().await;
        let driver = DatabaseDriver::new(db);

        // Set keys with different TTLs
        driver
            .set("long_key", &"value", Duration::from_secs(60))
            .await
            .unwrap();
        driver
            .set("short_key", &"value", Duration::from_millis(50))
            .await
            .unwrap();

        // Wait for short key to expire
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Clean up expired
        let removed = driver.cleanup_expired().await.unwrap();
        assert_eq!(removed, 1);

        // Verify long key still exists
        assert!(driver.exists("long_key").await.unwrap());
        assert!(!driver.exists("short_key").await.unwrap());
    }
    #[tokio::test]
    async fn cleanup_and_touch_accept_legacy_sqlite_expiration() {
        let db = setup_test_db().await;
        let driver = DatabaseDriver::new(db.clone());
        for (key, expiry) in [
            (
                "expired",
                OffsetDateTime::now_utc() - SignedDuration::hours(1),
            ),
            (
                "fresh",
                OffsetDateTime::now_utc() + SignedDuration::hours(1),
            ),
        ] {
            let format =
                time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
            db.execute_raw(sea_orm::Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "INSERT INTO cache_entries (key, value, expires_at) VALUES (?, ?, ?)",
                [
                    key.into(),
                    b"7".to_vec().into(),
                    expiry.format(format).unwrap().into(),
                ],
            ))
            .await
            .unwrap();
        }
        assert!(!driver
            .touch("expired", Duration::from_secs(60))
            .await
            .unwrap());
        assert!(driver
            .touch("fresh", Duration::from_secs(60))
            .await
            .unwrap());
        assert_eq!(driver.cleanup_expired().await.unwrap(), 1);
        assert_eq!(driver.get::<u8>("fresh").await.unwrap(), Some(7));
    }
}
