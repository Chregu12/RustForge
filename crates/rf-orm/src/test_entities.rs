//! Each test owns a single connection and temporary tables. The same rows
//! deliberately include gaps, repeated field values and out-of-order inserts.
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};
use std::sync::Arc;

pub mod record {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_probe_records")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i32,
        pub name: String,
        pub category_id: i32,
        pub amount: i32,
        pub created_at: TimeDateTime,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub use record::{Column, Entity, Model};
pub type Records = crate::QueryBuilder<Entity>;

pub async fn setup(url: &str) -> Arc<DatabaseConnection> {
    let mut options = ConnectOptions::new(url);
    options.max_connections(1).min_connections(1);
    let db = Database::connect(options).await.unwrap();
    for sql in [
        "CREATE TEMPORARY TABLE rf_probe_records (id INTEGER PRIMARY KEY, name TEXT NOT NULL,
         category_id INTEGER NOT NULL, amount INTEGER NOT NULL, created_at TIMESTAMP NOT NULL)",
        "INSERT INTO rf_probe_records VALUES
         (309, 'Gamma', 3, 95, '2026-01-12 01:02:03'),
         (11, 'Alpha', 1, 15, '2025-12-02 11:22:33'),
         (58, 'Beta', 2, 30, '2026-01-03 04:05:06'),
         (410, 'Delta', 1, 30, '2026-04-01 01:02:03')",
        "CREATE TEMPORARY TABLE rf_probe_categories (id INTEGER PRIMARY KEY, label TEXT)",
        "INSERT INTO rf_probe_categories VALUES (1, 'Blue Sky'), (2, 'Green')",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    Arc::new(db)
}

pub async fn sqlite() -> Arc<DatabaseConnection> {
    setup("sqlite::memory:").await
}

pub fn ids(records: &[Model]) -> Vec<i32> {
    records.iter().map(|row| row.id).collect()
}
