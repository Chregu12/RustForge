use std::time::Duration;

use sqlx::{QueryBuilder, Sqlite, SqlitePool, Transaction};

use super::{
    BindingKey, ConversationError, ConversationResult, ConverseError, InboundMessage, JobPhase,
    JobStatus, Principal, Uuid, WebhookReceipt,
};

const JOB_LEASE: i64 = 90;

pub(super) async fn initialize(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_threads (
            bot TEXT NOT NULL, connection TEXT NOT NULL, tenant TEXT NOT NULL,
            owner TEXT NOT NULL, thread_key TEXT NOT NULL,
            thread_id TEXT NOT NULL REFERENCES rf_ai_threads(id),
            PRIMARY KEY (bot, connection, tenant, owner, thread_key),
            UNIQUE (thread_id)
        )",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_jobs (
            seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE,
            bot TEXT NOT NULL, connection TEXT NOT NULL, tenant TEXT NOT NULL, owner TEXT NOT NULL,
            event_id TEXT NOT NULL, thread_id TEXT NOT NULL REFERENCES rf_ai_threads(id),
            destination TEXT NOT NULL, prompt TEXT NOT NULL, reply TEXT, last_error TEXT,
            phase TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0,
            next_run INTEGER NOT NULL DEFAULT (unixepoch()), token TEXT, lease_until INTEGER,
            UNIQUE (bot, connection, tenant, owner, event_id),
            CHECK (phase IN ('pending', 'ready', 'completed', 'failed')),
            CHECK ((token IS NULL) = (lease_until IS NULL)),
            CHECK (phase NOT IN ('ready', 'completed') OR reply IS NOT NULL)
        )",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_converse_inflight
         ON rf_converse_jobs (thread_id, seq) WHERE phase IN ('pending', 'ready')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_converse_ready
         ON rf_converse_jobs (bot, connection, next_run, seq) WHERE phase IN ('pending', 'ready')",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_subscriptions (
            bot TEXT NOT NULL, connection TEXT NOT NULL, tenant TEXT NOT NULL,
            owner TEXT NOT NULL, thread_key TEXT NOT NULL,
            PRIMARY KEY (bot, connection, tenant, owner, thread_key)
        )",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_job_attachments (
            job_id TEXT PRIMARY KEY REFERENCES rf_converse_jobs(id) ON DELETE CASCADE,
            ids TEXT NOT NULL
        )",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_job_native_files (
            job_id TEXT PRIMARY KEY REFERENCES rf_converse_jobs(id) ON DELETE CASCADE,
            ids TEXT NOT NULL
        )",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS rf_converse_release_attachments
         AFTER UPDATE OF phase ON rf_converse_jobs
         WHEN NEW.phase IN ('ready','completed','failed')
         BEGIN DELETE FROM rf_ai_attachment_pins WHERE job=NEW.id; END",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "CREATE TRIGGER IF NOT EXISTS rf_converse_delete_attachments
         AFTER DELETE ON rf_converse_jobs
         BEGIN DELETE FROM rf_ai_attachment_pins WHERE job=OLD.id; END",
    )
    .execute(&mut *tx)
    .await?;
    super::accounts::initialize(&mut tx).await?;
    super::debounce::initialize(&mut tx).await?;
    tx.commit().await
}

pub(super) async fn enqueue(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
) -> Result<WebhookReceipt, ConverseError> {
    enqueue_debounced(pool, route, event, 0).await
}

pub(super) async fn enqueue_debounced(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
    quiet: i64,
) -> Result<WebhookReceipt, ConverseError> {
    enqueue_with_policy(pool, route, event, false, quiet, EventAttachments::None)
        .await?
        .ok_or(ConverseError::Configuration)
}

pub(super) async fn enqueue_subscribed(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
    quiet: i64,
) -> Result<Option<WebhookReceipt>, ConverseError> {
    enqueue_with_policy(pool, route, event, true, quiet, EventAttachments::None).await
}

pub(super) async fn enqueue_with_attachments(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
    attachments: &[Uuid],
) -> Result<WebhookReceipt, ConverseError> {
    enqueue_with_policy(
        pool,
        route,
        event,
        false,
        0,
        EventAttachments::Staged(attachments),
    )
    .await?
    .ok_or(ConverseError::Configuration)
}

pub(super) async fn enqueue_native_files(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
    files: &[String],
    require_subscription: bool,
) -> Result<Option<WebhookReceipt>, ConverseError> {
    enqueue_with_policy(
        pool,
        route,
        event,
        require_subscription,
        0,
        EventAttachments::Platform(files),
    )
    .await
}

enum EventAttachments<'a> {
    None,
    Staged(&'a [Uuid]),
    Platform(&'a [String]),
}

async fn enqueue_with_policy(
    pool: &SqlitePool,
    route: &BindingKey,
    event: InboundMessage,
    require_subscription: bool,
    quiet: i64,
    assets: EventAttachments<'_>,
) -> Result<Option<WebhookReceipt>, ConverseError> {
    let (bot, connection) = route;
    let Principal { tenant, owner } = &event.principal;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if require_subscription {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM rf_converse_subscriptions
             WHERE bot=? AND connection=? AND tenant=? AND owner=? AND thread_key=?)",
        )
        .bind(bot)
        .bind(connection)
        .bind(tenant)
        .bind(owner)
        .bind(&event.thread_key)
        .fetch_one(&mut *tx)
        .await?;
        if !active {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM rf_converse_jobs
         WHERE bot = ? AND connection = ? AND tenant = ? AND owner = ? AND event_id = ?",
    )
    .bind(bot)
    .bind(connection)
    .bind(tenant)
    .bind(owner)
    .bind(event.event_id.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    let existing = match existing {
        Some(id) => Some(id),
        None => super::debounce::alias(&mut tx, route, &event).await?,
    };
    if let Some(id) = existing {
        tx.commit().await?;
        return Ok(Some(WebhookReceipt {
            id,
            duplicate: true,
        }));
    }
    let thread_id = thread_mapping(&mut tx, route, &event.principal, &event.thread_key, true)
        .await?
        .ok_or(ConverseError::Configuration)?;
    sqlx::query("UPDATE rf_ai_threads SET last_activity=unixepoch() WHERE id=?")
        .bind(&thread_id)
        .execute(&mut *tx)
        .await?;
    let attachments = match assets {
        EventAttachments::Staged(ids) => ids,
        _ => &[],
    };
    let mut total_bytes = 0i64;
    for attachment in attachments {
        let size = sqlx::query_scalar::<_, i64>(
            "SELECT length(body) FROM rf_ai_attachments
             WHERE id=? AND thread_id=? AND expires_at>unixepoch()",
        )
        .bind(attachment.to_string())
        .bind(&thread_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(ConversationError::NotFound)?;
        total_bytes += size;
    }
    if total_bytes > 4 * 1024 * 1024 {
        return Err(ConversationError::AttachmentLimit.into());
    }
    let destination = serde_json::to_string(&event.destination)?;
    if quiet > 0 {
        if let Some(id) =
            super::debounce::join(&mut tx, route, &event, &thread_id, &destination, quiet).await?
        {
            tx.commit().await?;
            return Ok(Some(WebhookReceipt {
                id,
                duplicate: false,
            }));
        }
    }
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO rf_converse_jobs (id, bot, connection, tenant, owner, event_id, thread_id, destination, prompt, next_run)
          VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, unixepoch()+?)",
    ).bind(&id).bind(bot).bind(connection).bind(tenant).bind(owner).bind(event.event_id).bind(&thread_id)
        .bind(destination).bind(event.prompt).bind(quiet).execute(&mut *tx).await?;
    for attachment in attachments {
        sqlx::query("INSERT INTO rf_ai_attachment_pins(attachment,job) VALUES (?,?)")
            .bind(attachment.to_string())
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    if !attachments.is_empty() {
        sqlx::query("INSERT INTO rf_converse_job_attachments(job_id,ids) VALUES (?,?)")
            .bind(&id)
            .bind(serde_json::to_string(attachments)?)
            .execute(&mut *tx)
            .await?;
    }
    if let EventAttachments::Platform(ids) = assets {
        sqlx::query("INSERT INTO rf_converse_job_native_files(job_id,ids) VALUES (?,?)")
            .bind(&id)
            .bind(serde_json::to_string(ids)?)
            .execute(&mut *tx)
            .await?;
    }
    if quiet > 0 {
        super::debounce::open(&mut tx, &thread_id, &id, quiet).await?;
    }
    tx.commit().await?;
    Ok(Some(WebhookReceipt {
        id,
        duplicate: false,
    }))
}

pub(super) async fn thread_mapping(
    tx: &mut Transaction<'_, Sqlite>,
    route: &BindingKey,
    principal: &Principal,
    key: &str,
    create: bool,
) -> Result<Option<String>, sqlx::Error> {
    let (bot, connection) = route;
    let Principal { tenant, owner } = principal;
    let thread: Option<String> = sqlx::query_scalar(
        "SELECT thread_id FROM rf_converse_threads
         WHERE bot = ? AND connection = ? AND tenant = ? AND owner = ? AND thread_key = ?",
    )
    .bind(bot)
    .bind(connection)
    .bind(tenant)
    .bind(owner)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    let thread_id = match thread {
        Some(id) => id,
        None if !create => return Ok(None),
        None => {
            let id = Uuid::new_v4().to_string();
            let namespace = format!("converse/{bot}/{connection}");
            sqlx::query(
                "INSERT INTO rf_ai_threads (id, namespace, owner, tenant, last_activity) VALUES (?, ?, ?, ?, unixepoch())",
            )
            .bind(&id)
            .bind(namespace)
            .bind(owner)
            .bind(tenant)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "INSERT INTO rf_converse_threads
                 (bot, connection, tenant, owner, thread_key, thread_id) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(bot)
            .bind(connection)
            .bind(tenant)
            .bind(owner)
            .bind(key)
            .bind(&id)
            .execute(&mut **tx)
            .await?;
            id
        }
    };
    Ok(Some(thread_id))
}

pub(super) struct Job {
    pub id: String,
    pub bot: String,
    pub connection: String,
    pub tenant: String,
    pub owner: String,
    pub thread_id: String,
    pub destination: String,
    pub prompt: String,
    pub reply: Option<String>,
    pub token: String,
    pub attempts: i64,
    pub attachment_json: Option<String>,
    pub native_file_json: Option<String>,
}

pub(super) async fn claim(
    pool: &SqlitePool,
    routes: impl ExactSizeIterator<Item = &BindingKey>,
) -> Result<Option<Job>, sqlx::Error> {
    if routes.len() == 0 {
        return Ok(None);
    }
    let token = Uuid::new_v4().to_string();
    let mut query = QueryBuilder::<Sqlite>::new("WITH active_routes (bot, connection) AS (");
    query.push_values(routes, |mut tuple, (bot, connection)| {
        tuple.push_bind(bot).push_bind(connection);
    });
    query.push(")
        UPDATE rf_converse_jobs SET token = ").push_bind(&token).push(", lease_until = unixepoch() + ")
        .push_bind(JOB_LEASE).push(", attempts = attempts + 1
        WHERE seq = (
            SELECT job.seq FROM rf_converse_jobs AS job
            JOIN active_routes AS routes ON routes.bot = job.bot AND routes.connection = job.connection
            WHERE job.phase IN ('pending', 'ready')
                AND job.next_run <= unixepoch()
                AND (job.token IS NULL OR job.lease_until <= unixepoch())
                AND NOT EXISTS (
                    SELECT 1 FROM rf_converse_jobs AS earlier
                    WHERE earlier.thread_id = job.thread_id AND earlier.seq < job.seq
                        AND earlier.phase IN ('pending', 'ready')
                )
            ORDER BY job.seq LIMIT 1
        )
        RETURNING id, bot, connection, tenant, owner, thread_id, destination, prompt, reply, attempts,
            (SELECT ids FROM rf_converse_job_attachments WHERE job_id=rf_converse_jobs.id),
            (SELECT ids FROM rf_converse_job_native_files WHERE job_id=rf_converse_jobs.id)");
    let row = query
        .build_query_as::<(
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            i64,
            Option<String>,
            Option<String>,
        )>()
        .fetch_optional(pool)
        .await?;
    Ok(row.map(
        |(
            id,
            bot,
            connection,
            tenant,
            owner,
            thread_id,
            destination,
            prompt,
            reply,
            attempts,
            attachment_json,
            native_file_json,
        )| {
            Job {
                id,
                bot,
                connection,
                tenant,
                owner,
                thread_id,
                destination,
                prompt,
                reply,
                token,
                attempts,
                attachment_json,
                native_file_json,
            }
        },
    ))
}

pub(in crate::conversation) async fn save_reply(
    tx: &mut Transaction<'_, Sqlite>,
    id: &str,
    token: &str,
    reply: &str,
) -> ConversationResult<()> {
    let result = sqlx::query(
        "UPDATE rf_converse_jobs
         SET phase = 'ready', reply = ?, last_error = NULL, attempts = 0,
             next_run = unixepoch(), token = NULL, lease_until = NULL
         WHERE id = ? AND token = ? AND lease_until > unixepoch() AND phase = 'pending'",
    )
    .bind(reply)
    .bind(id)
    .bind(token)
    .execute(&mut **tx)
    .await?;
    if result.rows_affected() != 1 {
        return Err(ConversationError::StaleTurn);
    }
    Ok(())
}

pub(super) async fn complete(pool: &SqlitePool, job: &Job) -> Result<(), ConverseError> {
    let result = sqlx::query(
        "UPDATE rf_converse_jobs
         SET phase = 'completed', token = NULL, lease_until = NULL, last_error = NULL
         WHERE id = ? AND token = ? AND lease_until > unixepoch() AND phase = 'ready'",
    )
    .bind(&job.id)
    .bind(&job.token)
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(ConverseError::LostLease);
    }
    Ok(())
}

pub(super) async fn fail(
    pool: &SqlitePool,
    job: &Job,
    stage: &str,
    exhausted: bool,
    delay: Duration,
) -> Result<(), ConverseError> {
    let delay_seconds = delay.as_secs() + u64::from(delay.subsec_nanos() != 0);
    let result = sqlx::query(
        "UPDATE rf_converse_jobs SET phase = CASE WHEN ? THEN 'failed' ELSE phase END,
         last_error = ?, next_run = unixepoch() + ?, token = NULL, lease_until = NULL
         WHERE id = ? AND token = ? AND lease_until > unixepoch()",
    )
    .bind(exhausted)
    .bind(stage)
    .bind(delay_seconds as i64)
    .bind(&job.id)
    .bind(&job.token)
    .execute(pool)
    .await?;
    if result.rows_affected() != 1 {
        return Err(ConverseError::LostLease);
    }
    Ok(())
}

pub(super) async fn status(
    pool: &SqlitePool,
    route: &BindingKey,
    principal: &Principal,
    id: Uuid,
) -> Result<Option<JobStatus>, sqlx::Error> {
    let row = sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
        "SELECT phase, reply, last_error FROM rf_converse_jobs
         WHERE id = ? AND bot = ? AND connection = ? AND tenant = ? AND owner = ?",
    )
    .bind(id.to_string())
    .bind(&route.0)
    .bind(&route.1)
    .bind(&principal.tenant)
    .bind(&principal.owner)
    .fetch_optional(pool)
    .await?;
    row.map(|(phase, reply, error)| {
        let phase = match phase.as_str() {
            "pending" => JobPhase::Pending,
            "ready" => JobPhase::Ready,
            "completed" => JobPhase::Completed,
            "failed" => JobPhase::Failed,
            _ => {
                return Err(sqlx::Error::Protocol(
                    "invalid conversation job phase".into(),
                ))
            }
        };
        Ok(JobStatus {
            id: id.to_string(),
            phase,
            reply,
            error,
        })
    })
    .transpose()
}
