use crate::{FeatureFlagError, FeatureFlagResult, FlagConfig, FlagScope, FlagStorage, FlagUpdate};
use async_trait::async_trait;
use serde_json::Value;

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS rf_feature_flags (
    namespace TEXT NOT NULL,
    name TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    percentage DOUBLE PRECISION CHECK (percentage >= 0 AND percentage <= 100),
    user_ids_json TEXT NOT NULL,
    groups_json TEXT NOT NULL,
    PRIMARY KEY (namespace, name)
)";

const CREATE_VALUES: &str = "CREATE TABLE IF NOT EXISTS rf_feature_values (
    namespace TEXT NOT NULL,
    name TEXT NOT NULL,
    scope_kind INTEGER NOT NULL CHECK (scope_kind BETWEEN 0 AND 2),
    scope_id TEXT NOT NULL,
    value_json TEXT NOT NULL,
    CHECK (scope_kind <> 0 OR scope_id = ''),
    PRIMARY KEY (namespace, name, scope_kind, scope_id)
)";

// Read the override and the legacy rule in one database snapshot.
const EVALUATE: &str = "WITH request AS (
        SELECT CAST($1 AS TEXT) AS namespace, CAST($2 AS TEXT) AS name,
            CAST($3 AS INTEGER) AS scope_kind, CAST($4 AS TEXT) AS scope_id
    )
    SELECT (
        SELECT value_json FROM rf_feature_values AS stored
        WHERE stored.namespace = request.namespace AND stored.name = request.name
            AND ((stored.scope_kind = request.scope_kind AND stored.scope_id = request.scope_id)
                OR (stored.scope_kind = 0 AND stored.scope_id = ''))
        ORDER BY stored.scope_kind DESC LIMIT 1
    ), rule.name, rule.enabled, rule.percentage, rule.user_ids_json, rule.groups_json
    FROM request LEFT JOIN rf_feature_flags AS rule
        ON rule.namespace = request.namespace AND rule.name = request.name";

const SET_VALUE: &str = "INSERT INTO rf_feature_values
    (namespace, name, scope_kind, scope_id, value_json) VALUES ($1, $2, $3, $4, $5)
    ON CONFLICT (namespace, name, scope_kind, scope_id) DO UPDATE
        SET value_json = excluded.value_json";

// Use the conflicting row directly. Both winner and contenders receive the
// same committed value without a separate read or replacement.
const RESOLVE_VALUE: &str = "INSERT INTO rf_feature_values
    (namespace, name, scope_kind, scope_id, value_json) VALUES ($1, $2, $3, $4, $5)
    ON CONFLICT (namespace, name, scope_kind, scope_id) DO UPDATE
        SET value_json = rf_feature_values.value_json
    RETURNING value_json";

const FORGET_VALUE: &str = "DELETE FROM rf_feature_values
    WHERE namespace = $1 AND name = $2 AND scope_kind = $3 AND scope_id = $4";

const DELETE_VALUES: &str = "DELETE FROM rf_feature_values
    WHERE namespace = $1 AND name = $2";

const SELECT_ONE: &str = "SELECT name, enabled, percentage, user_ids_json, groups_json
    FROM rf_feature_flags WHERE namespace = $1 AND name = $2";

const SELECT_ALL: &str = "SELECT name, enabled, percentage, user_ids_json, groups_json
    FROM rf_feature_flags WHERE namespace = $1 ORDER BY name";

const DELETE: &str = "DELETE FROM rf_feature_flags WHERE namespace = $1 AND name = $2";

// INSERT uses defaults for settings omitted by a partial change. On a conflict,
// the database changes only the requested settings on the current row. A full
// replacement may intentionally clear the nullable percentage.
const WRITE: &str = "INSERT INTO rf_feature_flags
    (namespace, name, enabled, percentage, user_ids_json, groups_json)
    VALUES ($1, $2, COALESCE($3, FALSE), $4, COALESCE($5, '[]'), COALESCE($6, '[]'))
    ON CONFLICT (namespace, name) DO UPDATE SET
        enabled = COALESCE($3, rf_feature_flags.enabled),
        percentage = CASE WHEN $7 THEN excluded.percentage ELSE rf_feature_flags.percentage END,
        user_ids_json = COALESCE($5, rf_feature_flags.user_ids_json),
        groups_json = COALESCE($6, rf_feature_flags.groups_json)";

#[derive(Default)]
struct FlagWrite {
    enabled: Option<bool>,
    percentage: Option<f64>,
    user_ids_json: Option<String>,
    groups_json: Option<String>,
    replace_percentage: bool,
}

impl FlagWrite {
    fn replace(config: &FlagConfig) -> FeatureFlagResult<Self> {
        config.validate()?;
        Ok(Self {
            enabled: Some(config.enabled),
            percentage: config.percentage,
            user_ids_json: Some(serialize_list(&config.user_ids)?),
            groups_json: Some(serialize_list(&config.groups)?),
            replace_percentage: true,
        })
    }

    fn update(update: FlagUpdate) -> FeatureFlagResult<Self> {
        update.validate()?;
        let mut write = Self::default();
        match update {
            FlagUpdate::DisableGlobal => write.enabled = Some(false),
            FlagUpdate::SetPercentage(percentage) => {
                write.percentage = Some(percentage);
                write.replace_percentage = true;
            }
            FlagUpdate::ReplaceUsers(users) => write.user_ids_json = Some(serialize_list(&users)?),
            FlagUpdate::ReplaceGroups(groups) => write.groups_json = Some(serialize_list(&groups)?),
        }
        Ok(write)
    }
}

type FlagRow = (String, bool, Option<f64>, String, String);

type EvaluationRow = (
    Option<String>,
    Option<String>,
    Option<bool>,
    Option<f64>,
    Option<String>,
    Option<String>,
);

fn evaluation_row(
    (value, name, enabled, percentage, users, groups): EvaluationRow,
) -> FeatureFlagResult<(Option<Value>, Option<FlagConfig>)> {
    if let Some(value) = value {
        return Ok((
            Some(serde_json::from_str(&value).map_err(storage_error)?),
            None,
        ));
    }
    if name.is_none() {
        return Ok((None, None));
    }
    let (Some(name), Some(enabled), Some(users), Some(groups)) = (name, enabled, users, groups)
    else {
        return Err(storage_error("Incomplete feature flag configuration"));
    };
    Ok((
        None,
        Some(flag_config((name, enabled, percentage, users, groups))?),
    ))
}

fn flag_config(
    (name, enabled, percentage, users, groups): FlagRow,
) -> FeatureFlagResult<FlagConfig> {
    let config = FlagConfig {
        name,
        enabled,
        percentage,
        user_ids: serde_json::from_str(&users).map_err(storage_error)?,
        groups: serde_json::from_str(&groups).map_err(storage_error)?,
    };
    config.validate()?;
    Ok(config)
}

fn serialize_list(items: &[String]) -> FeatureFlagResult<String> {
    serde_json::to_string(items).map_err(storage_error)
}

fn storage_error(error: impl std::fmt::Display) -> FeatureFlagError {
    FeatureFlagError::StorageError(error.to_string())
}

fn namespace(value: impl Into<String>) -> FeatureFlagResult<String> {
    let value = value.into();
    if value.trim().is_empty() {
        return Err(FeatureFlagError::StorageError(
            "a nonempty feature flag namespace is required".to_owned(),
        ));
    }
    Ok(value)
}

// Both drivers support the same bound statements. Only table initialization
// differs, as PostgreSQL needs an advisory lock for concurrent catalog writes.
macro_rules! flag_storage {
    ($name:ident, $pool:ty, $driver:ty, $description:literal) => {
        #[doc = $description]
        #[derive(Clone)]
        pub struct $name {
            pool: $pool,
            namespace: String,
        }

        impl $name {
            async fn write<'e>(
                &self,
                name: &str,
                write: FlagWrite,
                executor: impl sqlx::Executor<'e, Database = $driver>,
            ) -> FeatureFlagResult<()> {
                sqlx::query::<$driver>(WRITE)
                    .bind(&self.namespace)
                    .bind(name)
                    .bind(write.enabled)
                    .bind(write.percentage)
                    .bind(write.user_ids_json)
                    .bind(write.groups_json)
                    .bind(write.replace_percentage)
                    .execute(executor)
                    .await
                    .map_err(storage_error)?;
                Ok(())
            }

            async fn forget<'e>(
                &self,
                scope: FlagScope<'_>,
                name: &str,
                executor: impl sqlx::Executor<'e, Database = $driver>,
            ) -> FeatureFlagResult<()> {
                let (kind, id) = scope.parts();
                sqlx::query::<$driver>(FORGET_VALUE)
                    .bind(&self.namespace)
                    .bind(name)
                    .bind(kind)
                    .bind(id)
                    .execute(executor)
                    .await
                    .map_err(storage_error)?;
                Ok(())
            }
        }

        #[async_trait]
        impl FlagStorage for $name {
            async fn get(&self, name: &str) -> FeatureFlagResult<Option<FlagConfig>> {
                sqlx::query_as::<$driver, FlagRow>(SELECT_ONE)
                    .bind(&self.namespace)
                    .bind(name)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(storage_error)?
                    .map(flag_config)
                    .transpose()
            }

            async fn set(&self, config: FlagConfig) -> FeatureFlagResult<()> {
                self.write(&config.name, FlagWrite::replace(&config)?, &self.pool)
                    .await
            }

            async fn update(&self, name: &str, update: FlagUpdate) -> FeatureFlagResult<()> {
                self.write(name, FlagWrite::update(update)?, &self.pool)
                    .await
            }

            async fn evaluation(
                &self,
                name: &str,
                scope: FlagScope<'_>,
            ) -> FeatureFlagResult<(Option<Value>, Option<FlagConfig>)> {
                let (kind, id) = scope.parts();
                sqlx::query_as::<$driver, EvaluationRow>(EVALUATE)
                    .bind(&self.namespace)
                    .bind(name)
                    .bind(kind)
                    .bind(id)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(storage_error)
                    .and_then(evaluation_row)
            }

            async fn set_value(
                &self,
                name: &str,
                scope: FlagScope<'_>,
                value: Value,
            ) -> FeatureFlagResult<()> {
                let (kind, id) = scope.parts();
                sqlx::query::<$driver>(SET_VALUE)
                    .bind(&self.namespace)
                    .bind(name)
                    .bind(kind)
                    .bind(id)
                    .bind(serde_json::to_string(&value).map_err(storage_error)?)
                    .execute(&self.pool)
                    .await
                    .map_err(storage_error)?;
                Ok(())
            }

            async fn resolve_value(
                &self,
                name: &str,
                scope: FlagScope<'_>,
                initial: Value,
            ) -> FeatureFlagResult<Value> {
                let (kind, id) = scope.parts();
                let value = sqlx::query_scalar::<$driver, String>(RESOLVE_VALUE)
                    .bind(&self.namespace)
                    .bind(name)
                    .bind(kind)
                    .bind(id)
                    .bind(serde_json::to_string(&initial).map_err(storage_error)?)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(storage_error)?;
                serde_json::from_str(&value).map_err(storage_error)
            }

            async fn forget_value(
                &self,
                name: &str,
                scope: FlagScope<'_>,
            ) -> FeatureFlagResult<()> {
                self.forget(scope, name, &self.pool).await
            }

            async fn set_global_switch(&self, name: &str, enabled: bool) -> FeatureFlagResult<()> {
                let mut tx = self.pool.begin().await.map_err(storage_error)?;
                let write = if enabled {
                    FlagWrite::replace(&FlagConfig::new(name).enable())?
                } else {
                    FlagWrite::update(FlagUpdate::DisableGlobal)?
                };
                self.write(name, write, &mut *tx).await?;
                self.forget(FlagScope::Global, name, &mut *tx).await?;
                tx.commit().await.map_err(storage_error)
            }

            async fn assignment(&self, name: &str, scope: FlagScope<'_>) -> FeatureFlagResult<Option<Value>> {
                let (kind, id) = scope.parts();
                sqlx::query_scalar::<$driver, String>(
                    "SELECT value_json FROM rf_feature_values WHERE namespace = $1 AND name = $2 AND scope_kind = $3 AND scope_id = $4",
                )
                .bind(&self.namespace)
                .bind(name)
                .bind(kind)
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(storage_error)?
                .map(|json| serde_json::from_str(&json).map_err(storage_error))
                .transpose()
            }

            async fn names(&self) -> FeatureFlagResult<Vec<String>> {
                sqlx::query_scalar::<$driver, String>(
                    "SELECT name FROM rf_feature_flags WHERE namespace = $1 UNION SELECT name FROM rf_feature_values WHERE namespace = $1 ORDER BY name"
                )
                .bind(&self.namespace)
                .fetch_all(&self.pool)
                .await
                .map_err(storage_error)
            }

            async fn update_assignments(&self, name: &str, value: Value) -> FeatureFlagResult<u64> {
                let result = sqlx::query::<$driver>(
                    "UPDATE rf_feature_values SET value_json = $1 WHERE namespace = $2 AND name = $3",
                )
                .bind(serde_json::to_string(&value).map_err(storage_error)?)
                .bind(&self.namespace)
                .bind(name)
                .execute(&self.pool)
                .await
                .map_err(storage_error)?;
                Ok(result.rows_affected())
            }

            async fn delete(&self, name: &str) -> FeatureFlagResult<()> {
                let mut tx = self.pool.begin().await.map_err(storage_error)?;
                sqlx::query::<$driver>(DELETE)
                    .bind(&self.namespace)
                    .bind(name)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                sqlx::query::<$driver>(DELETE_VALUES)
                    .bind(&self.namespace)
                    .bind(name)
                    .execute(&mut *tx)
                    .await
                    .map_err(storage_error)?;
                tx.commit().await.map_err(storage_error)
            }

            async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>> {
                sqlx::query_as::<$driver, FlagRow>(SELECT_ALL)
                    .bind(&self.namespace)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(storage_error)?
                    .into_iter()
                    .map(flag_config)
                    .collect()
            }
        }
    };
}

#[cfg(feature = "storage-sqlite")]
flag_storage!(
    SqliteFlagStorage,
    sqlx::SqlitePool,
    sqlx::Sqlite,
    "Persistent feature flags stored in SQLite."
);

#[cfg(feature = "storage-sqlite")]
impl SqliteFlagStorage {
    /// Create the flag table if needed. Use a file-backed pool with a busy
    /// timeout for durable storage shared by multiple workers.
    pub async fn new(pool: sqlx::SqlitePool, name: impl Into<String>) -> FeatureFlagResult<Self> {
        let namespace = namespace(name)?;
        // Reserve the writer up front so concurrent constructors never
        // upgrade a read snapshot while another pool is changing the schema.
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage_error)?;
        for statement in [CREATE_TABLE, CREATE_VALUES] {
            sqlx::query(statement)
                .execute(&mut *tx)
                .await
                .map_err(storage_error)?;
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(Self { pool, namespace })
    }
}

#[cfg(feature = "storage-postgres")]
flag_storage!(
    PostgresFlagStorage,
    sqlx::PgPool,
    sqlx::Postgres,
    "Persistent feature flags stored in PostgreSQL."
);

#[cfg(feature = "storage-postgres")]
impl PostgresFlagStorage {
    /// Create the flag table if needed. Use the same schema and namespace on all
    /// replicas that should share flags. The pool needs permission to create
    /// the table during initialization.
    pub async fn new(pool: sqlx::PgPool, name: impl Into<String>) -> FeatureFlagResult<Self> {
        const SCHEMA_LOCK: i64 = i64::from_be_bytes(*b"RFFLAGS1");
        let namespace = namespace(name)?;
        let mut transaction = pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await
            .map_err(storage_error)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SCHEMA_LOCK)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
        for statement in [CREATE_TABLE, CREATE_VALUES] {
            sqlx::query(statement)
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
        }
        transaction.commit().await.map_err(storage_error)?;
        Ok(Self { pool, namespace })
    }
}
