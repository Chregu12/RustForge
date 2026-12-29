#![cfg(feature = "mysql")]

use async_trait::async_trait;
use rf_orm::migrations::{Migration, MigrationError, MigrationResult, Migrator, SchemaContext};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};
use sqlx::mysql::MySqlConnectOptions;

const ENV: &str = "RF_ORM_TEST_MYSQL_URL";

#[derive(Clone, Copy)]
struct Create {
    name: &'static str,
    parent: Option<&'static str>,
    fail_up: bool,
    fail_down: bool,
}

impl Create {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            parent: None,
            fail_up: false,
            fail_down: false,
        }
    }
}

#[async_trait]
impl Migration for Create {
    fn name(&self) -> &str {
        self.name
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .create(self.name, |table| {
                table.id();
                table.string("label");
                if let Some(parent) = self.parent {
                    table.big_integer("parent_id").nullable();
                    table.foreign("parent_id").references("id").on(parent);
                }
            })
            .await
            .map_err(|err| MigrationError::SchemaError(err.to_string()))?;
        schema
            .table(self.name, |table| {
                table.boolean("enabled").default("true");
                table.index("label");
            })
            .await
            .map_err(|err| MigrationError::SchemaError(err.to_string()))?;
        let db = schema.connection();
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            format!("INSERT INTO {} (label) VALUES (?)", self.name),
            ["Grüße".into()],
        ))
        .await?;
        if self.fail_up {
            return Err(MigrationError::InvalidState(
                "intentional up failure".into(),
            ));
        }
        Ok(())
    }

    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .drop_if_exists(self.name)
            .await
            .map_err(|err| MigrationError::SchemaError(err.to_string()))?;
        if self.fail_down {
            return Err(MigrationError::InvalidState(
                "intentional down failure".into(),
            ));
        }
        Ok(())
    }
}

async fn connect(url: &str, timezone: &'static str) -> DatabaseConnection {
    let mut opts = ConnectOptions::new(url);
    opts.max_connections(2)
        .map_sqlx_mysql_opts(move |opts| opts.timezone(Some(timezone.to_owned())));
    Database::connect(opts).await.unwrap()
}

fn register(db: DatabaseConnection, migrations: &[Create]) -> Migrator {
    let mut migrator = Migrator::new(db);
    for migration in migrations {
        migrator.add_migration(Box::new(*migration));
    }
    migrator
}

async fn has_table(db: &DatabaseConnection, name: &str) -> bool {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::MySql,
            "SELECT table_name FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = ?",
            [name.into()],
        ))
        .await
        .unwrap();
    row.is_some()
}

async fn database_seconds(db: &DatabaseConnection) -> i64 {
    db.query_one_raw(Statement::from_string(
        DbBackend::MySql,
        "SELECT CAST(UNIX_TIMESTAMP() AS SIGNED) AS seconds",
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "seconds")
    .unwrap()
}

#[tokio::test]
#[ignore = "requires a disposable loopback MySQL database in RF_ORM_TEST_MYSQL_URL"]
async fn mysql_migration_history_and_ddl_required() {
    let url = std::env::var(ENV).expect("set RF_ORM_TEST_MYSQL_URL");
    let parsed: MySqlConnectOptions = url.parse().expect("valid dedicated MySQL fixture URL");
    if let Some(socket) = parsed.get_socket() {
        assert!(socket.is_absolute() && socket.exists());
    } else {
        assert_eq!(parsed.get_host(), "127.0.0.1");
    }
    assert_eq!(parsed.get_database(), Some("rustforge_test"));

    let first = Create::new("rf_mysql_migration_parent");
    let child = Create {
        parent: Some(first.name),
        ..Create::new("rf_mysql_migration_child")
    };
    let middle = Create::new("rf_mysql_migration_middle");
    let last = Create {
        parent: Some(child.name),
        ..Create::new("rf_mysql_migration_last")
    };
    let partial = Create::new("rf_mysql_migration_partial");
    let all = [first, child, middle, last, partial];

    let writer = connect(&url, "+05:30").await;
    assert!(!has_table(&writer, "migrations").await);
    for entry in all {
        assert!(!has_table(&writer, entry.name).await);
    }
    let started_at = database_seconds(&writer).await;
    let mut migrator = register(writer, &[first, child]);
    let initial = migrator.run().await.unwrap();
    assert!(initial.failed.is_empty(), "{:?}", initial.failed);
    assert_eq!(initial.batch, 1);
    assert_eq!(initial.successful, [first.name, child.name]);
    let row = migrator
        .connection()
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            format!("SELECT label FROM {} WHERE id = 1 AND enabled", first.name),
        ))
        .await
        .unwrap()
        .expect("auto-generated id, enabled default and bound UTF-8 data");
    assert_eq!(row.try_get::<String>("", "label").unwrap(), "Grüße");
    assert_eq!(migrator.run().await.unwrap().migrations_run, 0);

    migrator.add_migration(Box::new(middle));
    let batch = migrator.run().await.unwrap();
    assert_eq!(batch.batch, 2);
    assert_eq!(batch.successful, [middle.name]);
    migrator.add_migration(Box::new(last));
    let batch = migrator.run().await.unwrap();
    assert_eq!(batch.batch, 3);
    assert_eq!(batch.successful, [last.name]);
    let before = migrator.status().await.unwrap();
    let finished_at = database_seconds(migrator.connection()).await;
    migrator.connection().close_by_ref().await.unwrap();
    drop(migrator);

    let restarted = register(connect(&url, "-07:00").await, &all);
    let after = restarted.status().await.unwrap();
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(before.executed_at, after.executed_at);
        assert!((started_at..=finished_at).contains(&after.executed_at.unwrap().unix_timestamp()));
    }
    assert_eq!(
        after.iter().map(|record| record.batch).collect::<Vec<_>>(),
        [Some(1), Some(1), Some(2), Some(3), None]
    );

    let rejected = restarted.rollback_batch(1).await.unwrap();
    assert_eq!(rejected.failed[0].0, child.name);
    assert!(has_table(restarted.connection(), child.name).await);
    assert_eq!(restarted.status().await.unwrap()[1].batch, Some(1));
    assert_eq!(
        restarted.rollback_batch(2).await.unwrap().successful,
        [middle.name]
    );
    assert_eq!(
        restarted.rollback(Some(2)).await.unwrap().successful,
        [last.name, child.name, first.name]
    );
    for entry in all {
        assert!(!has_table(restarted.connection(), entry.name).await);
    }
    assert!(restarted
        .status()
        .await
        .unwrap()
        .iter()
        .all(|record| !record.executed));
    assert!(matches!(
        restarted.rollback(None).await,
        Err(MigrationError::NoMigrationsToRollback)
    ));
    drop(restarted);

    let mut recovery = register(
        connect(&url, "+00:00").await,
        &[
            first,
            Create {
                fail_up: true,
                ..partial
            },
            last,
        ],
    );
    let failed = recovery.run().await.unwrap();
    assert_eq!(failed.successful, [first.name]);
    assert_eq!(failed.failed[0].0, partial.name);
    assert!(failed.failed[0].1.contains("intentional up failure"));
    // The successful CREATE and ALTER outlive the callback error on MySQL.
    assert!(has_table(recovery.connection(), partial.name).await);
    assert!(!has_table(recovery.connection(), last.name).await);
    assert_eq!(recovery.status().await.unwrap()[1].batch, None);
    recovery
        .connection()
        .execute_unprepared(&format!("DROP TABLE {}", partial.name))
        .await
        .unwrap();
    drop(recovery);

    let partial_down = Create {
        fail_down: true,
        ..partial
    };
    recovery = register(connect(&url, "+00:00").await, &[first, partial_down]);
    assert_eq!(recovery.run().await.unwrap().successful, [partial.name]);
    let failed = recovery.rollback(None).await.unwrap();
    assert_eq!(failed.failed[0].0, partial.name);
    assert!(failed.failed[0].1.contains("intentional down failure"));
    assert!(!has_table(recovery.connection(), partial.name).await);
    assert_eq!(recovery.status().await.unwrap()[1].batch, Some(2));
    drop(recovery);

    let cleaned = register(connect(&url, "+00:00").await, &[first, partial]);
    assert_eq!(
        cleaned.rollback(Some(2)).await.unwrap().successful,
        [partial.name, first.name]
    );
    cleaned
        .connection()
        .execute_unprepared("DROP TABLE migrations")
        .await
        .unwrap();
}
