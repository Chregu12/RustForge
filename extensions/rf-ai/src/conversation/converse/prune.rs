//! Application-scheduled pruning of completed and inactive Converse threads.

use std::time::Duration;

use super::{Converse, ConverseError, Principal};

impl Converse {
    /// Remove up to `limit` inactive threads for an authorized platform
    /// principal. Pending work, reserved turns and unresolved approvals keep
    /// their thread. The caller starts subsequent batches or schedules pruning.
    pub async fn prune_inactive_threads(
        &self,
        bot: &str,
        connection: &str,
        principal: &Principal,
        inactive: Duration,
        limit: u16,
    ) -> Result<usize, ConverseError> {
        let seconds = i64::try_from(inactive.as_secs())
            .ok()
            .filter(|seconds| *seconds > 0 && inactive.subsec_nanos() == 0)
            .ok_or(ConverseError::Configuration)?;
        if !(1..=1000).contains(&limit)
            || principal.tenant.trim().is_empty()
            || principal.owner.trim().is_empty()
            || !self.bindings.contains_key(&(bot.into(), connection.into()))
        {
            return Err(ConverseError::Configuration);
        }
        let mut tx = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        let threads: Vec<(String, String)> = sqlx::query_as(
            "SELECT t.id,mapping.thread_key FROM rf_converse_threads mapping
             JOIN rf_ai_threads t ON t.id=mapping.thread_id
             WHERE mapping.bot=? AND mapping.connection=? AND mapping.tenant=? AND mapping.owner=?
               AND t.last_activity <= unixepoch() - ?
               AND (t.lease_token IS NULL OR t.lease_until<=unixepoch())
               AND NOT EXISTS (SELECT 1 FROM rf_converse_jobs j
                 WHERE j.thread_id=t.id AND j.phase IN ('pending','ready'))
               AND NOT EXISTS (SELECT 1 FROM rf_ai_tool_approvals a
                 WHERE a.thread_id=t.id AND a.phase IN ('pending','executing','ready'))
             ORDER BY t.last_activity,t.id LIMIT ?",
        )
        .bind(bot)
        .bind(connection)
        .bind(&principal.tenant)
        .bind(&principal.owner)
        .bind(seconds)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
        for (id, key) in &threads {
            sqlx::query("DELETE FROM rf_converse_debounce WHERE thread_id=?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM rf_converse_debounce_events WHERE job_id IN
                   (SELECT id FROM rf_converse_jobs WHERE thread_id=?)",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM rf_converse_jobs WHERE thread_id=?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM rf_converse_threads WHERE thread_id=?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM rf_converse_subscriptions
                 WHERE bot=? AND connection=? AND tenant=? AND owner=? AND thread_key=?",
            )
            .bind(bot)
            .bind(connection)
            .bind(&principal.tenant)
            .bind(&principal.owner)
            .bind(key)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM rf_ai_threads WHERE id=?")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(threads.len())
    }
}
