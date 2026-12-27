//! Durable model-key reconciliation using the same database transaction as the source write.

use std::{future::Future, time::Duration};

use rf_orm::DB;
use serde_json::json;

use crate::{
    orm_integration::{OrmSearchHelper, SearchableOrmModel},
    Result, SearchDriver, SearchError,
};

/// A durable source-local queue for one model index on SQLite or PostgreSQL.
#[derive(Debug, Clone)]
pub struct ScoutOutbox {
    source: String,
    index: &'static str,
    lease_seconds: i64,
    retry_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainOutcome {
    Idle,
    Indexed { key: String },
    Superseded { key: String },
}

#[derive(Debug)]
struct Claim {
    key: String,
    revision: i64,
    token: String,
}

fn database(error: String) -> SearchError {
    SearchError::ConnectionError(error)
}

impl ScoutOutbox {
    /// Initialize the outbox on a registered named source connection.
    pub async fn open<M: SearchableOrmModel>(source: impl Into<String>) -> Result<Self> {
        let source = source.into();
        DB::using(&source, || async {
            if !matches!(DB::driver_name(), "sqlite" | "pgsql") {
                return Err("Scout outbox requires SQLite or PostgreSQL".into());
            }
            DB::statement(
                "CREATE TABLE IF NOT EXISTS rf_scout_outbox (
                    index_name TEXT NOT NULL, model_key TEXT NOT NULL,
                    revision BIGINT NOT NULL, available_at BIGINT NOT NULL,
                    lease_until BIGINT NOT NULL, claim_token TEXT,
                    PRIMARY KEY (index_name, model_key)
                )",
            )?;
            DB::statement(
                "CREATE INDEX IF NOT EXISTS rf_scout_outbox_ready
                 ON rf_scout_outbox(index_name, available_at, lease_until, model_key)",
            )?;
            Ok(())
        })
        .await
        .map_err(database)?;
        Ok(Self {
            source,
            index: M::index_name(),
            lease_seconds: 60,
            retry_seconds: 5,
        })
    }

    /// Configure the stale-worker lease and retry delay.
    pub fn with_timings(mut self, lease: Duration, retry: Duration) -> Result<Self> {
        let whole_seconds = |value: Duration| {
            i64::try_from(value.as_secs())
                .ok()
                .filter(|seconds| (1..=86_400).contains(seconds) && value.subsec_nanos() == 0)
                .ok_or_else(|| {
                    SearchError::ConfigError("use whole outbox seconds from 1 to 86400".into())
                })
        };
        self.lease_seconds = whole_seconds(lease)?;
        self.retry_seconds = whole_seconds(retry)?;
        Ok(self)
    }

    /// Record the affected model key inside its source transaction. Repeated
    /// writes coalesce, and a write during indexing marks the key dirty again.
    pub fn record(&self, key: &str) -> Result<()> {
        if DB::connection_name() != self.source || DB::transaction_level() == 0 {
            return Err(SearchError::ConfigError(
                "record the Scout key inside the named source transaction".into(),
            ));
        }
        if key.is_empty() || key.len() > 1024 {
            return Err(SearchError::InvalidQuery(
                "invalid Scout outbox model key".into(),
            ));
        }
        DB::update(
            "INSERT INTO rf_scout_outbox(index_name, model_key, revision, available_at, lease_until)
             VALUES (?, ?, 1, 0, 0)
             ON CONFLICT (index_name, model_key) DO UPDATE SET
                 revision=rf_scout_outbox.revision+1, available_at=0",
            &[json!(self.index), json!(key)],
        )
        .map_err(database)?;
        Ok(())
    }

    /// Commit a source mutation and its affected key together. Inside a
    /// facade transaction, use a savepoint and leave commit to the caller.
    pub async fn mutate<T, F, W>(&self, write: W) -> Result<T>
    where
        W: FnOnce() -> F,
        F: Future<Output = std::result::Result<(T, String), String>>,
    {
        if DB::connection_name() != self.source {
            return Err(SearchError::ConfigError(
                "wrong Scout outbox source connection".into(),
            ));
        }
        let operation = || async {
            let (result, key) = write().await?;
            self.record(&key).map_err(|error| error.to_string())?;
            Ok(result)
        };
        if DB::transaction_level() == 0 {
            DB::transaction(operation).await.map_err(database)
        } else {
            DB::savepoint(operation).await.map_err(database)
        }
    }

    /// Claim and reconcile one model. The loader runs in the named source
    /// scope and must read the latest committed state from its primary.
    pub async fn drain_once<D, M, F, L>(&self, driver: &D, load: L) -> Result<DrainOutcome>
    where
        D: SearchDriver,
        M: SearchableOrmModel,
        L: FnOnce(String) -> F,
        F: Future<Output = Result<Option<M>>>,
    {
        if M::index_name() != self.index || DB::transaction_level() != 0 {
            return Err(SearchError::ConfigError(
                "drain the matching Scout index outside a source transaction".into(),
            ));
        }
        let Some(claim) = self.claim().await? else {
            return Ok(DrainOutcome::Idle);
        };
        // The database lease outlasts normal indexing. A timeout or worker
        // crash leaves an idempotent reconciliation available for the next claim.
        let deadline = Duration::from_millis(self.lease_seconds as u64 * 800);
        let apply = tokio::time::timeout(deadline, async {
            let model = DB::using(&self.source, || async { Ok(load(claim.key.clone()).await) })
                .await
                .map_err(database)??;
            match model {
                Some(model) if model.search_id() == claim.key => {
                    OrmSearchHelper::sync_model(driver, &model).await
                }
                Some(_) => Err(SearchError::IndexError(
                    "Scout loader returned a different model key".into(),
                )),
                None => OrmSearchHelper::remove_from_index::<D, M>(driver, &claim.key).await,
            }
        })
        .await
        .unwrap_or_else(|_| {
            Err(SearchError::IndexError(
                "Scout outbox reconciliation timed out".into(),
            ))
        });

        if let Err(error) = apply {
            self.release(&claim, self.retry_seconds).await?;
            return Err(error);
        }
        let acknowledged = DB::using(&self.source, || async {
            DB::delete(
                "DELETE FROM rf_scout_outbox WHERE index_name=? AND model_key=? AND revision=? AND claim_token=?",
                &[json!(self.index), json!(claim.key), json!(claim.revision), json!(claim.token)],
            )
        })
        .await
        .map_err(database)?;
        if acknowledged == 0 {
            self.release(&claim, 0).await?;
            return Ok(DrainOutcome::Superseded { key: claim.key });
        }
        Ok(DrainOutcome::Indexed { key: claim.key })
    }

    async fn claim(&self) -> Result<Option<Claim>> {
        let row = DB::using(&self.source, || async {
            let now = now()?;
            let token = if DB::driver_name() == "pgsql" {
                "gen_random_uuid()::text"
            } else {
                "lower(hex(randomblob(16)))"
            };
            let sql = format!(
                "UPDATE rf_scout_outbox SET lease_until=?, claim_token={token}
                 WHERE index_name=? AND model_key=(
                    SELECT model_key FROM rf_scout_outbox
                    WHERE index_name=? AND available_at<=? AND lease_until<=?
                    ORDER BY available_at,model_key LIMIT 1
                 ) AND available_at<=? AND lease_until<=?
                 RETURNING model_key,revision,claim_token"
            );
            DB::select_from_write_connection(
                &sql,
                &[
                    json!(now + self.lease_seconds * 1000),
                    json!(self.index),
                    json!(self.index),
                    json!(now),
                    json!(now),
                    json!(now),
                    json!(now),
                ],
            )
            .map(|rows| rows.into_iter().next())
        })
        .await
        .map_err(database)?;
        row.map(|row| {
            let invalid = || SearchError::SerializationError("invalid Scout outbox claim".into());
            Ok(Claim {
                key: row["model_key"].as_str().ok_or_else(invalid)?.to_owned(),
                revision: row["revision"].as_i64().ok_or_else(invalid)?,
                token: row["claim_token"].as_str().ok_or_else(invalid)?.to_owned(),
            })
        })
        .transpose()
    }

    async fn release(&self, claim: &Claim, retry: i64) -> Result<()> {
        DB::using(&self.source, || async {
            let available = now()? + retry * 1000;
            DB::update(
                "UPDATE rf_scout_outbox SET lease_until=0, claim_token=NULL,
                 available_at=CASE WHEN revision=? THEN ? ELSE available_at END
                 WHERE index_name=? AND model_key=? AND claim_token=?",
                &[
                    json!(claim.revision),
                    json!(available),
                    json!(self.index),
                    json!(claim.key),
                    json!(claim.token),
                ],
            )?;
            Ok(())
        })
        .await
        .map_err(database)
    }
}

fn now() -> std::result::Result<i64, String> {
    let query = if DB::driver_name() == "pgsql" {
        "SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint AS outbox_now"
    } else {
        "SELECT CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) AS outbox_now"
    };
    DB::select_from_write_connection(query, &[])?
        .into_iter()
        .next()
        .and_then(|row| row["outbox_now"].as_i64())
        .ok_or_else(|| "source database clock is unavailable".into())
}
