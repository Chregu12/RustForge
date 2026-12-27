use async_trait::async_trait;
use rf_orm::migrations::{
    Migration, MigrationError, MigrationResult, Migrator, SchemaContext, WipeTarget,
};
#[cfg(feature = "sqlite")]
use sea_orm::SqlxSqliteConnector;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement,
};
use std::time::{SystemTime, UNIX_EPOCH};

struct CreateArticles;

#[async_trait]
impl Migration for CreateArticles {
    fn name(&self) -> &str {
        "create_articles"
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        schema
            .create("articles", |table| {
                table.id();
                table.string("title");
            })
            .await
            .map_err(|error| MigrationError::SchemaError(error.to_string()))?;
        Ok(())
    }

    async fn down(&self, _schema: &SchemaContext) -> MigrationResult<()> {
        Err(MigrationError::InvalidState(
            "down must not be called by wipe".into(),
        ))
    }
}

fn migrator(db: DatabaseConnection) -> Migrator {
    let mut migrator = Migrator::new(db);
    migrator.add_migration(Box::new(CreateArticles));
    migrator
}

async fn statement(db: &impl ConnectionTrait, sql: &str) {
    db.execute_unprepared(sql).await.unwrap();
}

async fn count(db: &impl ConnectionTrait, table: &str) -> Result<i64, sea_orm::DbErr> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT COUNT(*) AS n FROM {table}"),
    ))
    .await?
    .expect("COUNT result")
    .try_get("", "n")
}

async fn exercise(migrator: &Migrator, wrong: WipeTarget<'_>, target: WipeTarget<'_>) {
    let db = migrator.connection();
    migrator.run().await.unwrap();
    let (parent, child) = if db.get_database_backend() == DbBackend::MySql {
        ("`a odd```", "`b child`")
    } else {
        ("\"a odd\"\"\"", "\"b child\"")
    };
    statement(
        db,
        &format!("CREATE TABLE {parent} (id INTEGER PRIMARY KEY)"),
    )
    .await;
    statement(
        db,
        &format!(
            "CREATE TABLE {child} (parent INTEGER, FOREIGN KEY (parent) REFERENCES {parent}(id))"
        ),
    )
    .await;
    statement(db, &format!("INSERT INTO {parent} VALUES (42)")).await;
    statement(db, &format!("INSERT INTO {child} VALUES (42)")).await;

    assert!(migrator.wipe_and_migrate(wrong).await.is_err());
    assert_eq!(count(db, parent).await.unwrap(), 1);
    assert_eq!(count(db, "migrations").await.unwrap(), 1);

    if db.get_database_backend() != DbBackend::MySql {
        let failure = migrator
            .wipe_migrate_and_seed(target, async |schema| {
                statement(
                    schema.connection(),
                    "INSERT INTO articles (title) VALUES ('lost')",
                )
                .await;
                statement(
                    schema.connection(),
                    "CREATE TABLE seed_artifact (id INTEGER)",
                )
                .await;
                Err(MigrationError::InvalidState("Seeder failed".into()))
            })
            .await;
        assert!(failure.is_err());
        assert_eq!(count(db, parent).await.unwrap(), 1);
        assert_eq!(count(db, child).await.unwrap(), 1);
        assert_eq!(count(db, "articles").await.unwrap(), 0);
        assert_eq!(count(db, "migrations").await.unwrap(), 1);
        assert!(count(db, "seed_artifact").await.is_err());
    }

    let result = migrator
        .wipe_migrate_and_seed(target, async |schema| {
            statement(
                schema.connection(),
                "INSERT INTO articles (title) VALUES ('seeded')",
            )
            .await;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(result.batch, 1);
    assert_eq!(result.successful, ["create_articles"]);
    assert!(count(db, parent).await.is_err());
    assert!(count(db, child).await.is_err());
    assert_eq!(count(db, "articles").await.unwrap(), 1);
    assert_eq!(count(db, "migrations").await.unwrap(), 1);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_file_wipe_is_scoped_and_atomic() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("Daten Zürich.sqlite");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    let db = SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    statement(&db, "ATTACH DATABASE ':memory:' AS other").await;
    statement(&db, "CREATE TABLE other.keep_me (id INTEGER)").await;
    statement(&db, "INSERT INTO other.keep_me VALUES (7)").await;
    statement(
        &db,
        "CREATE VIRTUAL TABLE search_cache USING fts5(contents)",
    )
    .await;
    let migrator = migrator(db);
    exercise(
        &migrator,
        WipeTarget::SqliteMemory,
        WipeTarget::SqliteFile(&path),
    )
    .await;
    assert_eq!(
        count(migrator.connection(), "other.keep_me").await.unwrap(),
        1
    );
    assert!(count(migrator.connection(), "search_cache").await.is_err());
    assert!(count(migrator.connection(), "search_cache_data")
        .await
        .is_err());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_can_wipe_tables_with_cyclic_foreign_keys() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    statement(
        &db,
        "CREATE TABLE a (id INTEGER PRIMARY KEY, b INTEGER REFERENCES b(id))",
    )
    .await;
    statement(
        &db,
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER REFERENCES a(id))",
    )
    .await;
    statement(&db, "INSERT INTO a VALUES (1, NULL)").await;
    statement(&db, "INSERT INTO b VALUES (1, 1)").await;
    statement(&db, "UPDATE a SET b = 1").await;
    let migrator = migrator(db);
    migrator
        .wipe_and_migrate(WipeTarget::SqliteMemory)
        .await
        .unwrap();
    assert!(count(migrator.connection(), "a").await.is_err());
    assert!(count(migrator.connection(), "b").await.is_err());
}

fn isolated_name(prefix: &str) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("rf_{prefix}_{}_{stamp}", std::process::id())
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server in RF_ORM_TEST_PG_URL"]
async fn postgres_wipe_scopes_ddl_and_blocks_cross_schema_dependencies() {
    let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let admin = Database::connect(&url).await.unwrap();
    let primary = isolated_name("target");
    let other = isolated_name("neighbor");
    for schema in [&primary, &other] {
        statement(&admin, &format!("CREATE SCHEMA {schema}")).await;
    }
    let mut options = ConnectOptions::new(&url);
    options
        .set_schema_search_path(primary.clone())
        .max_connections(1);
    let migrator = migrator(Database::connect(options).await.unwrap());
    statement(&admin, &format!(
        "CREATE TABLE {primary}.external_parent (id INTEGER PRIMARY KEY);          CREATE TABLE {other}.external_child (id INTEGER REFERENCES {primary}.external_parent(id))"
    )).await;
    assert!(migrator
        .wipe_and_migrate(WipeTarget::PostgresSchema(&primary))
        .await
        .is_err());
    assert_eq!(
        count(&admin, &format!("{primary}.external_parent"))
            .await
            .unwrap(),
        0
    );
    statement(
        &admin,
        &format!("DROP TABLE {other}.external_child; CREATE TABLE {other}.keep_me (id INTEGER)"),
    )
    .await;

    exercise(
        &migrator,
        WipeTarget::PostgresSchema(&other),
        WipeTarget::PostgresSchema(&primary),
    )
    .await;
    assert_eq!(count(&admin, &format!("{other}.keep_me")).await.unwrap(), 0);
    assert!(count(migrator.connection(), "external_parent")
        .await
        .is_err());
    statement(&admin, &format!("DROP SCHEMA {primary}, {other} CASCADE")).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a disposable MySQL server in RF_ORM_TEST_MYSQL_URL and schema creation permissions"]
async fn mysql_wipe_confirms_database_and_removes_foreign_key_tables() {
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("set RF_ORM_TEST_MYSQL_URL");
    let admin = Database::connect(&url).await.unwrap();
    let name = isolated_name("mysql");
    statement(&admin, &format!("CREATE DATABASE {name}")).await;
    let mut options = ConnectOptions::new(&url);
    let chosen = name.clone();
    options.map_sqlx_mysql_opts(move |options| options.database(&chosen));
    let migrator = migrator(Database::connect(options).await.unwrap());
    let target = migrator.connection();
    statement(
        target,
        "CREATE TABLE cycle_a (id INTEGER PRIMARY KEY, b INTEGER)",
    )
    .await;
    statement(target, "CREATE TABLE cycle_b (id INTEGER PRIMARY KEY, a INTEGER, FOREIGN KEY (a) REFERENCES cycle_a(id))").await;
    statement(
        target,
        "ALTER TABLE cycle_a ADD FOREIGN KEY (b) REFERENCES cycle_b(id)",
    )
    .await;
    statement(target, "INSERT INTO cycle_a VALUES (1, NULL)").await;
    statement(target, "INSERT INTO cycle_b VALUES (1, 1)").await;
    statement(target, "UPDATE cycle_a SET b = 1").await;

    let neighbor = isolated_name("mysql_neighbor");
    statement(&admin, &format!("CREATE DATABASE {neighbor}")).await;
    statement(&admin, &format!(
        "CREATE TABLE {neighbor}.external_child (id INTEGER, FOREIGN KEY (id) REFERENCES {name}.cycle_a(id))"
    )).await;
    assert!(migrator
        .wipe_and_migrate(WipeTarget::MySqlDatabase(&name))
        .await
        .is_err());
    assert_eq!(count(target, "cycle_a").await.unwrap(), 1);
    statement(&admin, &format!("DROP DATABASE {neighbor}")).await;

    exercise(
        &migrator,
        WipeTarget::MySqlDatabase("mysql"),
        WipeTarget::MySqlDatabase(&name),
    )
    .await;
    assert!(count(target, "cycle_a").await.is_err());
    assert!(count(target, "cycle_b").await.is_err());
    statement(&admin, &format!("DROP DATABASE {name}")).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_wipe_views_only_affects_confirmed_database() {
    use rf_orm::WipeOptions;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    statement(&db, "CREATE TABLE orphan (id INTEGER); CREATE VIEW orphan_view AS SELECT id FROM orphan; ATTACH DATABASE ':memory:' AS neighbor; CREATE VIEW neighbor.retained AS SELECT 1").await;
    let migrator = migrator(db);
    migrator
        .wipe_migrate_and_seed_with(
            WipeTarget::SqliteMemory,
            WipeOptions { drop_views: true },
            async |_| Ok(()),
        )
        .await
        .unwrap();
    assert!(count(migrator.connection(), "orphan_view").await.is_err());
    assert_eq!(
        count(migrator.connection(), "neighbor.retained")
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL server in RF_ORM_TEST_PG_URL"]
async fn postgres_wipe_removes_dependent_views_and_materialized_views_atomically() {
    use rf_orm::WipeOptions;
    let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let admin = Database::connect(&url).await.unwrap();
    let target = isolated_name("view_target");
    let neighbor = isolated_name("view_neighbor");
    statement(
        &admin,
        &format!(
            "CREATE SCHEMA {target}; CREATE SCHEMA {neighbor};
         CREATE TABLE {target}.orphan (id INTEGER);
         INSERT INTO {target}.orphan VALUES (1);
         CREATE VIEW {target}.v1 AS SELECT id FROM {target}.orphan;
         CREATE MATERIALIZED VIEW {target}.v2 AS SELECT id FROM {target}.v1;
         CREATE VIEW {target}.v3 AS SELECT id FROM {target}.v2;
         CREATE VIEW {neighbor}.v4 AS SELECT id FROM {target}.v3",
        ),
    )
    .await;
    let mut options = ConnectOptions::new(&url);
    options
        .set_schema_search_path(target.clone())
        .max_connections(1);
    let migrator = migrator(Database::connect(options).await.unwrap());
    let target_confirmed = WipeTarget::PostgresSchema(&target);
    let wipe = WipeOptions { drop_views: true };

    assert!(migrator
        .wipe_migrate_and_seed_with(target_confirmed, wipe, async |_| Ok(()))
        .await
        .is_err());
    assert_eq!(count(&admin, &format!("{neighbor}.v4")).await.unwrap(), 1);
    assert_eq!(count(migrator.connection(), "v1").await.unwrap(), 1);
    statement(
        &admin,
        &format!("DROP VIEW {neighbor}.v4; CREATE VIEW {neighbor}.keep AS SELECT 1"),
    )
    .await;

    assert!(migrator.wipe_and_migrate(target_confirmed).await.is_err());
    let failure = migrator
        .wipe_migrate_and_seed_with(target_confirmed, wipe, async |_| {
            Err(MigrationError::InvalidState(
                "intentional seed failure".into(),
            ))
        })
        .await;
    assert!(failure.is_err());
    assert_eq!(count(migrator.connection(), "v3").await.unwrap(), 1);

    migrator
        .wipe_migrate_and_seed_with(target_confirmed, wipe, async |_| Ok(()))
        .await
        .unwrap();
    for relation in ["v1", "v2", "v3", "orphan"] {
        assert!(count(migrator.connection(), relation).await.is_err());
    }
    assert_eq!(count(&admin, &format!("{neighbor}.keep")).await.unwrap(), 1);
    statement(&admin, &format!("DROP SCHEMA {target}, {neighbor} CASCADE")).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a disposable MySQL or MariaDB server with schema creation permissions"]
async fn mysql_wipe_views_rejects_external_views_before_any_ddl() {
    use rf_orm::WipeOptions;
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("set RF_ORM_TEST_MYSQL_URL");
    let admin = Database::connect(&url).await.unwrap();
    let catalog_available = admin
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT 1 FROM information_schema.VIEW_TABLE_USAGE LIMIT 1",
        ))
        .await
        .is_ok();
    let database = isolated_name("mysql_view");
    let neighbor = isolated_name("mysql_neighbor_view");
    for name in [&database, &neighbor] {
        statement(&admin, &format!("CREATE DATABASE {name}")).await;
    }
    for sql in [
        format!("CREATE TABLE {database}.orphan (id INTEGER)"),
        format!("INSERT INTO {database}.orphan VALUES (1)"),
        format!("CREATE VIEW {database}.inner_view AS SELECT id FROM {database}.orphan"),
        format!("CREATE VIEW {database}.outer_view AS SELECT id FROM {database}.inner_view"),
        format!("CREATE VIEW {neighbor}.external_view AS SELECT id FROM {database}.outer_view"),
    ] {
        statement(&admin, &sql).await;
    }
    let mut options = ConnectOptions::new(&url);
    let db_name = database.clone();
    options.map_sqlx_mysql_opts(move |options| options.database(&db_name));
    let migrator = migrator(Database::connect(options).await.unwrap());
    let target = WipeTarget::MySqlDatabase(&database);
    let wipe = WipeOptions { drop_views: true };
    assert!(migrator
        .wipe_migrate_and_seed_with(target, wipe, async |_| Ok(()))
        .await
        .is_err());
    assert_eq!(
        count(&admin, &format!("{neighbor}.external_view"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(count(migrator.connection(), "orphan").await.unwrap(), 1);
    statement(&admin, &format!("DROP VIEW {neighbor}.external_view")).await;
    statement(&admin, &format!("CREATE VIEW {neighbor}.keep AS SELECT 1")).await;
    let result = migrator
        .wipe_migrate_and_seed_with(target, wipe, async |_| Ok(()))
        .await;
    if catalog_available {
        result.unwrap();
        for relation in ["inner_view", "outer_view", "orphan"] {
            assert!(count(migrator.connection(), relation).await.is_err());
        }
    } else {
        assert!(result.is_err());
        for relation in ["inner_view", "outer_view", "orphan"] {
            assert_eq!(count(migrator.connection(), relation).await.unwrap(), 1);
        }
    }
    assert_eq!(count(&admin, &format!("{neighbor}.keep")).await.unwrap(), 1);
    for name in [&database, &neighbor] {
        statement(&admin, &format!("DROP DATABASE {name}")).await;
    }
}
