use super::{Entry, EntryType, Storage};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    SqlitePool,
};
use std::{path::Path, time::Duration};

#[derive(Clone)]
pub(super) struct Database(SqlitePool);

impl Database {
    pub(super) async fn open(path: &Path) -> anyhow::Result<Self> {
        let mut file = std::fs::OpenOptions::new();
        file.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        drop(file.open(path)?);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .journal_mode(SqliteJournalMode::Wal)
                    .busy_timeout(Duration::from_secs(3)),
            )
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_telescope_entries (
            id TEXT PRIMARY KEY NOT NULL, created INTEGER NOT NULL, document TEXT NOT NULL
        )",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_telescope_entry_order
            ON rf_telescope_entries (created DESC, id DESC)",
        )
        .execute(&pool)
        .await?;
        Ok(Self(pool))
    }

    pub(super) async fn store(&self, storage: &Storage, entry: &Entry) -> anyhow::Result<()> {
        let encoded = serde_json::to_string(entry)?;
        anyhow::ensure!(encoded.len() <= 65_536, "Telescope entry exceeds 64 KiB");
        let mut transaction = self.0.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO rf_telescope_entries (id, created, document) VALUES (?, ?, ?)
            ON CONFLICT (id) DO UPDATE SET created = excluded.created, document = excluded.document")
            .bind(&entry.id).bind(entry.created_at.timestamp_micros()).bind(encoded)
            .execute(&mut *transaction).await?;
        sqlx::query(
            "DELETE FROM rf_telescope_entries WHERE created < ? OR id IN (
            SELECT id FROM rf_telescope_entries ORDER BY created DESC, id DESC LIMIT -1 OFFSET ?
        )",
        )
        .bind(storage.visible_since().timestamp_micros())
        .bind(storage.capacity as i64)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub(super) async fn page(
        &self,
        storage: &Storage,
        entry_type: Option<EntryType>,
        allowed: Option<&[EntryType]>,
        tag: Option<&str>,
        start: usize,
        limit: usize,
    ) -> anyhow::Result<(Vec<Entry>, usize)> {
        let kind = entry_type.map(serde_json::to_value).transpose()?;
        let kind = kind.as_ref().and_then(serde_json::Value::as_str);
        let allowed = allowed.map(serde_json::to_string).transpose()?;
        let cutoff = storage.visible_since().timestamp_micros();
        let mut transaction = self.0.begin().await?;
        let total: i64 = sqlx::query_scalar("SELECT count(*) FROM rf_telescope_entries
            WHERE created >= ? AND (? IS NULL OR json_extract(document, '$.entry_type') = ?)
            AND (? IS NULL OR json_extract(document, '$.entry_type') IN (SELECT value FROM json_each(?)))
            AND (? IS NULL OR EXISTS (SELECT 1 FROM json_each(document, '$.tags') WHERE value = ?))")
            .bind(cutoff).bind(kind).bind(kind).bind(allowed.as_deref()).bind(allowed.as_deref()).bind(tag).bind(tag)
            .fetch_one(&mut *transaction).await?;
        let start = start.min(i64::MAX as usize) as i64;
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT document FROM rf_telescope_entries
            WHERE created >= ? AND (? IS NULL OR json_extract(document, '$.entry_type') = ?)
            AND (? IS NULL OR json_extract(document, '$.entry_type') IN (SELECT value FROM json_each(?)))
            AND (? IS NULL OR EXISTS (SELECT 1 FROM json_each(document, '$.tags') WHERE value = ?))
            ORDER BY created DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(cutoff)
        .bind(kind)
        .bind(kind)
        .bind(allowed.as_deref())
        .bind(allowed.as_deref())
        .bind(tag)
        .bind(tag)
        .bind(limit.min(storage.capacity) as i64)
        .bind(start)
        .fetch_all(&mut *transaction)
        .await?;
        transaction.commit().await?;
        let entries = rows
            .iter()
            .map(|row| serde_json::from_str(row))
            .collect::<Result<_, _>>()?;
        Ok((entries, total as usize))
    }

    pub(super) async fn get(&self, storage: &Storage, id: &str) -> anyhow::Result<Option<Entry>> {
        let row = sqlx::query_scalar::<_, String>(
            "SELECT document FROM rf_telescope_entries
            WHERE id = ? AND created >= ?",
        )
        .bind(id)
        .bind(storage.visible_since().timestamp_micros())
        .fetch_optional(&self.0)
        .await?;
        Ok(row.as_deref().map(serde_json::from_str).transpose()?)
    }

    pub(super) async fn prune(&self, hours: i64) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM rf_telescope_entries WHERE created < ?")
            .bind(super::cutoff(hours).timestamp_micros())
            .execute(&self.0)
            .await?;
        Ok(())
    }

    pub(super) async fn clear(&self) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM rf_telescope_entries")
            .execute(&self.0)
            .await?;
        Ok(())
    }
}
