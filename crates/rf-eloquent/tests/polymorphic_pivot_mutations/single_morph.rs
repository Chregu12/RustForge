use rf_eloquent::polymorphic::{
    polymorphic::PolymorphicError, MorphMany, MorphOne, MorphTo, GLOBAL_TYPE_REGISTRY,
};
use sea_orm::{sea_query::Query, ConnectionTrait, DatabaseConnection, EntityTrait};
use std::sync::Arc;
use uuid::Uuid;

mod child {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_morph_single_children")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub child_key: i64,
        pub tree_kind: String,
        pub owner_ref: i64,
        pub payload: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod incomplete {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "rf_morph_single_partial")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub child_key: i64,
        pub tree_kind: String,
        pub owner_ref: i64,
        pub payload: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(super) async fn exercise(db: &DatabaseConnection, collation: &str) {
    db.execute_unprepared(&format!(
        "CREATE TABLE rf_morph_single_children (
            child_key BIGINT NOT NULL PRIMARY KEY,
            tree_kind TEXT {collation} NOT NULL,
            owner_ref BIGINT NOT NULL,
            payload TEXT NOT NULL
        )"
    ))
    .await
    .unwrap();
    let owner = 7_000_000_010_i64;
    let first_key = 5_000_000_100_i64;
    let kind = format!("Post's ? {}", Uuid::new_v4().simple());
    let wrong_case = kind.to_ascii_lowercase();
    for (id, row_kind, row_owner, payload) in [
        (first_key + 4, kind.as_str(), owner, "second"),
        (first_key + 1, &wrong_case, owner, "wrong case"),
        (first_key + 2, kind.as_str(), owner + 1, "wrong owner"),
        (first_key + 3, "Video", owner, "wrong type"),
        (first_key, kind.as_str(), owner, "first"),
    ] {
        let mut insert = Query::insert();
        insert
            .into_table("rf_morph_single_children")
            .columns(["child_key", "tree_kind", "owner_ref", "payload"])
            .values([id.into(), row_kind.into(), row_owner.into(), payload.into()])
            .unwrap();
        db.execute(&insert).await.unwrap();
    }

    use child::Column::{OwnerRef, TreeKind};

    let many = MorphMany::<child::Model>::new(owner, &kind, "storage");
    let one = MorphOne::<child::Model>::new(owner, &kind, "storage");
    let mut got: Vec<_> = many
        .get(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap()
        .into_iter()
        .map(|model| model.child_key)
        .collect();
    got.sort_unstable();
    assert_eq!(got, [first_key, first_key + 4]);
    let first = many
        .first(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.child_key, first_key);
    assert_eq!(
        one.get(db, child::Entity, TreeKind, OwnerRef)
            .await
            .unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        one.get_or_fail(db, child::Entity, TreeKind, OwnerRef)
            .await
            .unwrap(),
        first
    );
    assert_eq!(
        many.count(db, child::Entity, TreeKind, OwnerRef)
            .await
            .unwrap(),
        2
    );
    assert!(many
        .exists(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap());
    assert!(one
        .exists(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap());

    let missing = MorphMany::<child::Model>::new(owner - 1, &kind, "storage");
    assert!(missing
        .first(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        missing
            .count(db, child::Entity, TreeKind, OwnerRef)
            .await
            .unwrap(),
        0
    );
    assert!(!missing
        .exists(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap());
    let missing = MorphOne::<child::Model>::new(owner - 1, &kind, "storage");
    assert!(missing
        .get(db, child::Entity, TreeKind, OwnerRef)
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        missing
            .get_or_fail(db, child::Entity, TreeKind, OwnerRef)
            .await,
        Err(PolymorphicError::MorphableNotFound)
    ));

    // This model's payload is absent from the physical table. Scalar queries
    // still work and hydration must report the actual database error.
    db.execute_unprepared(
        "CREATE TABLE rf_morph_single_partial (
            child_key BIGINT NOT NULL PRIMARY KEY,
            tree_kind TEXT NOT NULL,
            owner_ref BIGINT NOT NULL
        )",
    )
    .await
    .unwrap();
    let mut insert = Query::insert();
    insert
        .into_table("rf_morph_single_partial")
        .columns(["child_key", "tree_kind", "owner_ref"])
        .values([first_key.into(), kind.as_str().into(), owner.into()])
        .unwrap();
    db.execute(&insert).await.unwrap();

    use incomplete::Column::{OwnerRef as PartialOwner, TreeKind as PartialKind};

    assert!(one
        .exists(db, incomplete::Entity, PartialKind, PartialOwner)
        .await
        .unwrap());
    assert!(many
        .exists(db, incomplete::Entity, PartialKind, PartialOwner)
        .await
        .unwrap());
    assert_eq!(
        many.count(db, incomplete::Entity, PartialKind, PartialOwner)
            .await
            .unwrap(),
        1
    );
    assert!(matches!(
        one.get_or_fail(db, incomplete::Entity, PartialKind, PartialOwner)
            .await,
        Err(PolymorphicError::DatabaseError(_))
    ));
    assert!(matches!(
        many.first(db, incomplete::Entity, PartialKind, PartialOwner)
            .await,
        Err(PolymorphicError::DatabaseError(_))
    ));
    db.execute_unprepared("DROP TABLE rf_morph_single_partial")
        .await
        .unwrap();
    assert!(matches!(
        many.count(db, incomplete::Entity, PartialKind, PartialOwner)
            .await,
        Err(PolymorphicError::DatabaseError(_))
    ));
    assert!(matches!(
        one.exists(db, incomplete::Entity, PartialKind, PartialOwner)
            .await,
        Err(PolymorphicError::DatabaseError(_))
    ));

    GLOBAL_TYPE_REGISTRY
        .register_simple(&kind, |id, db| async move {
            child::Entity::find_by_id(id)
                .one(db.as_ref())
                .await?
                .ok_or(PolymorphicError::MorphableNotFound)
        })
        .await;
    let connection = Arc::new(db.clone());
    let inverse = MorphTo::<child::Model>::new(owner, "storage");
    assert_eq!(
        inverse
            .get(connection.clone(), &kind, first_key)
            .await
            .unwrap(),
        Some(first)
    );
    let dynamic = inverse
        .get_dynamic(connection.clone(), &kind, first_key + 4)
        .await
        .unwrap();
    assert_eq!(
        dynamic.downcast_ref::<child::Model>().unwrap().payload,
        "second"
    );
    assert!(matches!(
        inverse.get(connection.clone(), &kind, owner - 1).await,
        Err(PolymorphicError::MorphableNotFound)
    ));
    assert!(matches!(
        inverse
            .get_dynamic(connection.clone(), &kind, owner - 1)
            .await,
        Err(PolymorphicError::MorphableNotFound)
    ));
    assert!(matches!(
        inverse
            .get(connection.clone(), &wrong_case, first_key)
            .await,
        Err(PolymorphicError::TypeNotRegistered(_))
    ));
    assert!(matches!(
        MorphTo::<String>::new(owner, "storage")
            .get(connection.clone(), &kind, first_key)
            .await,
        Err(PolymorphicError::TypeMismatch { .. })
    ));
    db.execute_unprepared("DROP TABLE rf_morph_single_children")
        .await
        .unwrap();
    assert!(matches!(
        inverse.get(connection.clone(), &kind, first_key).await,
        Err(PolymorphicError::DatabaseError(_))
    ));
    assert!(matches!(
        inverse.get_dynamic(connection, &kind, first_key).await,
        Err(PolymorphicError::DatabaseError(_))
    ));
}
