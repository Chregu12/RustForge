use super::quote_identifier;
use crate::{TransactionFailure, DB};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use thiserror::Error;

/// Trusted T-SQL statements that form a reversible schema change.
/// Supply statements separately, without client-side GO separators.
#[derive(Clone, Copy, Debug)]
pub struct SqlServerMigration<'a> {
    pub id: &'a str,
    pub up: &'a [&'a str],
    pub down: &'a [&'a str],
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SqlServerMigrationRecord {
    pub sequence: i32,
    pub id: String,
    pub batch: i32,
}

#[derive(Deserialize)]
struct Applied {
    #[serde(flatten)]
    record: SqlServerMigrationRecord,
    definition: String,
}

/// Failure while initializing, applying or reverting native migration history.
#[derive(Debug, Error)]
pub enum SqlServerMigrationError {
    #[error("{0}")]
    InvalidContext(String),
    #[error(transparent)]
    Transaction(#[from] TransactionFailure),
}

/// Persistent, transactional migration history on a native SQL Server writer.
pub struct SqlServerMigrator<'a> {
    database: &'a str,
    history_table: String,
    migrations: &'a [SqlServerMigration<'a>],
    definitions: Vec<String>,
}

impl<'a> SqlServerMigrator<'a> {
    /// Use a migration history table in an existing, application-owned schema.
    pub fn new(
        database: &'a str,
        schema: &str,
        history_table: &str,
        migrations: &'a [SqlServerMigration<'a>],
    ) -> Result<Self, String> {
        if ["master", "model", "msdb", "tempdb"]
            .iter()
            .any(|system| database.eq_ignore_ascii_case(system))
            || ["sys", "information_schema"]
                .iter()
                .any(|system| schema.eq_ignore_ascii_case(system))
        {
            return Err(
                "SQL Server migration history requires an application-owned schema and database"
                    .into(),
            );
        }
        quote_identifier(database)?;
        let history_table = format!(
            "{}.{}",
            quote_identifier(schema)?,
            quote_identifier(history_table)?
        );
        if migrations.len() > i32::MAX as usize {
            return Err("too many SQL Server migrations".into());
        }
        let mut ids = HashSet::new();
        let mut definitions = Vec::with_capacity(migrations.len());
        for migration in migrations {
            if migration.id.trim() != migration.id
                || migration.id.is_empty()
                || migration.id.encode_utf16().count() > 256
                || migration.id.contains('\0')
                || !ids.insert(migration.id.to_ascii_lowercase())
            {
                return Err(
                    "migration IDs must be unique and contain 1 to 256 UTF-16 code units".into(),
                );
            }
            if migration.up.is_empty()
                || migration.down.is_empty()
                || migration
                    .up
                    .iter()
                    .chain(migration.down)
                    .any(|statement| statement.trim().is_empty())
            {
                return Err(format!(
                    "migration {:?} requires nonempty up and down statements",
                    migration.id
                ));
            }
            definitions.push(
                serde_json::to_string(&(migration.up, migration.down))
                    .map_err(|error| error.to_string())?,
            );
        }
        Ok(Self {
            database,
            history_table,
            migrations,
            definitions,
        })
    }

    /// Create the history table if necessary and apply all pending changes as a batch.
    pub async fn migrate(&self) -> Result<Vec<SqlServerMigrationRecord>, SqlServerMigrationError> {
        self.check_connection()
            .map_err(SqlServerMigrationError::InvalidContext)?;
        DB::transaction_detailed(|| async {
            let applied = self.lock_and_read()?;
            if applied.len() == self.migrations.len() {
                return Ok(Vec::new());
            }
            let batch = applied.last().map_or(0, |row| row.batch)
                .checked_add(1).ok_or("SQL Server migration batch counter overflow")?;
            let mut changed = Vec::new();
            for (index, migration) in self.migrations.iter().enumerate().skip(applied.len()) {
                for statement in migration.up {
                    DB::statement(statement)?;
                }
                let sequence = (index + 1) as i32;
                let written = DB::select_from_write_connection(
                    &format!("INSERT INTO {} ([sequence], [id], [batch], [definition]) OUTPUT INSERTED.[sequence] VALUES (?, ?, ?, ?)",
                        self.history_table),
                    &[sequence.into(), migration.id.into(), batch.into(), self.definitions[index].clone().into()],
                )?;
                if written.len() != 1 {
                    return Err("could not persist SQL Server migration history".into());
                }
                changed.push(SqlServerMigrationRecord { sequence, id: migration.id.into(), batch });
            }
            Ok(changed)
        }).await.map_err(Into::into)
    }

    /// Roll back the most recently applied batch in reverse migration order.
    pub async fn rollback_last_batch(
        &self,
    ) -> Result<Vec<SqlServerMigrationRecord>, SqlServerMigrationError> {
        self.check_connection()
            .map_err(SqlServerMigrationError::InvalidContext)?;
        DB::transaction_detailed(|| async {
            let applied = self.lock_and_read()?;
            let Some(last) = applied.last() else {
                return Ok(Vec::new());
            };
            let batch = last.batch;
            let mut changed = Vec::new();
            for row in applied
                .into_iter()
                .rev()
                .take_while(|row| row.batch == batch)
            {
                let migration = &self.migrations[(row.sequence - 1) as usize];
                for statement in migration.down {
                    DB::statement(statement)?;
                }
                let deleted = DB::select_from_write_connection(
                    &format!(
                        "DELETE FROM {} OUTPUT DELETED.[sequence] WHERE [sequence] = ?",
                        self.history_table
                    ),
                    &[row.sequence.into()],
                )?;
                if deleted.len() != 1 {
                    return Err("SQL Server migration history changed during rollback".into());
                }
                changed.push(row);
            }
            Ok(changed)
        })
        .await
        .map_err(Into::into)
    }

    /// Read current, verified migration history in application order.
    pub async fn history(&self) -> Result<Vec<SqlServerMigrationRecord>, SqlServerMigrationError> {
        self.check_connection()
            .map_err(SqlServerMigrationError::InvalidContext)?;
        DB::transaction_detailed(|| async { self.lock_and_read() })
            .await
            .map_err(Into::into)
    }

    fn check_connection(&self) -> Result<(), String> {
        if DB::driver_name() != "sqlserver" || DB::transaction_level() != 0 {
            return Err(
                "SQL Server migrations require a native connection outside a transaction".into(),
            );
        }
        Ok(())
    }

    fn lock_and_read(&self) -> Result<Vec<SqlServerMigrationRecord>, String> {
        let rows = DB::select_from_write_connection("SELECT DB_NAME() AS [database_name]", &[])?;
        if rows.first().and_then(|row| row["database_name"].as_str()) != Some(self.database) {
            return Err("confirmed SQL Server database does not match the migration writer".into());
        }
        let rows = DB::select_from_write_connection(
            "DECLARE @status INT;
             EXEC @status = sys.sp_getapplock @Resource = N'RustForge.NativeMigrationHistory',
                  @LockMode = 'Exclusive', @LockOwner = 'Transaction', @LockTimeout = 5000;
             SELECT @status AS [status]",
            &[],
        )?;
        if rows
            .first()
            .and_then(|row| row["status"].as_i64())
            .is_none_or(|status| status < 0)
        {
            return Err("could not acquire the SQL Server migration history lock".into());
        }
        let rows = DB::select_from_write_connection(
            "SELECT OBJECT_ID(?, N'U') AS [object_id]",
            &[self.history_table.clone().into()],
        )?;
        if rows
            .first()
            .and_then(|row| row["object_id"].as_i64())
            .is_none()
        {
            DB::statement(&format!(
                "CREATE TABLE {} (
                    [sequence] INT NOT NULL PRIMARY KEY,
                    [id] NVARCHAR(256) NOT NULL,
                    [batch] INT NOT NULL,
                    [definition] NVARCHAR(MAX) NOT NULL
                )",
                self.history_table
            ))?;
        }
        let rows = DB::select_from_write_connection(
            &format!(
                "SELECT [sequence], [id], [batch], [definition] FROM {} ORDER BY [sequence]",
                self.history_table
            ),
            &[],
        )?;
        self.verify_history(rows)
    }

    fn verify_history(&self, rows: Vec<Value>) -> Result<Vec<SqlServerMigrationRecord>, String> {
        let mut previous_batch = 0i32;
        let mut records = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            let Applied { record, definition } = serde_json::from_value(row)
                .map_err(|error| format!("invalid SQL Server migration history: {error}"))?;
            let matches = self
                .migrations
                .get(index)
                .zip(self.definitions.get(index))
                .is_some_and(|(migration, expected)| {
                    migration.id == record.id && *expected == definition
                });
            if !matches
                || record.sequence as usize != index + 1
                || record.batch < 1
                || record.batch < previous_batch
                || record.batch > previous_batch.saturating_add(1)
            {
                return Err(format!(
                    "SQL Server migration history diverged at sequence {}",
                    index + 1
                ));
            }
            previous_batch = record.batch;
            records.push(record);
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FIRST: SqlServerMigration<'static> = SqlServerMigration {
        id: "001_notes",
        up: &["CREATE TABLE notes (id INT)"],
        down: &["DROP TABLE notes"],
    };
    const SECOND: SqlServerMigration<'static> = SqlServerMigration {
        id: "002_add_title",
        up: &["ALTER TABLE notes ADD title NVARCHAR(100) NULL"],
        down: &["ALTER TABLE notes DROP COLUMN title"],
    };

    #[test]
    fn history_requires_an_exact_prefix_and_contiguous_batches() {
        let plan = [FIRST, SECOND];
        let migrator = SqlServerMigrator::new("fixture", "dbo", "migrations", &plan).unwrap();
        let row = |index: usize, batch| {
            json!({
                "sequence": index + 1, "id": plan[index].id, "batch": batch,
                "definition": migrator.definitions[index],
            })
        };
        assert_eq!(
            migrator
                .verify_history(vec![row(0, 1), row(1, 2)])
                .unwrap()
                .len(),
            2
        );
        assert!(migrator.verify_history(vec![row(0, 1), row(1, 3)]).is_err());
        assert!(migrator.verify_history(vec![row(1, 1)]).is_err());
        let mut changed = row(0, 1);
        changed["definition"] = json!("changed SQL");
        assert!(migrator.verify_history(vec![changed]).is_err());
    }

    #[test]
    fn invalid_migration_plans_are_rejected_before_database_access() {
        assert!(SqlServerMigrator::new("master", "dbo", "migrations", &[FIRST]).is_err());
        assert!(SqlServerMigrator::new("fixture", "sys", "migrations", &[FIRST]).is_err());
        assert!(SqlServerMigrator::new("fixture", "dbo", "migrations", &[FIRST, FIRST]).is_err());
        let irreversible = SqlServerMigration { down: &[], ..FIRST };
        assert!(SqlServerMigrator::new("fixture", "dbo", "migrations", &[irreversible]).is_err());
    }
}
