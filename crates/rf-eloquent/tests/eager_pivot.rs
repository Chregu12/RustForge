use rf_eloquent::{
    add_global_scope, remove_global_scope, ConcreteEagerLoader, HasManyRef, HasOneBuilder,
};
use sea_orm::{
    ColumnTrait, ConnectOptions, ConnectionTrait, Database, FromQueryResult, QueryFilter,
};

#[path = "eager_pivot/registry.rs"]
mod registry;
#[path = "eager_pivot/sync.rs"]
mod sync;

mod topic {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_eager_topics")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

mod link {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_eager_links")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub title: String,
        pub person_id: i32,
        pub topic_id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

#[derive(FromQueryResult, Debug, PartialEq)]
struct Title {
    title: String,
}

#[tokio::test]
async fn sqlite_pivots_keep_the_requested_parent_and_matching_model() {
    exercise("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires a local test PostgreSQL database"]
async fn postgres_eager_pivot_required() {
    let url = std::env::var("RF_ELOQUENT_TEST_PG_URL").expect("set RF_ELOQUENT_TEST_PG_URL");
    let options = url
        .parse::<sea_orm::sqlx::postgres::PgConnectOptions>()
        .unwrap();
    assert_eq!(options.get_host(), "127.0.0.1");
    assert!(options.get_socket().is_none());
    exercise(&url).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires the disposable MySQL service from scripts/test-mysql-orm.sh"]
async fn mysql_eager_pivot_required() {
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("set RF_ORM_TEST_MYSQL_URL");
    let options = url
        .parse::<sea_orm::sqlx::mysql::MySqlConnectOptions>()
        .unwrap();
    assert_eq!(options.get_host(), "127.0.0.1");
    assert!(options.get_socket().is_none());
    assert_eq!(options.get_database(), Some("rustforge_test"));
    exercise(&url).await;
}

async fn exercise(url: &str) {
    // All three backends use the same two entity types in this process.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    let mut options = ConnectOptions::new(url);
    options.max_connections(1);
    let db = Database::connect(options).await.unwrap();
    registry::exercise(&db).await;
    sync::exercise(&db).await;
    let loader = ConcreteEagerLoader::new(&db);
    // An empty request must not even query a table.
    let empty = loader
        .load_belongs_to_many::<topic::Entity, link::Entity, topic::Model, i32>(
            &[],
            link::Column::PersonId,
            link::Column::TopicId,
            topic::Column::Id,
        )
        .await
        .unwrap();
    assert!(empty.is_empty());
    db.execute_unprepared(
        "CREATE TEMPORARY TABLE rf_eager_topics (id BIGINT PRIMARY KEY, title TEXT NOT NULL);
         CREATE TEMPORARY TABLE rf_eager_links (
             id BIGINT PRIMARY KEY, title TEXT NOT NULL, person_id INTEGER, topic_id BIGINT
         );
         INSERT INTO rf_eager_topics VALUES (7, 'Zürich'), (2, 'Bern'), (8, 'Paris');
         INSERT INTO rf_eager_links VALUES (100, 'one', 1, 7), (200, 'two', 2, 7),
             (300, 'three', 2, 2), (400, 'other', 9, 8), (500, 'dangling', 3, 71);",
    )
    .await
    .unwrap();
    let groups = loader
        .load_belongs_to_many::<topic::Entity, link::Entity, topic::Model, i64>(
            &[2, 1, 2, 3, 4],
            link::Column::PersonId,
            link::Column::TopicId,
            topic::Column::Id,
        )
        .await
        .unwrap();
    assert_eq!(groups.len(), 4);
    assert_eq!(
        groups[&1],
        [topic::Model {
            id: 7,
            title: "Zürich".into()
        }]
    );
    assert_eq!(groups[&2].iter().map(|t| t.id).collect::<Vec<_>>(), [2, 7]);
    assert!(groups[&3].is_empty() && groups[&4].is_empty());
    assert!(!groups.contains_key(&9));

    // Use a non-model projection and a borrowed string as the parent key.
    let by_title = loader
        .load_belongs_to_many::<topic::Entity, link::Entity, Title, &str>(
            &["two", "three", "not' a name"],
            link::Column::Title,
            link::Column::TopicId,
            topic::Column::Id,
        )
        .await
        .unwrap();
    assert_eq!(
        by_title["two"],
        [Title {
            title: "Zürich".into()
        }]
    );
    assert_eq!(
        by_title["three"],
        [Title {
            title: "Bern".into()
        }]
    );
    assert!(by_title["not' a name"].is_empty());

    // Both sides of a many-to-many read must respect registered scopes.
    // Each row for person 2 is hidden by a different filter.
    assert_eq!(
        HasManyRef::<link::Entity>::new(link::Column::PersonId, 2)
            .count(&db)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        HasManyRef::<link::Entity>::new(link::Column::PersonId, 2)
            .limit(1)
            .count(&db)
            .await
            .unwrap(),
        1
    );
    add_global_scope::<link::Entity, _>("visible", |q| q.filter(link::Column::Id.ne(200_i64)));
    add_global_scope::<topic::Entity, _>("visible", |q| q.filter(topic::Column::Id.ne(2_i64)));
    assert_eq!(
        HasManyRef::<link::Entity>::new(link::Column::PersonId, 2)
            .count(&db)
            .await
            .unwrap(),
        1
    );
    assert!(
        !HasOneBuilder::<link::Entity>::new(db.clone(), link::Column::Id, 200_i64)
            .exists()
            .await
            .unwrap()
    );
    let visible = loader
        .load_belongs_to_many::<topic::Entity, link::Entity, Title, i32>(
            &[1, 2],
            link::Column::PersonId,
            link::Column::TopicId,
            topic::Column::Id,
        )
        .await
        .unwrap();
    assert_eq!(visible[&1], by_title["two"]);
    assert!(visible[&2].is_empty());
    let through = rf_eloquent::has_many_through::<topic::Entity, link::Entity, Title, _>(
        &db,
        2,
        link::Column::PersonId,
        topic::Column::Id,
        link::Column::TopicId,
    )
    .await
    .unwrap();
    assert!(through.is_empty());
    let direct = rf_eloquent::belongs_to_many::<topic::Entity, link::Entity, Title, _>(
        &db,
        2,
        link::Column::PersonId,
        link::Column::TopicId,
        topic::Column::Id,
    )
    .await
    .unwrap();
    assert!(direct.is_empty());
    remove_global_scope::<link::Entity>("visible");
    remove_global_scope::<topic::Entity>("visible");

    // A projection failure must surface as a database error.
    db.execute_unprepared("ALTER TABLE rf_eager_topics RENAME COLUMN title TO missing")
        .await
        .unwrap();
    let broken = loader
        .load_belongs_to_many::<topic::Entity, link::Entity, Title, i64>(
            &[1],
            link::Column::PersonId,
            link::Column::TopicId,
            topic::Column::Id,
        )
        .await;
    assert!(broken.is_err());
}
