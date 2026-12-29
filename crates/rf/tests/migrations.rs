use rf::data::sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use rf::prelude::*;

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_migration_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    use rf::data::sea_orm::{
        sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        SqlxSqliteConnector,
    };

    let temp = tempfile::tempdir()?;
    let file = temp.path().join("test migration Zürich.sqlite");
    DB::connection(file.to_str().unwrap())?;
    let pool = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(&file))
        .await?;
    verify_migration(SqlxSqliteConnector::from_sqlx_sqlite_pool(pool.clone())).await?;
    // Release the file before its temporary directory is removed.
    pool.close().await;
    DB::connection(":memory:")?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires RF_PG_MIGRATION_TEST_URL pointing at an empty, disposable database"]
async fn postgres_migration_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("RF_PG_MIGRATION_TEST_URL")?;
    let connection = Database::connect(&url).await?;
    assert_eq!(connection.get_database_backend(), DbBackend::Postgres);
    let existing = connection
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT 1 FROM information_schema.tables WHERE table_schema = current_schema() LIMIT 1",
        ))
        .await?;
    assert!(existing.is_none(), "use an empty test database");
    DB::connection(&url)?;
    verify_migration(connection).await
}

#[auto_await]
async fn verify_migration(
    connection: DatabaseConnection,
) -> Result<(), Box<dyn std::error::Error>> {
    let backend = connection.get_database_backend();
    let mut migrator = Migrator::new(connection);
    migrator.add_migration(migration! {
        create_table posts {
            id: primary,
            title: string unique,
            subtitle: string nullable,
            body: text = "It's a draft",
            published: bool = false,
            views: integer = 10,
            timestamps,
        }
    });

    let report = migrator.run_checked()?;
    assert_eq!(report.successful, ["create_posts"], "{report:?}");
    assert!(report.failed.is_empty());
    let second = migrator.run_checked().await?;
    assert!(second.successful.is_empty() && second.failed.is_empty());
    let insert = "INSERT INTO posts (title) VALUES ('Hello')";
    DB::statement(insert)?;
    assert!(DB::statement(insert).is_err());
    let row = DB::table("posts").firstOrFail().await?;
    assert_eq!(row["id"], 1);
    assert_eq!(row["views"], 10);
    assert_eq!(row["body"], "It's a draft");
    if backend == DbBackend::Postgres {
        assert_eq!(row["published"], false);
    } else {
        assert_eq!(row["published"], 0);
    }
    for field in ["subtitle", "created_at", "updated_at"] {
        assert!(row.get(field).unwrap().is_null());
    }

    // Upgrade an existing table in a second batch. Reverting the upgrade
    // must preserve the original rows and the first batch's ledger entry.
    migrator.add_migration(migration! {
        add_columns posts as add_post_metadata {
            author: string nullable,
            likes: integer = 0,
            label: string = "Editor's pick",
        }
    });
    let upgrade = migrator.run_checked()?;
    assert_eq!(upgrade.successful, ["add_post_metadata"]);
    assert_eq!(upgrade.batch, report.batch + 1);
    let upgraded = DB::table("posts").firstOrFail().await?;
    assert!(upgraded.get("author").unwrap().is_null());
    assert_eq!(upgraded["likes"], 0);
    assert_eq!(upgraded["label"], "Editor's pick");
    DB::statement("UPDATE posts SET likes = 7")?;
    assert!(migrator.run_checked()?.successful.is_empty());
    assert_eq!(DB::table("posts").firstOrFail().await?["likes"], 7);
    let reverted = migrator.rollback_batch(upgrade.batch).await?;
    assert_eq!(reverted.successful, ["add_post_metadata"]);
    assert_eq!(DB::table("posts").firstOrFail().await?, row);
    let status = migrator.status().await?;
    assert!(status[0].executed && !status[1].executed);

    let rollback = migrator.rollback(None).await?;
    assert_eq!(rollback.successful, ["create_posts"], "{rollback:?}");
    assert!(DB::table("posts").count().await.is_err());
    assert_eq!(
        migrator.run().await?.successful,
        ["create_posts", "add_post_metadata"]
    );
    assert_eq!(DB::table("posts").count().await?, 0);
    assert_eq!(
        migrator.rollback(None).await?.successful,
        ["add_post_metadata", "create_posts"]
    );
    // An unmanaged table must not be recorded as a successful migration.
    DB::statement("CREATE TABLE posts (other INTEGER)")?;
    let error = migrator.run_checked().await.unwrap_err();
    assert!(matches!(
        error,
        rf::data::MigrationError::ExecutionFailed { .. }
    ));
    DB::statement("DROP TABLE posts")?;
    migrator.add_migration(migration! {
        add_columns posts as add_post_metadata { conflict: bool = false }
    });
    assert!(matches!(
        migrator.run_checked().await,
        Err(rf::data::MigrationError::InvalidState(_))
    ));
    assert!(DB::table("posts").count().await.is_err());
    Ok(())
}
