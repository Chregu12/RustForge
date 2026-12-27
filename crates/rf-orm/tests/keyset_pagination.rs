use rf_orm::query_builder::{KeysetCursor, KeysetOrder, QueryBuilder};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};

mod revision {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "revisions")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub article_id: i32,
        #[sea_orm(primary_key)]
        pub sequence: i32,
        pub tenant: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

async fn exercise(db: DatabaseConnection) {
    db.execute_unprepared(
        "CREATE TABLE revisions (article_id INTEGER NOT NULL, sequence INTEGER NOT NULL,
            tenant INTEGER NOT NULL, PRIMARY KEY (article_id, sequence));
         INSERT INTO revisions VALUES (1, 1, 5), (1, 2, 5), (1, 3, 9), (2, 1, 5), (2, 2, 5), (3, 1, 5);"
    ).await.unwrap();
    let scoped =
        || QueryBuilder::<revision::Entity>::new(db.clone()).where_eq(revision::Column::Tenant, 5);
    let keys = |rows: &[revision::Model]| {
        rows.iter()
            .map(|row| (row.article_id, row.sequence))
            .collect::<Vec<_>>()
    };
    let ascending = KeysetOrder::Ascending;
    let first = scoped().cursor_paginate(2, ascending, None).await.unwrap();
    assert_eq!(keys(&first.data), [(1, 1), (1, 2)]);
    assert!(first.previous.is_none());
    let token = serde_json::to_string(&first.next.unwrap()).unwrap();
    // Changes before the boundary cannot shift the next page.
    db.execute_unprepared(
        "DELETE FROM revisions WHERE article_id = 1 AND sequence = 1;
        INSERT INTO revisions VALUES (0, 1, 5)",
    )
    .await
    .unwrap();
    let decoded: KeysetCursor<(i32, i32)> = serde_json::from_str(&token).unwrap();
    let next = scoped()
        .cursor_paginate(2, ascending, Some(decoded))
        .await
        .unwrap();
    assert_eq!(keys(&next.data), [(2, 1), (2, 2)]);
    let final_page = scoped()
        .cursor_paginate(2, ascending, next.next)
        .await
        .unwrap();
    assert_eq!(keys(&final_page.data), [(3, 1)]);
    assert!(final_page.next.is_none());
    let back = scoped()
        .cursor_paginate(2, ascending, final_page.previous)
        .await
        .unwrap();
    assert_eq!(keys(&back.data), [(2, 1), (2, 2)]);
    let back = scoped()
        .cursor_paginate(2, ascending, back.previous)
        .await
        .unwrap();
    assert_eq!(keys(&back.data), [(0, 1), (1, 2)]);
    assert!(back.previous.is_none());

    let descending = KeysetOrder::Descending;
    let reverse = scoped().cursor_paginate(2, descending, None).await.unwrap();
    assert_eq!(keys(&reverse.data), [(3, 1), (2, 2)]);
    let page = scoped()
        .cursor_paginate(2, descending, reverse.next)
        .await
        .unwrap();
    assert_eq!(keys(&page.data), [(2, 1), (1, 2)]);
    let back = scoped()
        .cursor_paginate(2, descending, page.previous)
        .await
        .unwrap();
    assert_eq!(keys(&back.data), [(3, 1), (2, 2)]);
    assert!(scoped().cursor_paginate(0, ascending, None).await.is_err());
    db.close().await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_keyset_pages_preserve_scope_and_composite_boundaries() {
    exercise(Database::connect("sqlite::memory:").await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL fixture in RF_ORM_TEST_PG_URL"]
async fn postgres_keyset_pages_preserve_scope_and_composite_boundaries() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
    let admin = Database::connect(&url).await.unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("rf_cursor_{}_{stamp}", std::process::id());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(url);
    options.set_schema_search_path(schema.clone());
    exercise(Database::connect(options).await.unwrap()).await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires an isolated MySQL fixture in RF_ORM_TEST_MYSQL_URL"]
async fn mysql_keyset_pages_preserve_scope_and_composite_boundaries() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("set RF_ORM_TEST_MYSQL_URL");
    let admin = Database::connect(&url).await.unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let database = format!("rf_keyset_{}_{stamp}", std::process::id());
    admin
        .execute_unprepared(&format!("CREATE DATABASE {database}"))
        .await
        .unwrap();
    let mut options = ConnectOptions::new(url);
    let name = database.clone();
    options.map_sqlx_mysql_opts(move |options| options.database(&name));
    exercise(Database::connect(options).await.unwrap()).await;
    admin
        .execute_unprepared(&format!("DROP DATABASE {database}"))
        .await
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn facade_keyset_groups_or_predicates_before_applying_boundaries() {
    use rf_orm::DB;
    use serde_json::json;

    let name = "facade_keyset";
    DB::register_connection(name, "sqlite::memory:").unwrap();
    DB::using(name, || async {
        DB::statement(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, tag TEXT);
            INSERT INTO notes VALUES (1,'a'), (2,'b'), (3,'a'), (4,'c'), (5,'b');",
        )?;
        let base = || DB::table("notes").where_eq("tag", "a").or_where("tag", "b");
        let first = base()
            .cursor_paginate_by("id", 2, KeysetOrder::Ascending, None)
            .await?;
        assert_eq!(
            first.data.iter().map(|row| &row["id"]).collect::<Vec<_>>(),
            [&json!(1), &json!(2)]
        );
        let next = base()
            .cursor_paginate_by("id", 2, KeysetOrder::Ascending, first.next)
            .await?;
        assert_eq!(
            next.data.iter().map(|row| &row["id"]).collect::<Vec<_>>(),
            [&json!(3), &json!(5)]
        );
        assert!(next.next.is_none());
        let back = base()
            .cursor_paginate_by("id", 2, KeysetOrder::Ascending, next.previous)
            .await?;
        assert_eq!(back.data, first.data);
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection(name).unwrap();
}
