use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection};

pub(crate) mod region {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "regions")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) mod author {
    use super::article;
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "authors")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub author_key: i32,
        pub region_id: i64,
        pub created_at: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(has_many = "article::Entity")]
        Article,
    }

    impl Related<article::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Article.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) mod article {
    use super::author;
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "articles")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub author_id: Option<i32>,
        pub published: bool,
        pub featured: bool,
        pub created_at: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        #[sea_orm(
            belongs_to = "author::Entity",
            from = "Column::AuthorId",
            to = "author::Column::AuthorKey"
        )]
        Author,
    }

    impl Related<author::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Author.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) mod note {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "notes")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub author_id: i32,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) mod tag {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "tags")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub tag_key: i32,
        pub name: String,
        pub active: bool,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) async fn database() -> DatabaseConnection {
    let mut options = ConnectOptions::new(
        std::env::var("RF_ORM_RELATIONSHIP_TEST_PG_URL")
            .unwrap_or_else(|_| "sqlite::memory:".to_owned()),
    );
    options.max_connections(1).min_connections(1);
    let db = Database::connect(options).await.unwrap();
    if db.get_database_backend() == sea_orm::DbBackend::Sqlite {
        db.execute_unprepared("PRAGMA foreign_keys = ON")
            .await
            .unwrap();
    }
    for sql in [
        "CREATE TEMPORARY TABLE regions (id INTEGER PRIMARY KEY)",
        "CREATE TEMPORARY TABLE authors (author_key INTEGER PRIMARY KEY, region_id BIGINT NOT NULL REFERENCES regions(id), created_at BIGINT NOT NULL)",
        "CREATE TEMPORARY TABLE articles (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(author_key), published BOOLEAN NOT NULL, featured BOOLEAN NOT NULL, created_at BIGINT NOT NULL)",
        "CREATE TEMPORARY TABLE notes (id INTEGER PRIMARY KEY, author_id INTEGER NOT NULL REFERENCES authors(author_key))",
        "CREATE TEMPORARY TABLE tags (tag_key INTEGER PRIMARY KEY, name TEXT NOT NULL, active BOOLEAN NOT NULL)",
        "CREATE TEMPORARY TABLE taggables (tag_id INTEGER NOT NULL REFERENCES tags(tag_key), taggable_type TEXT NOT NULL, taggable_id INTEGER NOT NULL, created_at TEXT NOT NULL, PRIMARY KEY (tag_id, taggable_type, taggable_id))",
        "INSERT INTO regions VALUES (1), (2), (3)",
        "INSERT INTO authors VALUES (10, 1, 400), (20, 1, 300), (30, 2, 200), (40, 3, 100)",
        "INSERT INTO articles VALUES (101, 10, TRUE, FALSE, 10), (103, 10, FALSE, TRUE, 30), (205, 20, FALSE, FALSE, 20), (301, 30, FALSE, TRUE, 100), (401, NULL, TRUE, TRUE, 200)",
        "INSERT INTO notes VALUES (33, 10), (44, 30)",
        "INSERT INTO tags VALUES (11, 'alpha', TRUE), (20, 'beta', FALSE), (31, 'gamma', TRUE), (40, 'zebra', TRUE)",
        "INSERT INTO taggables VALUES (11, 'Post', 1, 'initial'), (20, 'Post', 1, 'initial'), (31, 'Post', 1, 'initial'), (40, 'Post', 2, 'initial'), (40, 'Video', 1, 'initial')",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
    db
}
