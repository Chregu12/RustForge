//! Durable per-thread debounce windows and exact webhook replay aliases.

use std::time::Duration;

use sqlx::{Sqlite, Transaction};

use super::{BindingKey, Converse, ConverseError, InboundMessage};

pub(super) async fn initialize(tx: &mut Transaction<'_, Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_debounce (
            thread_id TEXT PRIMARY KEY REFERENCES rf_ai_threads(id),
            job_id TEXT NOT NULL REFERENCES rf_converse_jobs(id),
            cutoff INTEGER NOT NULL, events INTEGER NOT NULL
        )",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_debounce_events (
            bot TEXT NOT NULL, connection TEXT NOT NULL, tenant TEXT NOT NULL,
            owner TEXT NOT NULL, event_id TEXT NOT NULL,
            job_id TEXT NOT NULL REFERENCES rf_converse_jobs(id),
            PRIMARY KEY (bot, connection, tenant, owner, event_id)
        )",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

impl Converse {
    /// Group consecutive ordinary webhooks from a thread into one model turn.
    /// The quiet time may be 1 to 30 whole seconds; each batch is bounded by
    /// 20 events, 32 KiB of prompt text and four quiet intervals from arrival.
    pub fn debounce(
        mut self,
        bot: &str,
        connection: &str,
        quiet: Duration,
    ) -> Result<Self, ConverseError> {
        let key = (bot.to_owned(), connection.to_owned());
        let seconds = i64::try_from(quiet.as_secs())
            .ok()
            .filter(|seconds| (1..=30).contains(seconds) && quiet.subsec_nanos() == 0)
            .ok_or(ConverseError::Configuration)?;
        if !self.bindings.contains_key(&key) {
            return Err(ConverseError::Configuration);
        }
        self.debounce.insert(key, seconds);
        Ok(self)
    }

    pub(super) fn quiet_time(&self, route: &BindingKey) -> i64 {
        self.debounce.get(route).copied().unwrap_or_default()
    }
}

pub(super) async fn alias(
    tx: &mut Transaction<'_, Sqlite>,
    route: &BindingKey,
    event: &InboundMessage,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT job_id FROM rf_converse_debounce_events
         WHERE bot=? AND connection=? AND tenant=? AND owner=? AND event_id=?",
    )
    .bind(&route.0)
    .bind(&route.1)
    .bind(&event.principal.tenant)
    .bind(&event.principal.owner)
    .bind(&event.event_id)
    .fetch_optional(&mut **tx)
    .await
}

pub(super) async fn join(
    tx: &mut Transaction<'_, Sqlite>,
    route: &BindingKey,
    event: &InboundMessage,
    thread: &str,
    destination: &str,
    quiet: i64,
) -> Result<Option<String>, sqlx::Error> {
    let joined: Option<String> = sqlx::query_scalar(
        "UPDATE rf_converse_jobs AS current
         SET prompt=prompt || char(10) || char(10) || ?, destination=?,
             next_run=min(
                 unixepoch()+?,
                 (SELECT cutoff FROM rf_converse_debounce WHERE thread_id=?)
             )
         WHERE id=(SELECT job_id FROM rf_converse_debounce WHERE thread_id=? AND events<20)
           AND phase='pending' AND attempts=0 AND token IS NULL AND next_run>unixepoch()
           AND length(CAST(prompt AS BLOB)) + 2 + ? <= 32768
           AND NOT EXISTS (
               SELECT 1 FROM rf_converse_jobs AS later
               WHERE later.thread_id=current.thread_id AND later.seq>current.seq
           )
         RETURNING id",
    )
    .bind(&event.prompt)
    .bind(destination)
    .bind(quiet)
    .bind(thread)
    .bind(thread)
    .bind(event.prompt.len() as i64)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(id) = &joined {
        sqlx::query(
            "UPDATE rf_converse_debounce SET events=events+1 WHERE thread_id=? AND job_id=?",
        )
        .bind(thread)
        .bind(id)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO rf_converse_debounce_events(bot,connection,tenant,owner,event_id,job_id)
             VALUES (?,?,?,?,?,?)",
        )
        .bind(&route.0)
        .bind(&route.1)
        .bind(&event.principal.tenant)
        .bind(&event.principal.owner)
        .bind(&event.event_id)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(joined)
}

pub(super) async fn open(
    tx: &mut Transaction<'_, Sqlite>,
    thread: &str,
    job: &str,
    quiet: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rf_converse_debounce (thread_id,job_id,cutoff,events)
         VALUES (?,?,unixepoch()+?,1)
         ON CONFLICT (thread_id) DO UPDATE SET
             job_id=excluded.job_id, cutoff=excluded.cutoff, events=excluded.events",
    )
    .bind(thread)
    .bind(job)
    .bind(quiet * 4)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
