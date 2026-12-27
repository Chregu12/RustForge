#[path = "polymorphic_pivot_mutations/single_morph.rs"]
mod single_morph;

use rf_eloquent::polymorphic::{morph_to_many::MorphToMany, morphed_by_many::MorphedByMany};
use sea_orm::{
    sea_query::Query,
    sqlx::{
        postgres::{PgConnectOptions, PgPoolOptions},
        sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    },
    ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, Set, SqlxPostgresConnector,
    SqlxSqliteConnector,
};
use std::{path::PathBuf, time::Duration};
use uuid::Uuid;

const PIVOT: &str = "rf_eloquent_test_taggables";
const OTHER: &str = "rf_eloquent_test_other_taggables";
const KEY: &str = "tag_id";

mod label {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_morph_read_labels")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub label_key: i64,
        pub name: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

mod entry {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_morph_read_entries")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub entry_key: i64,
        pub title: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rf pivot Übersicht {}", Uuid::new_v4()));
        let builder = &mut std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn sqlite_polymorphic_pivot_mutations() {
    let scratch = Scratch::new();
    let options = SqliteConnectOptions::new()
        .filename(scratch.0.join("pivot.sqlite"))
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(10))
        .journal_mode(SqliteJournalMode::Wal);
    let first = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let second = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    exercise(
        SqlxSqliteConnector::from_sqlx_sqlite_pool(first),
        SqlxSqliteConnector::from_sqlx_sqlite_pool(second),
        "main",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires disposable loopback PostgreSQL in RF_ELOQUENT_MORPH_TEST_PG_URL"]
async fn postgres_polymorphic_pivot_mutations_required() {
    let config: PgConnectOptions = std::env::var("RF_ELOQUENT_MORPH_TEST_PG_URL")
        .expect("set RF_ELOQUENT_MORPH_TEST_PG_URL")
        .parse()
        .expect("valid disposable PostgreSQL URL");
    assert_eq!(config.get_host(), "127.0.0.1");
    assert!(config.get_socket().is_none());
    assert_eq!(config.get_database(), Some("rf_eloquent_morph_test"));
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(config.clone())
        .await
        .unwrap();
    let admin = SqlxPostgresConnector::from_sqlx_postgres_pool(admin);
    let schema = format!("rf_eloquent_pivot_{}", Uuid::new_v4().simple());
    admin
        .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    let options = config.options([("search_path", schema.as_str())]);
    let first = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let second = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    exercise(
        SqlxPostgresConnector::from_sqlx_postgres_pool(first),
        SqlxPostgresConnector::from_sqlx_postgres_pool(second),
        &schema,
    )
    .await;
    admin
        .execute_unprepared(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    admin.close().await.unwrap();
}

async fn exercise(first: DatabaseConnection, second: DatabaseConnection, schema: &str) {
    let collation = if first.get_database_backend() == DbBackend::Sqlite {
        "COLLATE NOCASE"
    } else {
        ""
    };
    for table in [PIVOT, OTHER] {
        first
            .execute_unprepared(&format!(
                "CREATE TABLE {table} (
                tag_id BIGINT NOT NULL CHECK (tag_id <> 999),
                taggable_type VARCHAR(100) {collation} NOT NULL,
                taggable_id BIGINT NOT NULL CHECK (taggable_id <> 999),
                note VARCHAR(100) NOT NULL DEFAULT 'new',
                PRIMARY KEY (tag_id, taggable_type, taggable_id)
            )"
            ))
            .await
            .unwrap();
    }
    for (tag, kind, parent, note) in [
        (10, "Post", 1, "retain"),
        (20, "Post", 1, "forward"),
        (20, "Post", 2, "other parent"),
        (20, "Video", 1, "other morph"),
        (30, "post", 1, "case-sensitive morph"),
    ] {
        seed(&first, PIVOT, tag, kind, parent, note).await;
    }
    seed(&first, OTHER, 20, "Post", 1, "other relation").await;

    let post = MorphToMany::<()>::new(1, "Post", "taggable", PIVOT);
    let tag = MorphedByMany::<()>::new(20, "Post", "taggable", PIVOT);
    let initial = rows(&first, PIVOT).await;
    post.detach(&first, vec![], KEY).await.unwrap();
    tag.detach(&first, vec![], KEY).await.unwrap();
    assert_eq!(rows(&first, PIVOT).await, initial);

    post.attach(&first, vec![10, 40, 40], KEY).await.unwrap();
    assert_eq!(
        matching(&first, 1, "Post").await,
        [
            (10, "retain".into()),
            (20, "forward".into()),
            (40, "new".into())
        ]
    );
    post.detach(&first, vec![40, 400], KEY).await.unwrap();
    post.sync(&first, vec![10, 20, 50], KEY).await.unwrap();
    let before_error = rows(&first, PIVOT).await;
    assert!(post.sync(&first, vec![10, 999], KEY).await.is_err());
    assert_eq!(rows(&second, PIVOT).await, before_error);
    post.toggle(&first, vec![10, 70, 70], KEY).await.unwrap();
    assert_eq!(
        matching(&first, 1, "Post").await,
        [
            (20, "forward".into()),
            (50, "new".into()),
            (70, "new".into())
        ]
    );

    tag.attach(&first, vec![2, 3, 3], KEY).await.unwrap();
    assert!(matching(&first, 3, "Post")
        .await
        .contains(&(20, "new".into())));
    tag.detach(&first, vec![3, 300], KEY).await.unwrap();
    assert!(matching(&first, 3, "Post").await.is_empty());
    tag.sync(&first, vec![2, 4], KEY).await.unwrap();
    assert_eq!(
        matching(&first, 2, "Post").await,
        [(20, "other parent".into())]
    );
    assert_eq!(matching(&first, 4, "Post").await, [(20, "new".into())]);
    tag.toggle(&first, vec![2, 5, 5], KEY).await.unwrap();
    assert!(matching(&first, 2, "Post").await.is_empty());
    let before_error = rows(&first, PIVOT).await;
    assert!(tag.sync(&first, vec![4, 999], KEY).await.is_err());
    assert_eq!(rows(&second, PIVOT).await, before_error);

    let alias = "Quoted\\Post's ? alias";
    let custom = MorphToMany::<()>::new(1, alias, "taggable", PIVOT);
    custom.attach(&first, vec![20], KEY).await.unwrap();
    post.sync(&first, Vec::new(), KEY).await.unwrap();
    tag.sync(&first, Vec::new(), KEY).await.unwrap();
    assert!(matching(&first, 1, "Post").await.is_empty());
    assert_eq!(
        matching(&first, 1, "Video").await,
        [(20, "other morph".into())]
    );
    assert_eq!(
        matching(&first, 1, "post").await,
        [(30, "case-sensitive morph".into())]
    );
    assert_eq!(matching(&first, 1, alias).await, [(20, "new".into())]);
    assert_eq!(
        rows(&first, OTHER).await,
        [(20, "Post".into(), 1, "other relation".into())]
    );

    let before_invalid = rows(&first, PIVOT).await;
    assert!(post
        .attach(&first, vec![55], "tag_id.invalid")
        .await
        .is_err());
    assert!(post
        .detach(&first, vec![55], "TAGGABLE_TYPE")
        .await
        .is_err());
    let invalid = MorphedByMany::<()>::new(20, "Post", "bad relation", PIVOT);
    assert!(invalid.sync(&first, vec![1], KEY).await.is_err());
    let invalid_table = MorphToMany::<()>::new(1, "Post", "taggable", "db.bad.table");
    assert!(invalid_table.sync(&first, vec![], KEY).await.is_err());
    assert_eq!(rows(&first, PIVOT).await, before_invalid);

    let opposite = MorphedByMany::<()>::new(81, "Post", "taggable", format!("{schema}.{PIVOT}"));
    for _ in 0..4 {
        let (forward, inverse) = tokio::join!(
            post.toggle(&first, vec![81], KEY),
            opposite.toggle(&second, vec![1], KEY),
        );
        forward.unwrap();
        inverse.unwrap();
        assert!(matching(&first, 1, "Post").await.is_empty());
    }
    let (forward, inverse) = tokio::join!(
        post.attach(&first, vec![81, 81], KEY),
        opposite.attach(&second, vec![1], KEY),
    );
    forward.unwrap();
    inverse.unwrap();
    assert_eq!(matching(&second, 1, "Post").await, [(81, "new".into())]);

    let bulk: Vec<_> = (100..650).collect();
    post.attach(&first, bulk.clone(), KEY).await.unwrap();
    assert_eq!(matching(&second, 1, "Post").await.len(), 551);
    post.detach(&first, bulk.clone(), KEY).await.unwrap();
    assert_eq!(matching(&second, 1, "Post").await, [(81, "new".into())]);
    let mut invalid_bulk = bulk;
    invalid_bulk.push(999);
    assert!(post.sync(&first, invalid_bulk, KEY).await.is_err());
    assert_eq!(matching(&second, 1, "Post").await, [(81, "new".into())]);

    exercise_reads(&first, schema, collation).await;
    single_morph::exercise(&first, collation).await;
    first.close().await.unwrap();
    second.close().await.unwrap();
}

async fn exercise_reads(db: &DatabaseConnection, schema: &str, collation: &str) {
    use sea_orm::{ColumnTrait, QueryFilter};
    // Scope registrations are shared by the backend variants in this process.
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    db.execute_unprepared(
        "CREATE TABLE rf_morph_read_labels (label_key BIGINT NOT NULL PRIMARY KEY, name TEXT NOT NULL)"
    ).await.unwrap();
    db.execute_unprepared(
        "CREATE TABLE rf_morph_read_entries (entry_key BIGINT NOT NULL PRIMARY KEY, title TEXT NOT NULL)"
    ).await.unwrap();
    db.execute_unprepared(&format!(
        "CREATE TABLE rf_morph_read_edges (
            label_ref BIGINT NOT NULL,
            tagged_type VARCHAR(80) {collation} NOT NULL,
            tagged_id BIGINT NOT NULL,
            PRIMARY KEY (label_ref, tagged_type, tagged_id)
        )"
    ))
    .await
    .unwrap();

    const FIRST_LABEL: i64 = 4_000_000_101;
    const SECOND_LABEL: i64 = 4_000_000_102;
    const OTHER_LABEL: i64 = 4_000_000_103;
    const FIRST_ENTRY: i64 = 5_000_000_101;
    const SECOND_ENTRY: i64 = 5_000_000_102;
    const OTHER_ENTRY: i64 = 5_000_000_103;
    const MISSING: i64 = 9_000_000_000;

    for (id, name) in [
        (FIRST_LABEL, "alpha"),
        (SECOND_LABEL, "beta"),
        (OTHER_LABEL, "unrelated"),
    ] {
        label::Entity::insert(label::ActiveModel {
            label_key: Set(id),
            name: Set(name.into()),
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }
    for (id, title) in [
        (FIRST_ENTRY, "first"),
        (SECOND_ENTRY, "second"),
        (OTHER_ENTRY, "unrelated"),
    ] {
        entry::Entity::insert(entry::ActiveModel {
            entry_key: Set(id),
            title: Set(title.into()),
        })
        .exec_without_returning(db)
        .await
        .unwrap();
    }

    let pivot = format!("{schema}.rf_morph_read_edges");
    let kind = "Post's ? alias";
    let lowercase = "post's ? alias";
    let entry_labels = MorphToMany::<label::Model>::new(FIRST_ENTRY, kind, "tagged", &pivot);
    let label_entries = MorphedByMany::<entry::Model>::new(FIRST_LABEL, kind, "tagged", &pivot);
    entry_labels
        .attach(db, vec![FIRST_LABEL, SECOND_LABEL, MISSING], "label_ref")
        .await
        .unwrap();
    label_entries
        .attach(db, vec![SECOND_ENTRY, MISSING], "label_ref")
        .await
        .unwrap();
    MorphToMany::<label::Model>::new(FIRST_ENTRY, lowercase, "tagged", &pivot)
        .attach(db, vec![OTHER_LABEL], "label_ref")
        .await
        .unwrap();
    MorphedByMany::<entry::Model>::new(FIRST_LABEL, lowercase, "tagged", &pivot)
        .attach(db, vec![OTHER_ENTRY], "label_ref")
        .await
        .unwrap();

    let mut labels: Vec<_> = entry_labels
        .get(db, label::Entity, "label_ref")
        .await
        .unwrap()
        .into_iter()
        .map(|model| (model.label_key, model.name))
        .collect();
    labels.sort_unstable();
    assert_eq!(
        labels,
        [(FIRST_LABEL, "alpha".into()), (SECOND_LABEL, "beta".into())]
    );
    assert_eq!(
        entry_labels
            .count(db, label::Entity, "label_ref")
            .await
            .unwrap(),
        2
    );
    assert!(entry_labels
        .exists(db, label::Entity, "label_ref")
        .await
        .unwrap());

    let mut entries: Vec<_> = label_entries
        .get(db, entry::Entity, "label_ref")
        .await
        .unwrap()
        .into_iter()
        .map(|model| (model.entry_key, model.title))
        .collect();
    entries.sort_unstable();
    assert_eq!(
        entries,
        [
            (FIRST_ENTRY, "first".into()),
            (SECOND_ENTRY, "second".into())
        ]
    );
    assert_eq!(
        label_entries
            .count(db, entry::Entity, "label_ref")
            .await
            .unwrap(),
        2
    );
    assert!(label_entries
        .exists(db, entry::Entity, "label_ref")
        .await
        .unwrap());

    rf_eloquent::add_global_scope::<label::Entity, _>("published", |q| {
        q.filter(label::Column::Name.eq("alpha"))
    });
    rf_eloquent::add_global_scope::<entry::Entity, _>("published", |q| {
        q.filter(entry::Column::Title.eq("nonexistent"))
    });
    assert_eq!(
        entry_labels
            .count(db, label::Entity, "label_ref")
            .await
            .unwrap(),
        1
    );
    let scoped = entry_labels
        .get(db, label::Entity, "label_ref")
        .await
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].label_key, FIRST_LABEL);
    assert!(!label_entries
        .exists(db, entry::Entity, "label_ref")
        .await
        .unwrap());
    rf_eloquent::remove_global_scope::<label::Entity>("published");
    rf_eloquent::remove_global_scope::<entry::Entity>("published");

    entry_labels
        .sync(db, vec![MISSING], "label_ref")
        .await
        .unwrap();
    assert!(!entry_labels
        .exists(db, label::Entity, "label_ref")
        .await
        .unwrap());
    assert!(entry_labels
        .get(db, label::Entity, "label_ref")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        entry_labels
            .count(db, label::Entity, "label_ref")
            .await
            .unwrap(),
        0
    );
    label_entries
        .sync(db, vec![MISSING], "label_ref")
        .await
        .unwrap();
    assert!(!label_entries
        .exists(db, entry::Entity, "label_ref")
        .await
        .unwrap());
    assert_eq!(
        label_entries
            .count(db, entry::Entity, "label_ref")
            .await
            .unwrap(),
        0
    );
    assert!(label_entries
        .get(db, entry::Entity, "label_ref")
        .await
        .unwrap()
        .is_empty());
    assert!(entry_labels
        .exists(db, label::Entity, "tagged_type")
        .await
        .is_err());
    assert!(label_entries
        .exists(db, entry::Entity, "tagged_id")
        .await
        .is_err());
}

async fn seed(db: &DatabaseConnection, table: &str, tag: i64, kind: &str, parent: i64, note: &str) {
    let mut insert = Query::insert();
    insert
        .into_table(table.to_owned())
        .columns([KEY, "taggable_type", "taggable_id", "note"])
        .values([tag.into(), kind.into(), parent.into(), note.into()])
        .unwrap();
    db.execute(&insert).await.unwrap();
}

async fn rows(db: &DatabaseConnection, table: &str) -> Vec<(i64, String, i64, String)> {
    let mut select = Query::select();
    select
        .from(table.to_owned())
        .columns([KEY, "taggable_type", "taggable_id", "note"]);
    let mut rows: Vec<_> = db
        .query_all(&select)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.try_get("", KEY).unwrap(),
                row.try_get("", "taggable_type").unwrap(),
                row.try_get("", "taggable_id").unwrap(),
                row.try_get("", "note").unwrap(),
            )
        })
        .collect();
    rows.sort_unstable();
    rows
}

async fn matching(db: &DatabaseConnection, parent: i64, kind: &str) -> Vec<(i64, String)> {
    rows(db, PIVOT)
        .await
        .into_iter()
        .filter(|(_, value, id, _)| *id == parent && value == kind)
        .map(|(tag, _, _, note)| (tag, note))
        .collect()
}
