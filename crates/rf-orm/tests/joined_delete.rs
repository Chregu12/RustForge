use rf_orm::{DeleteBuilder, Model as _};
#[cfg(feature = "mysql")]
use sea_orm::sqlx::mysql::MySqlConnectOptions;
use sea_orm::{
    sqlx::postgres::PgConnectOptions, ColumnTrait, Condition, ConnectionTrait, Database, DbBackend,
    EntityTrait, Order, QueryOrder, TransactionTrait, Value,
};

mod target {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_joined_delete_target")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant_id: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub item_id: i64,
        pub state: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

mod evidence {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_joined_delete_evidence")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub tenant_id: i64,
        pub item_id: i64,
        pub label: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}

const MATCHED_LABEL: &str = "O'Reilly ? Zürich";

fn pairs() -> [(target::Column, evidence::Column); 2] {
    [
        (target::Column::TenantId, evidence::Column::TenantId),
        (target::Column::ItemId, evidence::Column::ItemId),
    ]
}

fn filter() -> Condition {
    Condition::any()
        .add(evidence::Column::Label.eq(MATCHED_LABEL))
        .add(evidence::Column::Label.eq("second recognized label"))
}

fn scoped_target() -> DeleteBuilder<target::Entity> {
    target::Entity::delete_where(target::Column::TenantId, 9_i64)
        .and_where_eq(target::Column::State, "pending")
}

fn matching() -> DeleteBuilder<target::Entity> {
    scoped_target()
        .where_related::<evidence::Entity>(pairs(), filter())
        .unwrap()
}

fn unmatched() -> DeleteBuilder<target::Entity> {
    scoped_target()
        .where_not_related::<evidence::Entity>(pairs(), filter())
        .unwrap()
}

#[cfg(feature = "mysql")]
fn mysql_url() -> String {
    let url = std::env::var("RF_ORM_TEST_MYSQL_URL").expect("set RF_ORM_TEST_MYSQL_URL");
    let parsed: MySqlConnectOptions = url.parse().expect("valid dedicated MySQL fixture URL");
    if let Some(socket) = parsed.get_socket() {
        assert!(socket.is_absolute() && socket.exists());
    } else {
        assert_eq!(parsed.get_host(), "127.0.0.1");
    }
    assert_eq!(parsed.get_database(), Some("rustforge_test"));
    url
}

fn postgres_url() -> String {
    let url =
        std::env::var("RF_ORM_JOINED_DELETE_PG_URL").expect("set RF_ORM_JOINED_DELETE_PG_URL");
    let parsed: PgConnectOptions = url.parse().expect("valid dedicated PostgreSQL fixture URL");
    assert_eq!(parsed.get_host(), "127.0.0.1");
    assert!(parsed.get_socket().is_none());
    assert_eq!(parsed.get_database(), Some("rf_joined_delete_test"));
    url
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_scoped_joined_delete() {
    exercise("sqlite::memory:").await;
}

#[tokio::test]
#[ignore = "requires a disposable loopback PostgreSQL database in RF_ORM_JOINED_DELETE_PG_URL"]
async fn postgres_scoped_joined_delete_required() {
    exercise(&postgres_url()).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a disposable loopback MySQL database in RF_ORM_TEST_MYSQL_URL"]
async fn mysql_scoped_joined_delete_required() {
    exercise(&mysql_url()).await;
}

#[test]
fn joined_delete_preserves_parameters_and_limit_for_each_backend() {
    for backend in [DbBackend::Sqlite, DbBackend::Postgres, DbBackend::MySql] {
        let statement = matching().limit(1).build_statement(backend).unwrap();
        assert!(!statement.sql.contains(MATCHED_LABEL));
        assert!(statement.sql.contains("EXISTS"));
        assert!(statement.sql.contains("ORDER BY"));
        assert!(statement.sql.contains("LIMIT"));
        let ordered = matching()
            .order_by(target::Column::ItemId, Order::Desc)
            .limit(1)
            .build_statement(backend)
            .unwrap();
        let ordering = ordered.sql.split("ORDER BY").nth(1).unwrap();
        assert!(ordering.find(" DESC").unwrap() < ordering.find(" ASC").unwrap());
        let values = statement.values.unwrap().0;
        let expected: Vec<Value> = [
            9_i64.into(),
            "pending".into(),
            MATCHED_LABEL.into(),
            "second recognized label".into(),
        ]
        .into();
        assert_eq!(&values[..expected.len()], expected.as_slice());
    }
    assert!(matching()
        .limit(u64::MAX)
        .build_statement(DbBackend::Postgres)
        .is_err());
    assert!(scoped_target()
        .where_related::<evidence::Entity>([], Condition::all())
        .is_err());
    assert!(scoped_target()
        .where_related::<target::Entity>(
            [(target::Column::ItemId, target::Column::ItemId)],
            Condition::all()
        )
        .is_err());
}

async fn exercise(url: &str) {
    let db = Database::connect(url).await.unwrap();
    let backend = db.get_database_backend();
    let suffix = match backend {
        DbBackend::Sqlite => " WITHOUT ROWID",
        DbBackend::MySql => " ENGINE=InnoDB",
        DbBackend::Postgres => "",
        _ => panic!("unrecognized joined-delete test backend"),
    };
    db.execute_unprepared(&format!(
        "CREATE TABLE rf_joined_delete_target (
            tenant_id BIGINT NOT NULL,
            item_id BIGINT NOT NULL,
            state VARCHAR(64) NOT NULL,
            PRIMARY KEY (tenant_id, item_id)
        ){suffix}"
    ))
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "CREATE TABLE rf_joined_delete_evidence (
            id BIGINT NOT NULL PRIMARY KEY,
            tenant_id BIGINT NOT NULL,
            item_id BIGINT NOT NULL,
            label VARCHAR(100) NOT NULL
        ){suffix}"
    ))
    .await
    .unwrap();

    for (tenant_id, item_id, state) in [
        (9, 1, "pending"),
        (9, 2, "pending"),
        (9, 3, "pending"),
        (9, 4, "protected"),
        (10, 1, "pending"),
        (10, 3, "pending"),
    ] {
        target::Entity::insert(target::ActiveModel {
            tenant_id: sea_orm::Set(tenant_id),
            item_id: sea_orm::Set(item_id),
            state: sea_orm::Set(state.into()),
        })
        .exec_without_returning(&db)
        .await
        .unwrap();
    }
    for (id, tenant_id, item_id, label) in [
        (1, 9, 1, MATCHED_LABEL),
        (2, 9, 1, MATCHED_LABEL),
        (3, 9, 2, "second recognized label"),
        (4, 10, 3, MATCHED_LABEL),
        (5, 9, 4, MATCHED_LABEL),
        (6, 9, 3, "unrelated"),
        (7, 10, 1, MATCHED_LABEL),
    ] {
        evidence::Entity::insert(evidence::ActiveModel {
            id: sea_orm::Set(id),
            tenant_id: sea_orm::Set(tenant_id),
            item_id: sea_orm::Set(item_id),
            label: sea_orm::Set(label.into()),
        })
        .exec_without_returning(&db)
        .await
        .unwrap();
    }
    let initial = [(9, 1), (9, 2), (9, 3), (9, 4), (10, 1), (10, 3)];
    assert_eq!(matching().limit(0).exec(&db).await.unwrap(), 0);
    assert_eq!(keys(&db).await, initial);

    assert!(matching()
        .order_by(target::Column::ItemId, Order::Desc)
        .exec(&db)
        .await
        .is_err());
    let txn = db.begin().await.unwrap();
    assert_eq!(
        matching()
            .order_by(target::Column::ItemId, Order::Desc)
            .limit(1)
            .exec(&txn)
            .await
            .unwrap(),
        1
    );
    assert_eq!(keys(&txn).await, [(9, 1), (9, 3), (9, 4), (10, 1), (10, 3)]);
    txn.rollback().await.unwrap();
    assert_eq!(keys(&db).await, initial);

    let txn = db.begin().await.unwrap();
    // Two matching evidence rows for (9, 1) still leave a slot for (9, 2).
    assert_eq!(matching().limit(2).exec(&txn).await.unwrap(), 2);
    assert_eq!(keys(&txn).await, initial[2..]);
    txn.rollback().await.unwrap();
    assert_eq!(keys(&db).await, initial);

    assert_eq!(matching().limit(1).exec(&db).await.unwrap(), 1);
    assert_eq!(keys(&db).await, initial[1..]);
    assert_eq!(matching().exec(&db).await.unwrap(), 1);
    assert_eq!(keys(&db).await, initial[2..]);
    assert_eq!(matching().exec(&db).await.unwrap(), 0);

    let txn = db.begin().await.unwrap();
    assert_eq!(unmatched().limit(1).exec(&txn).await.unwrap(), 1);
    txn.commit().await.unwrap();
    assert_eq!(keys(&db).await, initial[3..]);
    assert_eq!(evidence::Entity::find().all(&db).await.unwrap().len(), 7);

    db.execute_unprepared("DROP TABLE rf_joined_delete_target")
        .await
        .unwrap();
    db.execute_unprepared("DROP TABLE rf_joined_delete_evidence")
        .await
        .unwrap();
    db.close().await.unwrap();
}

async fn keys(db: &impl ConnectionTrait) -> Vec<(i64, i64)> {
    target::Entity::find()
        .order_by_asc(target::Column::TenantId)
        .order_by_asc(target::Column::ItemId)
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|model| (model.tenant_id, model.item_id))
        .collect()
}
