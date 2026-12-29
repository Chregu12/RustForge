use async_trait::async_trait;
use rf_orm::migrations::{Migration, MigrationError, MigrationResult, Migrator, SchemaContext};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn unique_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("rf_migrations_{}_{nanos}", std::process::id())
}

struct TableMigration {
    table: &'static str,
    fail_up: bool,
    fail_down: bool,
}

impl TableMigration {
    fn new(table: &'static str) -> Self {
        Self {
            table,
            fail_up: false,
            fail_down: false,
        }
    }
}

#[async_trait]
impl Migration for TableMigration {
    fn name(&self) -> &str {
        self.table
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .create(self.table, |blueprint| {
                blueprint.id();
            })
            .await
            .map_err(|error| MigrationError::SchemaError(error.to_string()))?;
        if self.fail_up {
            // A second SQL operation fails after the first actually ran.
            schema
                .create(self.table, |blueprint| {
                    blueprint.id();
                })
                .await
                .map_err(|error| MigrationError::SchemaError(error.to_string()))?;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(())
    }

    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .drop(self.table)
            .await
            .map_err(|error| MigrationError::SchemaError(error.to_string()))?;
        if self.fail_down {
            return Err(MigrationError::SchemaError(
                "failure after dropping table".into(),
            ));
        }
        Ok(())
    }
}

async fn table_exists(db: &DatabaseConnection, table: &str) -> bool {
    let backend = db.get_database_backend();
    let sql = match backend {
        DbBackend::Sqlite => "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
        DbBackend::Postgres => {
            "SELECT tablename FROM pg_tables WHERE schemaname = current_schema() AND tablename = $1"
        }
        _ => unreachable!("migration test needs SQLite or PostgreSQL"),
    };
    db.query_one_raw(Statement::from_sql_and_values(backend, sql, [table.into()]))
        .await
        .unwrap()
        .is_some()
}

async fn exercise_atomicity(connect: impl AsyncFn() -> DatabaseConnection) {
    // SeaORM's mock feature removes Clone from DatabaseConnection in the
    // full workspace. Open independent pools for the observer and each runner.
    let db = connect().await;
    // Independent pools must coordinate a simultaneous first run, including
    // creating the ledger. A conflicting CREATE TABLE detects a duplicate run.
    let mut first = Migrator::new(connect().await);
    let mut second = Migrator::new(connect().await);
    first.add_migration(Box::new(TableMigration::new("rf_atomic_kept")));
    second.add_migration(Box::new(TableMigration::new("rf_atomic_kept")));
    let (a, b) = tokio::join!(first.run(), second.run());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.is_successful() && b.is_successful());
    assert_eq!(a.migrations_run + b.migrations_run, 1);
    assert_eq!(first.status().await.unwrap()[0].batch, Some(1));

    let mut migrator = Migrator::new(connect().await);
    migrator.add_migration(Box::new(TableMigration {
        fail_down: true,
        ..TableMigration::new("rf_atomic_kept")
    }));
    migrator.add_migration(Box::new(TableMigration::new("rf_atomic_prefix")));
    migrator.add_migration(Box::new(TableMigration {
        fail_up: true,
        ..TableMigration::new("rf_atomic_partial")
    }));
    let report = migrator.run().await.unwrap();
    assert_eq!(report.migrations_run, 1);
    assert_eq!(report.failed[0].0, "rf_atomic_partial");
    assert!(table_exists(&db, "rf_atomic_prefix").await);
    assert!(!table_exists(&db, "rf_atomic_partial").await);
    assert!(!migrator.status().await.unwrap()[2].executed);

    // The failure happens after the schema operation, during ledger recording.
    let backend = db.get_database_backend();
    match backend {
        DbBackend::Sqlite => db
            .execute_unprepared(
                "CREATE TRIGGER deny_atomic_ledger BEFORE INSERT ON migrations
             WHEN NEW.migration = 'rf_atomic_unrecorded'
             BEGIN SELECT RAISE(ABORT, 'ledger insert rejected'); END;",
            )
            .await
            .unwrap(),
        DbBackend::Postgres => db
            .execute_unprepared(
                "ALTER TABLE migrations ADD CONSTRAINT deny_atomic_ledger
             CHECK (migration <> 'rf_atomic_unrecorded')",
            )
            .await
            .unwrap(),
        _ => unreachable!("migration test needs SQLite or PostgreSQL"),
    };
    let mut ledger_failure = Migrator::new(connect().await);
    ledger_failure.add_migration(Box::new(TableMigration::new("rf_atomic_unrecorded")));
    let report = ledger_failure.run().await.unwrap();
    assert_eq!(report.failed[0].0, "rf_atomic_unrecorded");
    assert!(!table_exists(&db, "rf_atomic_unrecorded").await);

    // Fresh rolls back its full operation, even after an earlier down succeeded.
    assert!(migrator.fresh().await.is_err());
    assert!(table_exists(&db, "rf_atomic_prefix").await);
    assert!(table_exists(&db, "rf_atomic_kept").await);
    assert!(migrator.status().await.unwrap()[1].executed);

    let report = migrator.rollback(Some(2)).await.unwrap();
    assert_eq!(report.successful, ["rf_atomic_prefix"]);
    assert_eq!(report.failed[0].0, "rf_atomic_kept");
    assert!(!table_exists(&db, "rf_atomic_prefix").await);
    assert!(table_exists(&db, "rf_atomic_kept").await);
    let status = migrator.status().await.unwrap();
    assert!(status[0].executed);
    assert!(!status[1].executed);

    let mut ledger_delete = Migrator::new(connect().await);
    ledger_delete.add_migration(Box::new(TableMigration::new("rf_atomic_delete_denied")));
    let batch = ledger_delete.run_checked().await.unwrap().batch;
    let deny_delete = match backend {
        DbBackend::Sqlite => {
            "CREATE TRIGGER deny_atomic_delete BEFORE DELETE ON migrations
             WHEN OLD.migration = 'rf_atomic_delete_denied'
             BEGIN SELECT RAISE(ABORT, 'ledger delete rejected'); END;"
        }
        DbBackend::Postgres => {
            "CREATE FUNCTION deny_atomic_delete() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RAISE EXCEPTION 'ledger delete rejected'; END;
             $$;
             CREATE TRIGGER deny_atomic_delete BEFORE DELETE ON migrations FOR EACH ROW
             WHEN (OLD.migration = 'rf_atomic_delete_denied') EXECUTE FUNCTION deny_atomic_delete();"
        }
        _ => unreachable!("migration test needs SQLite or PostgreSQL"),
    };
    db.execute_unprepared(deny_delete).await.unwrap();
    let report = ledger_delete.rollback_batch(batch).await.unwrap();
    assert_eq!(report.failed[0].0, "rf_atomic_delete_denied");
    assert!(ledger_delete.status().await.unwrap()[0].executed);
    assert!(table_exists(&db, "rf_atomic_delete_denied").await);

    for runner in [&first, &second, &migrator, &ledger_failure, &ledger_delete] {
        runner.connection().close_by_ref().await.unwrap();
    }
    db.close().await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_migrations_are_atomic_and_serialized() {
    use sea_orm::SqlxSqliteConnector;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("test migrations Zürich.sqlite");
    exercise_atomicity(async || {
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
    })
    .await;
    directory.close().unwrap();
}

#[tokio::test]
#[ignore = "requires RF_PG_MIGRATION_TEST_URL for an isolated PostgreSQL test database"]
async fn postgres_migrations_are_atomic_and_serialized() {
    let url = std::env::var("RF_PG_MIGRATION_TEST_URL").expect("set RF_PG_MIGRATION_TEST_URL");
    let admin = Database::connect(&url).await.unwrap();
    let schema = unique_name();
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema.clone());
    exercise_atomicity(async || Database::connect(options.clone()).await.unwrap()).await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn table_migration_builders_round_trip_on_the_pinned_connection() {
    use rf_orm::migrations::{add_columns_migration, create_table_migration};

    let db = Database::connect("sqlite::memory:").await.unwrap();
    let mut migrator = Migrator::new(db.clone());
    migrator.add_migration(create_table_migration("rf_table_builder", |table| {
        table.id();
    }));
    assert_eq!(migrator.run_checked().await.unwrap().migrations_run, 1);
    migrator.add_migration(add_columns_migration(
        "add_label",
        "rf_table_builder",
        &["label"],
        |table| {
            table.string("label").nullable();
        },
    ));

    assert_eq!(migrator.run_checked().await.unwrap().migrations_run, 1);
    db.execute_unprepared("INSERT INTO rf_table_builder (label) VALUES ('kept')")
        .await
        .unwrap();
    assert_eq!(migrator.rollback(Some(1)).await.unwrap().migrations_run, 1);
    assert!(db
        .execute_unprepared("SELECT label FROM rf_table_builder")
        .await
        .is_err());
    assert!(db
        .execute_unprepared("SELECT id FROM rf_table_builder")
        .await
        .is_ok());
    assert_eq!(migrator.rollback(Some(1)).await.unwrap().migrations_run, 1);
    assert!(!table_exists(&db, "rf_table_builder").await);
}
