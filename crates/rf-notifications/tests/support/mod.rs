use sea_orm::{
    sqlx::{
        postgres::{PgConnectOptions, PgPoolOptions},
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    },
    ConnectionTrait, DatabaseConnection, SqlxPostgresConnector, SqlxSqliteConnector,
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("rf notifications Übersicht {}", Uuid::new_v4()));
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn sqlite(path: &Path) -> DatabaseConnection {
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
}

pub async fn postgres(config: PgConnectOptions) -> DatabaseConnection {
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(config)
        .await
        .unwrap();
    SqlxPostgresConnector::from_sqlx_postgres_pool(pool)
}

pub async fn apply_sql(db: &DatabaseConnection, migration: &str) {
    for sql in migration
        .split(';')
        .map(str::trim)
        .filter(|sql| !sql.is_empty())
    {
        db.execute_unprepared(sql).await.unwrap();
    }
}

pub fn postgres_config() -> PgConnectOptions {
    let config: PgConnectOptions = std::env::var("RF_NOTIFICATIONS_TEST_POSTGRES_URL")
        .expect("RF_NOTIFICATIONS_TEST_POSTGRES_URL is required")
        .parse()
        .expect("a valid PostgreSQL test URL is required");
    assert_eq!(config.get_host(), "127.0.0.1");
    assert!(config.get_socket().is_none());
    config
}
