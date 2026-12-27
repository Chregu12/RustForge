use async_trait::async_trait;
use rf_orm::migrations::{Migration, MigrationError, MigrationResult, Migrator, SchemaContext};
#[cfg(feature = "sqlite")]
use sea_orm::SqlxSqliteConnector;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};
use sqlx::postgres::PgConnectOptions;
#[cfg(feature = "sqlite")]
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
#[cfg(feature = "sqlite")]
use std::path::PathBuf;
use std::{
    net::IpAddr,
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const PG_ENV: &str = "RF_ORM_MIGRATIONS_TEST_PG_URL";

enum Fixture {
    Postgres {
        url: String,
        schema: String,
    },
    #[cfg(feature = "sqlite")]
    Sqlite {
        directory: PathBuf,
    },
}

impl Fixture {
    async fn new(backend: DbBackend) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("migration_test_{}_{stamp}_{sequence}", std::process::id());
        match backend {
            DbBackend::Postgres => {
                let url = std::env::var(PG_ENV).expect("set RF_ORM_MIGRATIONS_TEST_PG_URL");
                let options: PgConnectOptions =
                    url.parse().expect("valid PostgreSQL connection URL");
                assert!(options.get_socket().map_or_else(
                    || options
                        .get_host()
                        .parse::<IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback()),
                    |socket| socket.is_absolute() && socket.is_dir(),
                ));
                let admin = Database::connect(&url).await.unwrap();
                admin
                    .execute_unprepared(&format!("CREATE SCHEMA {name}"))
                    .await
                    .unwrap();
                admin.close().await.unwrap();
                Self::Postgres { url, schema: name }
            }
            #[cfg(feature = "sqlite")]
            DbBackend::Sqlite => {
                let directory = std::env::temp_dir().join(name);
                std::fs::create_dir(&directory).unwrap();
                Self::Sqlite { directory }
            }
            _ => panic!("unsupported migration history test backend"),
        }
    }

    async fn connect(&self) -> DatabaseConnection {
        match self {
            Self::Postgres { url, schema } => {
                let mut options = ConnectOptions::new(url);
                options
                    .set_schema_search_path(schema.clone())
                    .max_connections(1);
                Database::connect(options).await.unwrap()
            }
            #[cfg(feature = "sqlite")]
            Self::Sqlite { directory } => {
                let options = SqliteConnectOptions::new()
                    .filename(directory.join("migrations.sqlite"))
                    .create_if_missing(true);
                let pool = SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(options)
                    .await
                    .unwrap();
                SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
            }
        }
    }

    async fn close(&self) {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite { .. } => {}
            Self::Postgres { url, schema } => {
                let admin = Database::connect(url).await.unwrap();
                admin
                    .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
                    .await
                    .unwrap();
                admin.close().await.unwrap();
            }
        }
    }
}

#[cfg(feature = "sqlite")]
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Self::Sqlite { directory } = self {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

#[derive(Clone, Copy)]
struct Create<'a> {
    name: &'a str,
    parent: Option<&'a str>,
    fail_up: bool,
    fail_down: bool,
}

impl<'a> Create<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            name,
            parent: None,
            fail_up: false,
            fail_down: false,
        }
    }
}

#[async_trait]
impl Migration for Create<'static> {
    fn name(&self) -> &str {
        self.name
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .create(self.name, |table| {
                table.id();
                table.string("value");
                table.jsonb("details").nullable();
                table.datetime("observed_at").nullable();
                if let Some(parent) = self.parent {
                    table.big_integer("parent_id").nullable();
                    table.foreign("parent_id").references("id").on(parent);
                }
            })
            .await
            .map_err(|e| MigrationError::SchemaError(e.to_string()))?;
        schema
            .table(self.name, |table| {
                table.boolean("enabled").default("true");
                table.index("value");
            })
            .await
            .map_err(|e| MigrationError::SchemaError(e.to_string()))?;
        schema
            .connection()
            .execute_unprepared(&format!(
                "INSERT INTO {} (value) VALUES ('initial')",
                self.name
            ))
            .await?;
        if self.fail_up {
            return Err(MigrationError::InvalidState(
                "intentional up failure".to_owned(),
            ));
        }
        Ok(())
    }

    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .drop(self.name)
            .await
            .map_err(|e| MigrationError::SchemaError(e.to_string()))?;
        if self.fail_down {
            return Err(MigrationError::InvalidState(
                "intentional down failure".to_owned(),
            ));
        }
        Ok(())
    }
}

fn register(db: DatabaseConnection, migrations: &[Create<'static>]) -> Migrator {
    let mut migrator = Migrator::new(db);
    for migration in migrations {
        migrator.add_migration(Box::new(*migration));
    }
    migrator
}

async fn table_exists(db: &impl ConnectionTrait, name: &str) -> bool {
    let backend = db.get_database_backend();
    let sql = match backend {
        DbBackend::Postgres => "SELECT count(*) AS n FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = $1",
        _ => "SELECT count(*) AS n FROM sqlite_master WHERE type = 'table' AND name = ?",
    };
    let count: i64 = db
        .query_one_raw(Statement::from_sql_and_values(backend, sql, [name.into()]))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap();
    count == 1
}

async fn value(db: &impl ConnectionTrait, table: &str) -> String {
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT value FROM {table} WHERE id = 1 AND enabled"),
        ))
        .await
        .unwrap()
        .expect("database-assigned id and default enabled value");
    row.try_get("", "value").unwrap()
}

async fn batches_survive_reopen(backend: DbBackend) {
    let fixture = Fixture::new(backend).await;
    let a = Create::new("first_table");
    let b = Create {
        parent: Some(a.name),
        ..Create::new("second_table")
    };
    let c = Create::new("middle_table");
    let d = Create {
        parent: Some(b.name),
        ..Create::new("latest_table")
    };

    let mut migrator = register(fixture.connect().await, &[a, b]);
    let first = migrator.run().await.unwrap();
    assert_eq!(first.batch, 1);
    assert_eq!(first.successful, [a.name, b.name]);
    assert_eq!(value(migrator.connection(), a.name).await, "initial");
    migrator.add_migration(Box::new(c));
    assert_eq!(migrator.run().await.unwrap().batch, 2);
    migrator.add_migration(Box::new(d));
    assert_eq!(migrator.run().await.unwrap().batch, 3);
    assert_eq!(
        migrator.rollback_batch(2).await.unwrap().successful,
        [c.name]
    );
    assert!(!table_exists(migrator.connection(), c.name).await);
    assert!(table_exists(migrator.connection(), d.name).await);
    // Read history written by versions that used the database's timestamp
    // default rather than binding an application timestamp.
    migrator.connection().execute_unprepared(
        "UPDATE migrations SET executed_at = '2001-01-01 03:04:05' WHERE migration = 'first_table'"
    ).await.unwrap();
    let before = migrator.status().await.unwrap();
    assert_eq!(
        before.iter().map(|record| record.batch).collect::<Vec<_>>(),
        [Some(1), Some(1), None, Some(3)]
    );
    assert_eq!(
        before[0].executed_at,
        Some(time::macros::datetime!(2001-01-01 03:04:05 UTC))
    );
    let serialized = serde_json::to_value(&before[0]).unwrap();
    assert_eq!(serialized["executed_at"], "2001-01-01T03:04:05Z");
    let mut legacy_record = serialized;
    legacy_record["executed_at"] = "2001-01-01T03:04:05+00:00".into();
    let legacy_status: rf_orm::migrations::MigrationStatus =
        serde_json::from_value(legacy_record).unwrap();
    assert_eq!(legacy_status.executed_at, before[0].executed_at);
    drop(migrator);

    let incomplete = register(fixture.connect().await, &[d]);
    assert!(matches!(
        incomplete.rollback(Some(2)).await,
        Err(MigrationError::NotFound(_))
    ));
    assert!(table_exists(incomplete.connection(), d.name).await);
    drop(incomplete);

    let reopened = register(fixture.connect().await, &[a, b, c, d]);
    assert_eq!(
        reopened.status().await.unwrap()[0].executed_at,
        before[0].executed_at
    );
    let rolled_back = reopened.rollback(Some(2)).await.unwrap();
    assert_eq!(rolled_back.batch, 3);
    assert_eq!(rolled_back.successful, [d.name, b.name, a.name]);
    for table in [a.name, b.name, c.name, d.name] {
        assert!(!table_exists(reopened.connection(), table).await);
    }
    let rerun = reopened.run().await.unwrap();
    assert_eq!(rerun.batch, 1);
    assert_eq!(rerun.successful, [a.name, b.name, c.name, d.name]);
    assert_eq!(reopened.rollback(Some(0)).await.unwrap().migrations_run, 0);
    assert_eq!(
        reopened
            .rollback(Some(usize::MAX))
            .await
            .unwrap()
            .migrations_run,
        4
    );
    assert!(matches!(
        reopened.rollback(None).await,
        Err(MigrationError::NoMigrationsToRollback)
    ));
    drop(reopened);
    fixture.close().await;
}

enum HistoryFault {
    RejectInsert,
    IgnoreInsert,
    RejectDelete,
}

async fn inject_history_fault(db: &DatabaseConnection, fault: HistoryFault) -> &'static str {
    let (name, event, condition, pg_body, sqlite_body) = match fault {
        HistoryFault::IgnoreInsert => (
            "ignore_history_insert",
            "INSERT",
            "NEW.migration = 'second_table'",
            "RETURN NULL",
            "RAISE(IGNORE)",
        ),
        HistoryFault::RejectInsert => (
            "reject_history_insert",
            "INSERT",
            "NEW.migration = 'second_table'",
            "RAISE EXCEPTION 'intentional history failure'",
            "RAISE(ABORT, 'intentional history failure')",
        ),
        HistoryFault::RejectDelete => (
            "reject_history_delete",
            "DELETE",
            "OLD.migration = 'last_table'",
            "RAISE EXCEPTION 'intentional history failure'",
            "RAISE(ABORT, 'intentional history failure')",
        ),
    };
    let sql = match db.get_database_backend() {
        DbBackend::Postgres => format!(
            "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN {pg_body}; END; $$;
             CREATE TRIGGER {name} BEFORE {event} ON migrations
             FOR EACH ROW WHEN ({condition}) EXECUTE FUNCTION {name}()"
        ),
        _ => format!(
            "CREATE TRIGGER {name} BEFORE {event} ON migrations
             WHEN {condition} BEGIN SELECT {sqlite_body}; END"
        ),
    };
    db.execute_unprepared(&sql).await.unwrap();
    name
}

async fn allow_history_changes(db: &DatabaseConnection, trigger: &str) {
    let on = if db.get_database_backend() == DbBackend::Postgres {
        " ON migrations"
    } else {
        ""
    };
    db.execute_unprepared(&format!("DROP TRIGGER {trigger}{on}"))
        .await
        .unwrap();
}

async fn failures_are_retryable(backend: DbBackend) {
    let fixture = Fixture::new(backend).await;
    let a = Create::new("first_table");
    let b = Create::new("second_table");
    let c = Create::new("last_table");
    let fails_up = Create { fail_up: true, ..b };
    let fails_down = Create {
        fail_down: true,
        ..c
    };

    let first = register(fixture.connect().await, &[a, fails_up, c]);
    let failed = first.run().await.unwrap();
    assert_eq!(failed.successful, [a.name]);
    assert_eq!(failed.failed[0].0, b.name);
    assert!(failed.failed[0].1.contains("intentional up failure"));
    assert!(!table_exists(first.connection(), b.name).await);
    assert!(!table_exists(first.connection(), c.name).await);
    drop(first);

    let retry = register(fixture.connect().await, &[a, b, fails_down]);
    assert_eq!(retry.status().await.unwrap()[0].batch, Some(1));
    for (fault, message) in [
        (HistoryFault::RejectInsert, "intentional history failure"),
        (HistoryFault::IgnoreInsert, "Could not record migration"),
    ] {
        let trigger = inject_history_fault(retry.connection(), fault).await;
        let failed = retry.run().await.unwrap();
        assert_eq!(failed.migrations_run, 0);
        assert_eq!(failed.failed[0].0, b.name);
        assert!(failed.failed[0].1.contains(message));
        assert!(!table_exists(retry.connection(), b.name).await);
        assert!(!table_exists(retry.connection(), c.name).await);
        allow_history_changes(retry.connection(), trigger).await;
    }

    let second = retry.run().await.unwrap();
    assert_eq!(second.batch, 2);
    assert_eq!(second.successful, [b.name, c.name]);
    let down = retry.rollback(None).await.unwrap();
    assert_eq!(down.migrations_run, 0);
    assert_eq!(down.failed[0].0, c.name);
    assert!(down.failed[0].1.contains("intentional down failure"));
    assert_eq!(value(retry.connection(), c.name).await, "initial");
    drop(retry);

    let rollback = register(fixture.connect().await, &[a, b, c]);
    let trigger = inject_history_fault(rollback.connection(), HistoryFault::RejectDelete).await;
    let down = rollback.rollback_batch(2).await.unwrap();
    assert_eq!(down.failed[0].0, c.name);
    assert!(down.failed[0].1.contains("intentional history failure"));
    assert_eq!(value(rollback.connection(), c.name).await, "initial");
    assert_eq!(rollback.status().await.unwrap()[2].batch, Some(2));
    assert!(matches!(
        rollback.fresh().await,
        Err(MigrationError::ExecutionFailed { .. })
    ));
    allow_history_changes(rollback.connection(), trigger).await;
    assert_eq!(
        rollback.rollback_batch(2).await.unwrap().successful,
        [c.name, b.name]
    );
    assert_eq!(rollback.run().await.unwrap().successful, [b.name, c.name]);
    rollback.connection().execute_unprepared(
        "CREATE TABLE untracked (id INTEGER PRIMARY KEY); UPDATE first_table SET value = 'original'"
    ).await.unwrap();
    drop(rollback);

    let refresh = register(fixture.connect().await, &[a, fails_up, c]);
    assert!(matches!(
        refresh.fresh().await,
        Err(MigrationError::ExecutionFailed { .. })
    ));
    assert_eq!(value(refresh.connection(), a.name).await, "original");
    assert_eq!(refresh.status().await.unwrap()[2].batch, Some(2));
    drop(refresh);
    let healthy = register(fixture.connect().await, &[a, b, c]);
    assert_eq!(
        healthy.fresh().await.unwrap().successful,
        [a.name, b.name, c.name]
    );
    assert_eq!(value(healthy.connection(), a.name).await, "initial");
    assert!(table_exists(healthy.connection(), "untracked").await);
    drop(healthy);
    fixture.close().await;
}

async fn concurrent_install(backend: DbBackend) {
    let fixture = Fixture::new(backend).await;
    let a = Create::new("first_table");
    let first = register(fixture.connect().await, &[a]);
    let second = register(fixture.connect().await, &[a]);
    let (first_result, second_result) = tokio::join!(first.run(), second.run());
    let results = [first_result.unwrap(), second_result.unwrap()];
    assert!(results.iter().all(|result| result.is_successful()));
    assert_eq!(
        results
            .iter()
            .map(|result| result.migrations_run)
            .sum::<usize>(),
        1
    );
    assert_eq!(value(first.connection(), a.name).await, "initial");
    assert_eq!(second.status().await.unwrap()[0].batch, Some(1));
    drop(first);
    drop(second);

    let duplicate = register(fixture.connect().await, &[a, Create::new("new_table"), a]);
    assert!(
        matches!(duplicate.run().await, Err(MigrationError::InvalidState(message)) if message.contains("Duplicate migration name"))
    );
    assert!(!table_exists(duplicate.connection(), "new_table").await);
    drop(duplicate);
    fixture.close().await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_migration_batches_survive_reopen_and_rollback() {
    batches_survive_reopen(DbBackend::Sqlite).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_migration_failures_rollback_changes_and_allow_retry() {
    failures_are_retryable(DbBackend::Sqlite).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_concurrent_migrators_initialize_and_apply_once() {
    concurrent_install(DbBackend::Sqlite).await;
}

#[tokio::test]
#[ignore = "requires RF_ORM_MIGRATIONS_TEST_PG_URL on disposable loopback PostgreSQL"]
async fn postgres_migration_batches_survive_reopen_and_rollback() {
    batches_survive_reopen(DbBackend::Postgres).await;
}

#[tokio::test]
#[ignore = "requires RF_ORM_MIGRATIONS_TEST_PG_URL on disposable loopback PostgreSQL"]
async fn postgres_migration_failures_rollback_changes_and_allow_retry() {
    failures_are_retryable(DbBackend::Postgres).await;
}

#[tokio::test]
#[ignore = "requires RF_ORM_MIGRATIONS_TEST_PG_URL on disposable loopback PostgreSQL"]
async fn postgres_concurrent_migrators_initialize_and_apply_once() {
    concurrent_install(DbBackend::Postgres).await;
}
