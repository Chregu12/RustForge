use rf_eloquent::{attach, detach, sync};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait, QueryOrder};

mod membership {
    use sea_orm::entity::prelude::*;
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_eager_membership")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub owner_id: i32,
        #[sea_orm(primary_key, auto_increment = false)]
        pub topic_id: i64,
        pub note: String,
    }
    #[derive(Clone, Copy, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}
    impl ActiveModelBehavior for ActiveModel {}
}
use membership::{
    Column::{OwnerId, TopicId},
    Entity,
};

async fn links(db: &DatabaseConnection) -> Vec<(i32, i64, String)> {
    Entity::find()
        .order_by_asc(OwnerId)
        .order_by_asc(TopicId)
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.owner_id, m.topic_id, m.note))
        .collect()
}

pub(super) async fn exercise(db: &DatabaseConnection) {
    db.execute_unprepared(
        "CREATE TEMPORARY TABLE rf_eager_membership (
           owner_id INTEGER NOT NULL, topic_id BIGINT NOT NULL CHECK (topic_id > 0),
           note VARCHAR(80) NOT NULL DEFAULT 'fresh', PRIMARY KEY(owner_id,topic_id));
         INSERT INTO rf_eager_membership VALUES (1,7,'retained'),(1,8,'old'),(2,7,'other');",
    )
    .await
    .unwrap();
    let original = links(db).await;
    assert!(
        sync::<Entity, _, _>(db, i64::MAX, vec![1], OwnerId, TopicId)
            .await
            .is_err()
    );
    assert!(
        sync::<Entity, _, _>(db, 1, vec![u64::MAX], OwnerId, TopicId)
            .await
            .is_err()
    );
    assert_eq!(links(db).await, original);
    let wide = (100_i64..960).collect::<Vec<_>>();
    let mut broken = wide.clone();
    broken.push(-1);
    // This constraint violation occurs after the removals and two insert batches.
    assert!(sync::<Entity, _, _>(db, 1, broken, OwnerId, TopicId)
        .await
        .is_err());
    assert_eq!(links(db).await, original);
    assert!(
        sync::<Entity, _, _>(db, 1, vec![Some(2), None], OwnerId, TopicId)
            .await
            .is_err()
    );
    assert!(sync::<Entity, _, _>(db, 1, vec![7], OwnerId, OwnerId)
        .await
        .is_err());
    assert_eq!(links(db).await, original);

    for _ in 0..2 {
        sync::<Entity, _, _>(db, 1, vec![9_i32, 7, 9, 7], OwnerId, TopicId)
            .await
            .unwrap();
        assert_eq!(
            links(db).await,
            [
                (1, 7, "retained".into()),
                (1, 9, "fresh".into()),
                (2, 7, "other".into())
            ]
        );
    }
    attach::<Entity, _, _>(db, 1, 10_i64, OwnerId, TopicId)
        .await
        .unwrap();
    assert!(attach::<Entity, _, _>(db, 1, 10_i64, OwnerId, TopicId)
        .await
        .is_err());
    detach::<Entity, _, _>(db, 1, Some(10_i64), OwnerId, TopicId)
        .await
        .unwrap();
    assert_eq!(links(db).await.len(), 3);
    sync::<Entity, _, _>(db, 1, wide, OwnerId, TopicId)
        .await
        .unwrap();
    assert_eq!(links(db).await.len(), 861);
    sync::<Entity, _, i64>(db, 1, vec![], OwnerId, TopicId)
        .await
        .unwrap();
    assert_eq!(links(db).await, [(2, 7, "other".into())]);
}
