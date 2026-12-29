use super::*;
use crate::test_entities::{ids, setup, sqlite, Column, Records};
use sea_orm::DbBackend;

async fn conditions(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    let rows = query()
        .where_gt(Column::Amount, 15)
        .where_in(Column::CategoryId, vec![1, 2])
        .latest(Column::Id)
        .get()
        .await
        .unwrap();
    assert_eq!(ids(&rows), [410, 58]);
    let rows = query()
        .where_eq(Column::Name, "Alpha")
        .or_where(|| Condition::all().add(Column::Id.eq(309)))
        .where_lt(Column::Amount, 50)
        .get()
        .await
        .unwrap();
    assert_eq!(ids(&rows), [11]);
    assert_eq!(
        query()
            .where_eq(Column::Id, 11)
            .or_where_raw("id = 58")
            .count()
            .await
            .unwrap(),
        2
    );

    let (select, db) = query().where_eq(Column::CategoryId, 1).into_select();
    let scoped = Records::from_select(select, db)
        .where_eq(Column::Id, 11)
        .or_where(|| Condition::any().add(Column::Id.eq(58)));
    assert_eq!(ids(&scoped.get().await.unwrap()), [11]);
    assert!(query()
        .where_column("amount", ">", "id")
        .exists()
        .await
        .unwrap());
    assert!(query()
        .where_column("amount", "invalid", "id")
        .doesnt_exist()
        .await
        .unwrap());
}

async fn subqueries_and_unions(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    let subset = || {
        query()
            .select_columns(vec![Column::Id])
            .where_eq(Column::CategoryId, 1)
    };
    let rows = query()
        .where_in_subquery(Column::Id, subset())
        .oldest(Column::Id)
        .get()
        .await
        .unwrap();
    assert_eq!(ids(&rows), [11, 410]);
    assert_eq!(
        query()
            .where_not_in_subquery(Column::Id, subset())
            .count()
            .await
            .unwrap(),
        2
    );
    assert!(query().where_exists(subset()).exists().await.unwrap());
    assert!(query()
        .where_not_exists(subset())
        .doesnt_exist()
        .await
        .unwrap());
    let first = || query().where_eq(Column::Amount, 30);
    let second = || query().where_eq(Column::CategoryId, 1);
    let mut result = ids(&first().union(second()).get().await.unwrap());
    result.sort();
    assert_eq!(result, [11, 58, 410]);
    assert_eq!(first().union_all(second()).count().await.unwrap(), 4);
}

async fn aggregates_and_joins(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    let filtered = || query().where_gt(Column::Amount, 15);
    assert_eq!(filtered().sum("amount").await.unwrap(), Some(155.0));
    assert_eq!(query().avg("amount").await.unwrap(), Some(42.5));
    assert_eq!(query().min("amount").await.unwrap(), Some(15.0));
    assert_eq!(query().max("amount").await.unwrap(), Some(95.0));
    assert_eq!(
        query()
            .where_eq(Column::Id, -1)
            .sum("amount")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        query()
            .select_columns(vec![Column::CategoryId])
            .distinct()
            .count()
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        query()
            .select_raw("category_id, COUNT(*) AS n")
            .group_by(Column::CategoryId)
            .having_raw("COUNT(*) > 1")
            .or_having_raw("category_id = 2")
            .count()
            .await
            .unwrap(),
        2
    );
    let rows = query().join_raw("INNER JOIN rf_probe_categories AS cat ON cat.id = rf_probe_records.category_id AND cat.label = 'Blue Sky'")
        .order_by_raw("rf_probe_records.id DESC").get().await.unwrap();
    assert_eq!(ids(&rows), [410, 11]);
    assert!(query().try_join_raw("LEFT JOIN missing_condition").is_err());
}

async fn dates(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    let result = query()
        .where_year("created_at", 2026)
        .where_month("created_at", 1)
        .where_day("created_at", 3)
        .first_or_fail()
        .await
        .unwrap();
    assert_eq!(result.name, "Beta");
    assert_eq!(
        query()
            .where_date("created_at", "2025-12-02")
            .count()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        query()
            .where_time("created_at", "01:02:03")
            .count()
            .await
            .unwrap(),
        2
    );
    let (select, db) = query().where_date("created_at", "2025-12-02").into_select();
    let stmt = select.build(db.get_database_backend());
    assert!(!stmt.sql.contains("2025-12-02"));
    assert_eq!(stmt.values.unwrap().0, vec![Value::from("2025-12-02")]);
}

async fn batches(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    let mut pages = Vec::new();
    query()
        .order_by_desc(Column::Id)
        .chunk_by_id(
            2,
            |rows| {
                pages.push(ids(&rows));
                assert!(pages.len() <= 2, "cursor must advance by actual ID");
                std::future::ready(Ok(()))
            },
            Column::Id,
        )
        .await
        .unwrap();
    assert_eq!(pages, [vec![11, 58], vec![309, 410]]);
    let mut selected = Vec::new();
    query()
        .order_by_asc(Column::Id)
        .offset(1)
        .limit(2)
        .chunk(1, |rows| {
            selected.extend(ids(&rows));
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert_eq!(selected, [58, 309]);
    let mut visited = Vec::new();
    query()
        .where_gt(Column::Id, 11)
        .order_by_asc(Column::Id)
        .offset(1)
        .limit(1)
        .lazy(2)
        .for_each(|row| {
            visited.push(row.id);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert_eq!(visited, [309]);
    assert!(query().chunk(0, |_| async { Ok(()) }).await.is_err());
    assert!(query()
        .chunk_by_id(0, |_| async { Ok(()) }, Column::Id)
        .await
        .is_err());
    assert!(query()
        .lazy(0)
        .for_each(|_| async { Ok(()) })
        .await
        .is_err());
}

async fn convenience(db: Arc<DatabaseConnection>) {
    let query = || Records::new(db.clone());
    assert_eq!(query().find(58).await.unwrap().unwrap().name, "Beta");
    assert!(matches!(
        query()
            .where_eq(Column::CategoryId, 1)
            .find_or_fail(58)
            .await,
        Err(DbErr::RecordNotFound(_))
    ));
    let mut tapped = false;
    let page = query()
        .when(true, |q| q.where_between(Column::Amount, 15, 30))
        .when_else(false, |q| q.limit(0), |q| q.order_by_asc(Column::Id))
        .tap(|_| tapped = true)
        .paginate(0, 2)
        .await
        .unwrap();
    assert!(tapped);
    assert_eq!(ids(&page.data), [11, 58]);
    assert_eq!(
        (
            page.current_page,
            page.total,
            page.total_pages,
            page.from,
            page.to
        ),
        (1, 3, 2, 1, 2)
    );
    let empty = query().paginate(4, 2).await.unwrap();
    assert_eq!((empty.from, empty.to), (0, 0));
    assert!(query().simple_paginate(u64::MAX, 10).await.is_err());
}

#[tokio::test]
async fn sqlite_predicates_and_scoped_or() {
    conditions(sqlite().await).await;
}

#[tokio::test]
async fn sqlite_subqueries_and_unions() {
    subqueries_and_unions(sqlite().await).await;
}

#[tokio::test]
async fn sqlite_aggregates_and_joins() {
    aggregates_and_joins(sqlite().await).await;
}

#[tokio::test]
async fn sqlite_bound_date_queries() {
    dates(sqlite().await).await;
}

#[tokio::test]
async fn sqlite_batch_iteration() {
    batches(sqlite().await).await;
}

#[tokio::test]
async fn sqlite_find_and_pagination() {
    convenience(sqlite().await).await;
}

#[tokio::test]
async fn postgres_lock_modes_are_emitted() {
    let db = sqlite().await;
    let query = || Records::new(db.clone());
    for (builder, suffix) in [
        (query().lock(), "FOR UPDATE"),
        (query().shared_lock(), "FOR SHARE"),
        (query().skip_locked(), "FOR UPDATE SKIP LOCKED"),
        (query().no_wait(), "FOR UPDATE NOWAIT"),
    ] {
        let (select, _) = builder.into_select();
        assert!(select.build(DbBackend::Postgres).sql.ends_with(suffix));
    }
}

#[tokio::test]
#[ignore = "requires RF_ORM_TEST_PG_URL on a disposable PostgreSQL database"]
async fn postgres_typed_query_builder_round_trip() {
    let db = setup(&std::env::var("RF_ORM_TEST_PG_URL").unwrap()).await;
    conditions(db.clone()).await;
    subqueries_and_unions(db.clone()).await;
    aggregates_and_joins(db.clone()).await;
    dates(db.clone()).await;
    batches(db.clone()).await;
    convenience(db.clone()).await;
    crate::query::aggregations::verify_relationships(db.clone()).await;
    crate::polymorphic::verify_polymorphic(db.clone()).await;
    assert!(Records::new(db)
        .skip_locked()
        .first()
        .await
        .unwrap()
        .is_some());
}
