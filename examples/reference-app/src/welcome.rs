//! Persist the welcome job beside its user. Only the in-memory development
//! database needs an in-process queue, since a second pool cannot open it.
use crate::config;
use rf::{
    data::sea_orm::{
        ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
    },
    Mail, DB,
};
use rf_mail::{Encryption, SmtpConfig, SmtpMailer};
use rf_queue::{
    drivers::database::{get_migration_sql, get_reservation_migration_sql, DatabaseQueue},
    Job, Jobs, MemoryQueue, Queue, QueueError, Worker,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};
use tracing::warn;

const NAME: &str = "reference-welcome";
const DEFAULT_FROM: &str = "noreply@rustforge.local";

#[derive(Clone, Copy)]
pub enum Welcome {
    Disabled,
    Memory,
    Database,
}

impl Welcome {
    pub fn configure(settings: &config::Config) -> anyhow::Result<Self> {
        let from = config::optional_env("MAIL_FROM")?;
        let encryption = config::optional_env("SMTP_ENCRYPTION")?;
        let ca_file = config::optional_env("SMTP_CA_FILE")?;
        match config::optional_env("SMTP_HOST")? {
            Some(host) => {
                let encryption = match encryption.as_deref() {
                    Some("tls") => Some(Encryption::Tls),
                    Some("starttls") => Some(Encryption::StartTls),
                    Some(_) => anyhow::bail!("SMTP_ENCRYPTION must be tls or starttls"),
                    None => None,
                };
                let default_port = match encryption {
                    Some(Encryption::StartTls) => 587,
                    _ => 465,
                };
                let port = config::env_port("SMTP_PORT", default_port)?;
                anyhow::ensure!(port != 0, "SMTP_PORT must be nonzero");
                let encryption =
                    encryption.unwrap_or_else(|| SmtpMailer::encryption_for_port(port));
                let smtp = SmtpConfig {
                    host,
                    port,
                    username: config::optional_env("SMTP_USER")?
                        .ok_or_else(|| anyhow::anyhow!("SMTP_HOST requires SMTP_USER"))?,
                    password: config::secret("SMTP_PASS")?
                        .ok_or_else(|| anyhow::anyhow!("SMTP_HOST requires SMTP_PASS"))?,
                    from_address: from
                        .ok_or_else(|| anyhow::anyhow!("SMTP_HOST requires MAIL_FROM"))?,
                    from_name: None,
                };
                rf_mail::Address::new(&smtp.from_address)
                    .validate()
                    .map_err(|_| anyhow::anyhow!("Invalid MAIL_FROM mailbox"))?;
                let transport = if let Some(ca_file) = ca_file {
                    let pem = std::fs::read(ca_file)
                        .map_err(|_| anyhow::anyhow!("Could not read SMTP_CA_FILE"))?;
                    SmtpMailer::with_private_roots(smtp, encryption, &pem).map_err(|_| {
                        anyhow::anyhow!("Could not configure SMTP with SMTP_CA_FILE")
                    })?
                } else {
                    SmtpMailer::with_encryption(smtp, encryption)
                        .map_err(|_| anyhow::anyhow!("Could not configure SMTP transport"))?
                };
                Mail::use_smtp_transport(transport);
            }
            None if encryption.is_some() || ca_file.is_some() => {
                anyhow::bail!("SMTP_ENCRYPTION and SMTP_CA_FILE require SMTP_HOST");
            }
            None if settings.production => return Ok(Self::Disabled),
            None => {
                if let Some(mailbox) = config::optional_env("MAIL_MAILBOX")? {
                    Mail::mailbox(mailbox);
                }
            }
        }
        Ok(
            if matches!(settings.database_url.as_str(), ":memory:" | "default") {
                Self::Memory
            } else {
                Self::Database
            },
        )
    }

    /// Called under the app's schema lock. Do not silently convert an
    /// existing legacy queue while its consumers may still be active.
    pub fn migrate(self, postgres: bool) -> Result<(), String> {
        if !matches!(self, Self::Database) {
            return Ok(());
        }
        let lookup = if postgres {
            "SELECT count(*) AS n FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='jobs'"
        } else {
            "SELECT count(*) AS n FROM sqlite_master WHERE type='table' AND name='jobs'"
        };
        if DB::select(lookup, &[])?[0]["n"] == 0 {
            DB::statement(get_migration_sql(if postgres {
                "postgres"
            } else {
                "sqlite"
            }))?;
            DB::statement(get_reservation_migration_sql())?;
        }
        DB::select("SELECT id, queue, payload, attempts, reserved_at, available_at, created_at, reservation_token, reservation_expires_at_ms FROM jobs LIMIT 0", &[])
            .map_err(|_| "Welcome mail requires the jobs schema with reservation leases".to_owned())?;
        DB::select(
            "SELECT id, connection, queue, payload, exception, failed_at FROM failed_jobs LIMIT 0",
            &[],
        )
        .map_err(|_| "Welcome mail requires the failed_jobs schema".to_owned())?;
        Ok(())
    }

    pub fn enqueue(self, user_id: i64) -> Result<(), String> {
        let job = WelcomeMail::new(user_id);
        match self {
            Self::Disabled => Ok(()),
            Self::Memory => Jobs::dispatch_after_commit(job)
                .map(drop)
                .map_err(|e| e.to_string()),
            Self::Database => Jobs::dispatch_in_transaction(job)
                .map(drop)
                .map_err(|e| e.to_string()),
        }
    }

    pub async fn start(self, database: &str, postgres: bool) -> anyhow::Result<Option<MailWorker>> {
        let (queue, connection): (Arc<dyn Queue>, _) = match self {
            Self::Disabled => return Ok(None),
            Self::Memory => {
                let queue = Arc::new(MemoryQueue::new());
                Jobs::set_queue(queue.clone());
                (queue, None)
            }
            Self::Database => {
                let connection = job_connection(database, postgres)
                    .await
                    .map_err(|_| anyhow::anyhow!("Could not open the welcome queue database"))?;
                let queue = DatabaseQueue::new(connection.clone(), NAME.to_owned())
                    .with_reservation_timeout(Duration::from_secs(90))?;
                (Arc::new(queue), Some(connection))
            }
        };
        let from = config::optional_env("MAIL_FROM")?.unwrap_or_else(|| DEFAULT_FROM.to_owned());
        Ok(Some(MailWorker::start(queue, connection, from)))
    }
}

async fn job_connection(database: &str, postgres: bool) -> anyhow::Result<DatabaseConnection> {
    if postgres {
        let mut options = ConnectOptions::new(database);
        options
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .sqlx_logging(false)
            .map_sqlx_postgres_opts(|options| options.options([("statement_timeout", "5s")]));
        return Ok(Database::connect(options).await?);
    }
    #[cfg(not(feature = "sqlite"))]
    anyhow::bail!("This build requires a PostgreSQL DATABASE_URL");
    #[cfg(feature = "sqlite")]
    {
        use rf::data::sea_orm::{
            sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
            SqlxSqliteConnector,
        };
        // Use the native path directly, including spaces and literal '%' characters.
        let options = SqliteConnectOptions::new()
            .filename(database)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await?;
        Ok(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool))
    }
}

pub struct MailWorker {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MailWorker {
    fn start(queue: Arc<dyn Queue>, connection: Option<DatabaseConnection>, from: String) -> Self {
        let (stop, mut stopping) = watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                let connection = connection.clone();
                let from = from.clone();
                let worker = Worker::new(queue.clone())
                    .queues(vec![NAME.to_owned()])
                    .handle::<WelcomeMail>(move |job| {
                        let connection = connection.clone();
                        let from = from.clone();
                        Box::pin(async move { job.deliver(connection.as_ref(), from).await })
                    });
                let result = worker
                    .start_until(async {
                        let _ = stopping.wait_for(|stop| *stop).await;
                    })
                    .await;
                match result {
                    Ok(()) => return,
                    Err(error) => {
                        warn!(category = ?error.kind(), "Welcome worker will retry after a queue error")
                    }
                }
                // A database outage must not permanently disable delivery.
                tokio::select! {
                    _ = stopping.wait_for(|stop| *stop) => return,
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });
        Self { stop, task }
    }

    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.stop.send_replace(true);
        self.task.await?;
        Ok(())
    }
}

// Persist the account ID and an opaque delivery ID. Never persist credentials or the recipient address
// in the job payload or in failed-job diagnostics.
#[derive(Serialize, Deserialize)]
struct WelcomeMail {
    user_id: i64,
    // Already queued pre-upgrade jobs have no delivery key.
    #[serde(default)]
    delivery_key: Option<uuid::Uuid>,
}

impl WelcomeMail {
    fn new(user_id: i64) -> Self {
        Self {
            user_id,
            delivery_key: Some(uuid::Uuid::new_v4()),
        }
    }

    async fn recipient(
        &self,
        connection: Option<&DatabaseConnection>,
    ) -> Result<Option<String>, QueueError> {
        if let Some(connection) = connection {
            let backend = connection.get_database_backend();
            let sql = if backend == DatabaseBackend::Postgres {
                "SELECT email FROM users WHERE id = $1"
            } else {
                "SELECT email FROM users WHERE id = ?"
            };
            return connection
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    sql,
                    [self.user_id.into()],
                ))
                .await
                .map_err(|_| QueueError::JobFailed("User lookup failed".into()))?
                .map(|row| {
                    row.try_get::<String>("", "email")
                        .map_err(|_| QueueError::JobFailed("Invalid recipient".into()))
                })
                .transpose();
        }

        // The in-memory application's single SQLite database is owned by DB.
        let id = self.user_id;
        tokio::task::spawn_blocking(move || {
            let rows = DB::select("SELECT email FROM users WHERE id = ?", &[id.into()])
                .map_err(|_| QueueError::JobFailed("User lookup failed".into()))?;
            rows.first()
                .map(|row| {
                    row["email"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| QueueError::JobFailed("Invalid recipient".into()))
                })
                .transpose()
        })
        .await
        .map_err(|_| QueueError::WorkerError("Recipient lookup task failed".into()))?
    }

    async fn deliver(
        &self,
        connection: Option<&DatabaseConnection>,
        from: String,
    ) -> Result<(), QueueError> {
        let Some(to) = self.recipient(connection).await? else {
            // A deleted account no longer needs a welcome message.
            return Ok(());
        };
        let message = Message { to, from };
        match self.delivery_key {
            Some(key) => Mail::send_async_with_key(message, &format!("welcome-{key}")).await,
            None => Mail::send_async(message).await,
        }
        .map_err(|_| QueueError::JobFailed("Welcome delivery failed".into()))
    }
}

#[async_trait::async_trait]
impl Job for WelcomeMail {
    async fn handle(&self) -> Result<(), QueueError> {
        Err(QueueError::WorkerError(
            "Welcome delivery requires a configured worker".into(),
        ))
    }

    fn job_type(&self) -> &'static str {
        "send_welcome"
    }
    fn queue(&self) -> &str {
        NAME
    }
    fn backoff(&self) -> Vec<u64> {
        vec![5, 30, 120]
    }
}

struct Message {
    to: String,
    from: String,
}

impl rf_mail::Mailable for Message {
    fn build(&self) -> rf_mail::MailBuilder {
        rf_mail::MailBuilder::new()
            .from(rf_mail::Address::new(&self.from))
            .to(rf_mail::Address::new(&self.to))
            .subject("Welcome to RustForge")
            .text("Thanks for joining the RustForge reference app.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf::data::sea_orm::TransactionTrait;
    #[cfg(feature = "sqlite")]
    use std::path::PathBuf;

    #[test]
    fn job_replay_retains_delivery_key_and_accepts_old_payloads() {
        let job = WelcomeMail::new(5);
        let saved = serde_json::to_vec(&job).unwrap();
        let restored: WelcomeMail = serde_json::from_slice(&saved).unwrap();
        assert!(restored.delivery_key.is_some());
        assert_eq!(job.delivery_key, restored.delivery_key);
        assert_ne!(job.delivery_key, WelcomeMail::new(5).delivery_key);
        let previous: WelcomeMail = serde_json::from_str(r#"{"user_id":5}"#).unwrap();
        assert!(previous.delivery_key.is_none());
    }

    #[cfg(feature = "sqlite")]
    struct Scratch(PathBuf);

    #[cfg(feature = "sqlite")]
    impl Scratch {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("rf welcome %22 {}", rf_logging::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    #[cfg(feature = "sqlite")]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_worker_reads_committed_recipient_from_its_own_pool() {
        let work = Scratch::new();
        let path = work.0.join("accounts %25.sqlite3");
        let path = path.to_str().unwrap();
        // Create the file through the application's other SQLite client.
        std::thread::spawn({
            let path = path.to_owned();
            move || {
                DB::connection(&path).unwrap();
                crate::run_migrations(false, Welcome::Database).unwrap();
                DB::insert(
                    "INSERT INTO users (email, password_hash) VALUES (?, ?)",
                    &["welcome@example.test".into(), "synthetic".into()],
                )
                .unwrap()
            }
        })
        .join()
        .unwrap();
        let worker = job_connection(path, false).await.unwrap();
        let job = WelcomeMail::new(1);
        assert_eq!(
            job.recipient(Some(&worker)).await.unwrap().as_deref(),
            Some("welcome@example.test")
        );
        assert_eq!(
            WelcomeMail::new(2).recipient(Some(&worker)).await.unwrap(),
            None
        );
        worker.close().await.unwrap();
        tokio::task::spawn_blocking(|| DB::connection(":memory:").unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_PG_TEST_URL with a disposable local PostgreSQL"]
    async fn postgres_welcome_lookup_is_bounded_during_schema_lock_required() {
        let url = std::env::var("RF_PG_TEST_URL").expect("provide an isolated PostgreSQL");
        let parsed = url
            .parse::<rf::data::sea_orm::sqlx::postgres::PgConnectOptions>()
            .expect("invalid PostgreSQL test URL");
        assert_eq!(
            parsed.get_host(),
            "127.0.0.1",
            "use a loopback test database"
        );
        assert!(
            parsed.get_socket().is_none(),
            "expected a loopback TCP connection"
        );
        let admin = Database::connect(&url).await.unwrap();
        let schema = format!("rf_welcome_{}", rf_logging::Uuid::new_v4().simple());
        admin
            .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        // Each pool gets the same explicit search path but a different session.
        let app_options = format!(
            "{url}{}options=-c%20search_path%3D{schema}",
            if url.contains('?') { "&" } else { "?" }
        );
        let holder = Database::connect(app_options.clone()).await.unwrap();
        holder
            .execute_unprepared("CREATE TABLE users (id BIGINT PRIMARY KEY, email TEXT NOT NULL)")
            .await
            .unwrap();
        holder
            .execute_unprepared("INSERT INTO users VALUES (1, 'pg-welcome@example.test')")
            .await
            .unwrap();

        let worker = job_connection(&app_options, true).await.unwrap();
        let mail = WelcomeMail::new(1);
        assert_eq!(
            mail.recipient(Some(&worker)).await.unwrap().as_deref(),
            Some("pg-welcome@example.test")
        );
        let transaction = holder.begin().await.unwrap();
        transaction
            .execute_unprepared("LOCK TABLE users IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let outcome =
            tokio::time::timeout(Duration::from_secs(8), mail.recipient(Some(&worker))).await;
        transaction.rollback().await.unwrap();
        assert!(
            matches!(outcome, Ok(Err(QueueError::JobFailed(message))) if message == "User lookup failed")
        );
        assert!(mail.recipient(Some(&worker)).await.unwrap().is_some());
        worker.close().await.unwrap();
        holder.close().await.unwrap();
        admin
            .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}
